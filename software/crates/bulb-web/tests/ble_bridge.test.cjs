const assert = require("node:assert/strict");
const { test } = require("node:test");
const { readFileSync } = require("node:fs");
const { runInNewContext } = require("node:vm");

test("an idle link can be resumed on demand without another chooser or stale writes", async () => {
  let choices = 0;
  let connections = 0;
  const writes = [];
  const device = new EventTarget();
  device.id = "bulb";
  device.gatt = {
    async connect() {
      connections++;
      this.connected = true;
      return this;
    },
    disconnect() {
      this.connected = false;
      device.dispatchEvent(new Event("gattserverdisconnected"));
    },
    async getPrimaryService() {
      return this;
    },
    async getCharacteristic() {
      return Object.assign(new EventTarget(), {
        async startNotifications() {},
        async readValue() {
          return new DataView(Uint8Array.of(connections).buffer);
        },
        async writeValueWithResponse(bytes) {
          writes.push([...bytes]);
        },
      });
    },
  };
  const window = {};
  const bluetooth = { async requestDevice() { choices++; return device; } };
  runInNewContext(readFileSync(require.resolve("../ble_bridge.js"), "utf8"), {
    window, navigator: { bluetooth }, queueMicrotask,
  });
  const bridge = window.BulbBridge;
  const errors = [];
  const states = [];
  const disconnects = [];
  bridge.registerCallbacks({
    onBleError: error => errors.push(error),
    onBleNotify(id, kind, bytes) {
      if (kind === "state") states.push(bytes[0]);
    },
    onBleDisconnected: (id, resume) => disconnects.push(resume),
  });

  await bridge.connectBle("service", "cmd", "state", "telemetry", "frame");
  bridge.writeBle(device.id, [1, 2, 3]);
  bridge.writeBle(device.id, [1, 2, 4]);
  device.gatt.disconnect();
  await Promise.resolve();
  assert.equal(connections, 1);
  assert.equal(bridge.writeBle(device.id, [1, 2, 5]), false);
  await disconnects[0]();
  assert.equal(choices, 1);
  assert.equal(connections, 2);
  assert.deepEqual(states, [1, 2]);
  assert.deepEqual(writes, [[1, 2, 3]]);

  bridge.disconnectBle(device.id);
  await Promise.resolve();
  assert.equal(disconnects.length, 2);
  assert.equal(disconnects[1], undefined);
  assert.deepEqual(errors, []);
});

test("diagnostics is read after state and telemetry, before clock sync, on connect and reconnect", async () => {
  const ops = [];
  let busy = false;
  let diagBytes = Uint8Array.of(1, 0, 0);
  const runOp = async (name, fn) => {
    assert.equal(busy, false, `overlapping GATT op: ${name}`);
    busy = true;
    ops.push(name);
    try {
      await Promise.resolve();
      return await fn();
    } finally {
      busy = false;
    }
  };

  const device = new EventTarget();
  device.id = "bulb-diag";
  device.name = "Mantel";
  device.gatt = {
    connected: false,
    async connect() {
      this.connected = true;
      return this;
    },
    disconnect() {
      if (!this.connected) return;
      this.connected = false;
      device.dispatchEvent(new Event("gattserverdisconnected"));
    },
    async getPrimaryService() {
      return this;
    },
    async getCharacteristic(uuid) {
      return runOp(`find:${uuid}`, () =>
        Object.assign(new EventTarget(), {
          async startNotifications() {
            return runOp(`sub:${uuid}`, () => {});
          },
          async readValue() {
            return runOp(`read:${uuid}`, () => {
              const bytes = uuid === "diag" ? diagBytes : Uint8Array.of(1);
              return new DataView(bytes.slice().buffer);
            });
          },
          async writeValueWithResponse(bytes) {
            return runOp(`write:${bytes[1]}`, () => {});
          },
        })
      );
    },
  };

  const window = {};
  const bluetooth = { async requestDevice() { return device; } };
  runInNewContext(readFileSync(require.resolve("../ble_bridge.js"), "utf8"), {
    window,
    navigator: { bluetooth },
    queueMicrotask,
  });
  const bridge = window.BulbBridge;
  const errors = [];
  const diagnostics = [];
  const disconnects = [];
  bridge.registerCallbacks({
    onBleConnected(id) {
      // Simulate SyncClock (opcode 0x09) sent immediately on connect.
      bridge.writeBle(id, [1, 9, 0, 0]);
    },
    onBleError: err => errors.push(err),
    onBleNotify(id, kind, bytes) {
      if (kind === "diagnostics") diagnostics.push([...bytes]);
    },
    onBleDisconnected: (id, resume) => disconnects.push(resume),
  });

  await bridge.connectBle("service", "cmd", "state", "telemetry", "frame", "diag");
  // Let microtasks and the SyncClock write settle.
  for (let i = 0; i < 6; i++) await Promise.resolve();
  const readIdx = name => ops.indexOf(name);
  assert.ok(readIdx("read:state") >= 0);
  assert.ok(readIdx("read:state") < readIdx("read:telemetry"));
  assert.ok(readIdx("read:telemetry") < readIdx("read:diag"));
  assert.ok(readIdx("read:diag") < readIdx("write:9"));
  assert.deepEqual(diagnostics, [[1, 0, 0]]);

  // Drop and reconnect with updated diagnostics bytes.
  ops.length = 0;
  diagBytes = Uint8Array.of(1, 1, 0);
  device.gatt.disconnect();
  await Promise.resolve();
  await disconnects[0]();
  for (let i = 0; i < 6; i++) await Promise.resolve();
  assert.ok(readIdx("read:state") < readIdx("read:telemetry"));
  assert.ok(readIdx("read:telemetry") < readIdx("read:diag"));
  assert.ok(readIdx("read:diag") < readIdx("write:9"));
  assert.deepEqual(diagnostics, [[1, 0, 0], [1, 1, 0]]);
  assert.deepEqual(errors, []);
});

test("missing or failing optional diagnostics emits no warning and disconnect during read aborts cleanly", async () => {
  const makeContext = mode => {
    const device = new EventTarget();
    device.id = "bulb-opt";
    device.gatt = {
      connected: false,
      async connect() {
        this.connected = true;
        return this;
      },
      disconnect() {
        if (!this.connected) return;
        this.connected = false;
        device.dispatchEvent(new Event("gattserverdisconnected"));
      },
      async getPrimaryService() {
        return this;
      },
      async getCharacteristic(uuid) {
        if (uuid === "diag" && mode === "missing") {
          const err = new Error("No Characteristics matching UUID found in Service.");
          err.name = "NotFoundError";
          throw err;
        }
        return Object.assign(new EventTarget(), {
          async startNotifications() {},
          async readValue() {
            if (uuid === "diag" && mode === "read-error") {
              throw new Error("read failed");
            }
            if (uuid === "diag" && mode === "disconnect") {
              device.gatt.disconnect();
              throw new Error("GATT Server is disconnected.");
            }
            return new DataView(Uint8Array.of(7).buffer);
          },
          async writeValueWithResponse() {},
        });
      },
    };
    const window = {};
    runInNewContext(readFileSync(require.resolve("../ble_bridge.js"), "utf8"), {
      window,
      navigator: { bluetooth: { async requestDevice() { return device; } } },
      queueMicrotask,
    });
    const events = { connected: [], notifies: [], errors: [] };
    window.BulbBridge.registerCallbacks({
      onBleConnected: (id, name) => events.connected.push([id, name]),
      onBleNotify: (id, kind, bytes) => events.notifies.push([id, kind, [...bytes]]),
      onBleError: err => events.errors.push(err),
    });
    return { bridge: window.BulbBridge, events };
  };

  for (const mode of ["missing", "read-error"]) {
    const { bridge, events } = makeContext(mode);
    await bridge.connectBle("service", "cmd", "state", "telemetry", "frame", "diag");
    for (let i = 0; i < 4; i++) await Promise.resolve();
    assert.equal(events.connected.length, 1, mode);
    assert.deepEqual(
      events.notifies.map(([, kind]) => kind),
      ["state", "telemetry"],
      mode
    );
    assert.deepEqual(events.errors, [], mode);
  }

  const { bridge, events } = makeContext("disconnect");
  await bridge.connectBle("service", "cmd", "state", "telemetry", "frame", "diag");
  for (let i = 0; i < 4; i++) await Promise.resolve();
  assert.deepEqual(events.connected, []);
  assert.deepEqual(events.notifies, []);
  assert.deepEqual(events.errors, ["Bluetooth disconnected"]);
});

test("copyText uses Clipboard API and falls back to textarea inside an open modal dialog", async () => {
  const runCopyCase = async ({ clipboardImpl, execResult, hasDialog }) => {
    const results = [];
    let copiedByClipboard = null;
    let mountedParent = null;
    let removed = false;
    let restoredFocus = false;
    let selectedText = null;

    const activeElement = {
      focus() {
        restoredFocus = true;
      },
    };
    const mkHost = name => ({
      name,
      appendChild(node) {
        mountedParent = name;
        node._parent = name;
      },
    });
    const dialogHost = mkHost("dialog");
    const bodyHost = mkHost("body");
    const document = {
      body: bodyHost,
      activeElement,
      querySelector(sel) {
        return sel === "dialog[open]" && hasDialog ? dialogHost : null;
      },
      createElement(tag) {
        assert.equal(tag, "textarea");
        return {
          value: "",
          style: {},
          setAttribute() {},
          focus() {},
          select() {
            selectedText = this.value;
          },
          setSelectionRange() {},
          remove() {
            removed = true;
          },
        };
      },
      execCommand(cmd) {
        assert.equal(cmd, "copy");
        return execResult;
      },
    };
    const navigator = clipboardImpl
      ? {
          clipboard: {
            async writeText(text) {
              copiedByClipboard = text;
              return clipboardImpl(text);
            },
          },
        }
      : {};
    const window = {};
    runInNewContext(readFileSync(require.resolve("../ble_bridge.js"), "utf8"), {
      window,
      navigator,
      document,
      queueMicrotask,
    });
    window.BulbBridge.registerCallbacks({
      onCopyResult: (dev, tok, ok) => results.push({ dev, tok, ok }),
    });
    const ok = await window.BulbBridge.copyText("crash=panic\nCRASH text withheld\nCRASH pc", "bulb-1", "tok-1");
    await Promise.resolve();
    return { ok, results, copiedByClipboard, mountedParent, removed, restoredFocus, selectedText };
  };

  // Primary Clipboard API path.
  const primary = await runCopyCase({
    clipboardImpl: async () => {},
    execResult: false,
    hasDialog: true,
  });
  assert.equal(primary.ok, true);
  assert.equal(primary.copiedByClipboard, "crash=panic\nCRASH text withheld\nCRASH pc");
  assert.equal(primary.mountedParent, null);
  assert.deepEqual(primary.results, [{ dev: "bulb-1", tok: "tok-1", ok: true }]);

  // Fallback path when Clipboard API rejects inside an open <dialog>.
  const fallback = await runCopyCase({
    clipboardImpl: async () => {
      throw new Error("denied");
    },
    execResult: true,
    hasDialog: true,
  });
  assert.equal(fallback.ok, true);
  assert.equal(fallback.mountedParent, "dialog");
  assert.equal(fallback.selectedText, "crash=panic\nCRASH text withheld\nCRASH pc");
  assert.equal(fallback.removed, true);
  assert.equal(fallback.restoredFocus, true);
  assert.deepEqual(fallback.results, [{ dev: "bulb-1", tok: "tok-1", ok: true }]);

  // Failure path when both clipboard and execCommand fail.
  const failed = await runCopyCase({
    clipboardImpl: null,
    execResult: false,
    hasDialog: false,
  });
  assert.equal(failed.ok, false);
  assert.equal(failed.mountedParent, "body");
  assert.equal(failed.removed, true);
  assert.deepEqual(failed.results, [{ dev: "bulb-1", tok: "tok-1", ok: false }]);
});
