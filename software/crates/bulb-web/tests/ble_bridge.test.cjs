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
    window, navigator: { bluetooth }, queueMicrotask, setTimeout, clearTimeout,
  });
  const bridge = window.BulbBridge;
  const errors = [];
  const states = [];
  const disconnects = [];
  bridge.registerCallbacks({
    validSnapshot: () => true,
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

  // Rust web console packets for sleep fade 45s, button off, then blewake 65s.
  // Only the last queued config is needed. It includes both earlier edits.
  const fade = [1, 6, 25, 0, 45, 0, 3, 119, 1, 241, 4, 78, 12, 30, 0];
  const button = [1, 6, 25, 0, 45, 0, 1, 119, 1, 241, 4, 78, 12, 30, 0];
  const interval = [1, 6, 25, 0, 45, 0, 1, 119, 1, 241, 4, 78, 12, 65, 0];
  for (const packet of [fade, button, interval]) bridge.writeBle(device.id, packet);
  await new Promise(setImmediate);
  assert.deepEqual(writes.slice(1), [fade, interval]);

  // A drag back to zero must still wake a sleeping bulb on the way.
  const drag = [10, 20, 30, 0].map(level => [1, 2, level]);
  for (const packet of drag) bridge.writeBle(device.id, packet);
  await new Promise(setImmediate);
  assert.deepEqual(writes.slice(3), [drag[0], drag[2], drag[3]]);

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
    setTimeout, clearTimeout,
    queueMicrotask,
  });
  const bridge = window.BulbBridge;
  const errors = [];
  const diagnostics = [];
  const disconnects = [];
  bridge.registerCallbacks({
    validSnapshot: () => true,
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
      setTimeout, clearTimeout,
      queueMicrotask,
    });
    const events = { connected: [], notifies: [], errors: [] };
    window.BulbBridge.registerCallbacks({
      validSnapshot: () => true,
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

const settle = () => new Promise(resolve => setImmediate(resolve));

function fakeTimers() {
  const pending = new Set();
  return {
    pending,
    setTimeout(fn, ms) {
      assert.ok(ms === 5000 || ms === 620_000);
      fn.delay = ms;
      pending.add(fn);
      return fn;
    },
    clearTimeout(fn) { pending.delete(fn); },
    current() {
      assert.equal(pending.size, 1);
      return [...pending][0];
    },
  };
}

async function snapshotLink(now = Date.now, timers = { setTimeout, clearTimeout }) {
  const ops = [];
  const reports = [];
  const chars = {};
  const device = new EventTarget();
  device.id = "bulb";
  device.gatt = {
    async connect() { this.connected = true; return this; },
    disconnect() {
      this.connected = false;
      device.dispatchEvent(new Event("gattserverdisconnected"));
    },
    async getPrimaryService() { return this; },
    async getCharacteristic(kind) {
      // V1 solid state with empty name, current telemetry, or clean diagnostics.
      const bytes = new Uint8Array(kind === "diag" ? 3 : 27);
      bytes[0] = 1;
      if (kind === "state") bytes[21] = 255;
      return chars[kind] = Object.assign(new EventTarget(), {
        bytes,
        async startNotifications() {},
        notify(length = bytes.length) {
          this.value = new DataView(bytes.slice(0, length).buffer);
          this.dispatchEvent(new Event("characteristicvaluechanged"));
          return this.value;
        },
        async readValue() {
          ops.push(kind);
          // Web Bluetooth also dispatches a value change for a read.
          return this.notify();
        },
        async writeValueWithResponse() { ops.push("write"); },
      });
    },
  };
  const window = {};
  runInNewContext(readFileSync(require.resolve("../ble_bridge.js"), "utf8"), {
    ...timers, window, Date: { now }, navigator: { bluetooth: { async requestDevice() { return device; } } }, queueMicrotask,
  });
  const bridge = window.BulbBridge;
  bridge.registerCallbacks({
    validSnapshot: (kind, bytes) => bytes.length === 27 || (kind === "telemetry" && bytes.length === 23),
    onBleNotify: (_, kind, bytes) => reports.push([kind, bytes.length, bytes[2]]),
  });
  await bridge.connectBle("service", "cmd", "state", "telemetry", "frame", "diag");
  await settle();
  ops.length = reports.length = 0;
  return { bridge, ops, reports, device, ...chars };
}

test("automatic reads on a narrow link do not keep an idle bulb reserved", async () => {
  let elapsed = 0;
  const { bridge, ops, state, telemetry } = await snapshotLink(() => elapsed);
  const disconnects = [];
  bridge.registerCallbacks({ onBleDisconnected: (_, resume) => disconnects.push(resume) });
  elapsed = 540_000;
  bridge.writeBle("bulb", [1, 2, 42]);
  elapsed += 599_999;
  telemetry.notify(20);
  await settle();
  assert.deepEqual(ops, ["write", "telemetry"]);
  assert.deepEqual(disconnects, []);
  elapsed++;
  telemetry.notify(20);
  state.notify(20);
  await settle();
  assert.deepEqual(ops, ["write", "telemetry"]);
  assert.equal(disconnects.length, 1);
  assert.equal(bridge.writeBle("bulb", [1, 2, 43]), false);
  await disconnects[0]();
  assert.equal(bridge.writeBle("bulb", [1, 2, 44]), true);
});

test("idle release rejects commands before an asynchronous disconnect event", async () => {
  let elapsed = 0;
  const { bridge, ops, telemetry, device } = await snapshotLink(() => elapsed);
  const disconnects = [];
  const errors = [];
  bridge.registerCallbacks({
    onBleDisconnected: (_, resume) => disconnects.push(resume),
    onBleError: message => errors.push(message),
  });
  device.gatt.disconnect = function () {
    this.connected = false;
    setImmediate(() => device.dispatchEvent(new Event("gattserverdisconnected")));
  };
  elapsed = 600_000;
  telemetry.notify(20);
  await Promise.resolve();
  assert.equal(device.gatt.connected, false);
  assert.equal(bridge.writeBle("bulb", [1, 2, 43]), false);
  await settle();
  assert.deepEqual(ops, []);
  assert.deepEqual(errors, []);
  assert.equal(disconnects.length, 1);
  await disconnects[0]();
  assert.equal(bridge.writeBle("bulb", [1, 2, 44]), true);
});

test("a clipped change during a long read survives the read's own value event", async () => {
  const { ops, state, reports } = await snapshotLink();
  state.bytes[2] = 42;
  const read = state.readValue;
  let finish;
  state.readValue = async () => {
    ops.push("state");
    const original = new DataView(state.bytes.slice().buffer);
    await new Promise(resolve => { finish = resolve; });
    state.value = original;
    state.dispatchEvent(new Event("characteristicvaluechanged"));
    return original;
  };
  state.notify(20);
  await Promise.resolve();
  state.bytes[2] = 90;
  state.notify(20);
  state.readValue = read;
  finish();
  await settle();
  assert.deepEqual(ops, ["state", "state"]);
  assert.deepEqual(reports, [["state", 27, 90]]);
});

test("failed long commands explain the packet limit without blocking valid writes", async () => {
  const { bridge, ops, cmd } = await snapshotLink();
  const errors = [];
  bridge.registerCallbacks({ onBleError: message => errors.push(message) });
  bridge.writeBle("bulb", new Uint8Array(21));
  await settle();
  assert.deepEqual(ops, ["write"]);
  cmd.writeValueWithResponse = async () => { throw new Error("rejected"); };
  bridge.writeBle("bulb", new Uint8Array(21));
  await settle();
  bridge.writeBle("bulb", new Uint8Array(20));
  await settle();
  assert.match(errors[0], /rejected.*21.*MTU.*24/);
  assert.equal(errors[1], "rejected");
});

test("clipped state and telemetry bursts recover full snapshots after writes", async () => {
  const { bridge, ops, reports, state, telemetry, frame } = await snapshotLink();
  bridge.writeBle("bulb", [1, 2, 42]);
  state.bytes[2] = 42;
  telemetry.bytes[2] = 15;
  for (let i = 0; i < 8; i++) {
    state.notify(20 + i % 7);
    telemetry.notify(20 + i % 3);
  }
  frame.notify(20);
  assert.deepEqual(ops, ["write"]);
  await settle();
  assert.deepEqual(ops, ["write", "state", "telemetry"]);
  assert.deepEqual(reports, [["frame", 20, 0], ["state", 27, 42], ["telemetry", 27, 15]]);
});

test("full reports supersede pending and in-flight reads, including legacy telemetry", async () => {
  const { ops, reports, state, telemetry } = await snapshotLink();
  telemetry.notify(20);
  telemetry.notify(23);
  state.notify(20);
  await Promise.resolve(); // read has emitted its event but has not settled
  state.bytes[2] = 80;
  state.notify();
  await settle();
  assert.deepEqual(ops, ["state"]);
  assert.deepEqual(reports, [["telemetry", 23, 0], ["state", 27, 80]]);
});

test("a full report during a long read is newer than what the read returns", async () => {
  for (const fails of [false, true]) {
    const { ops, state, reports } = await snapshotLink();
    state.bytes[2] = 60;
    let finish;
    state.readValue = async () => {
      ops.push("state");
      const original = new DataView(state.bytes.slice().buffer);
      await new Promise(resolve => { finish = resolve; });
      if (fails) throw new Error("read failed");
      state.value = original;
      state.dispatchEvent(new Event("characteristicvaluechanged"));
      return original;
    };
    state.notify(20);
    await Promise.resolve();
    state.bytes[2] = 90;
    state.notify();
    finish();
    await settle();
    assert.deepEqual(ops, ["state"]);
    assert.deepEqual(reports, [["state", 27, 90]]);
  }
});

test("a full report that a clipped one followed does not replace a failed read", async () => {
  const { bridge, reports, cmd, state } = await snapshotLink();
  cmd.writeValueWithResponse = async () => { throw new Error("lost write"); };
  const { readValue } = state;
  state.readValue = async () => {
    state.readValue = readValue;
    state.bytes[2] = 60;
    state.notify();
    state.bytes[2] = 90;
    state.notify(20);
    throw new Error("read failed");
  };
  bridge.writeBle("bulb", [1, 2, 80]);
  await settle();
  assert.deepEqual(reports, [["reread", 27, 90]]);
});

test("asking for the state does not restart a read that brings it", async () => {
  const { bridge, ops, reports, state } = await snapshotLink();
  state.notify(20);
  await Promise.resolve();
  assert.ok(bridge.writeBle("bulb", [1, 0x10]));
  await settle();
  assert.deepEqual(ops, ["state"]);
  assert.equal(reports.length, 1);
  bridge.writeBle("bulb", [1, 0x10]);
  await settle();
  assert.deepEqual(ops, ["state", "write"]);
});

test("a write arriving during recovery takes priority over the stale snapshot", async () => {
  const { bridge, ops, reports, state } = await snapshotLink();
  state.notify(20);
  await Promise.resolve();
  bridge.writeBle("bulb", [1, 2, 70]);
  assert.deepEqual(ops, ["state"]);
  state.bytes[2] = 70;
  await settle();
  assert.deepEqual(ops, ["state", "write", "state"]);
  assert.deepEqual(reports, [["state", 27, 70]]);
});

test("short read echoes and rejected reads do not retry or block later reports", async () => {
  const { ops, reports, state, telemetry } = await snapshotLink();
  const read = state.readValue;
  state.readValue = async () => {
    ops.push("short");
    if (ops.length < 5) return state.notify(20);
    throw new Error("read loop");
  };
  telemetry.readValue = async () => { ops.push("failed"); throw new Error("read failed"); };
  state.notify(20);
  telemetry.notify(20);
  await settle();
  assert.deepEqual(ops, ["short", "failed"]);
  assert.deepEqual(reports, []);
  state.readValue = read;
  state.notify(20);
  await settle();
  assert.deepEqual(reports, [["state", 27, 0]]);
});

test("disconnect discards pending reads, late results and old events", async () => {
  const { bridge, ops, reports, state, telemetry } = await snapshotLink();
  state.notify(20);
  telemetry.notify(20);
  await Promise.resolve();
  bridge.disconnectBle("bulb");
  state.notify();
  telemetry.notify(20);
  await settle();
  assert.deepEqual(ops, ["state"]);
  assert.deepEqual(reports, []);
});

test("same-bulb reconnect ignores late reads and notifications from the previous service", async () => {
  const { bridge, device, reports, ops, cmd, state, telemetry, frame, diag } = await snapshotLink();
  let reconnect, finishRead;
  bridge.registerCallbacks({ onBleDisconnected: (_, resume) => { reconnect = resume; } });
  telemetry.readValue = () => new Promise(resolve => { finishRead = resolve; });
  telemetry.notify(20);
  await settle();
  assert.equal(typeof finishRead, "function");
  device.gatt.disconnect();
  await settle();

  // The same device now exposes older firmware with 23-byte telemetry and no diagnostics.
  const found = [];
  let current;
  device.gatt.getPrimaryService = async () => ({
    async getCharacteristic(kind) {
      found.push(kind);
      if (kind === "diag") throw new Error("No diagnostics");
      const ch = await device.gatt.getCharacteristic(kind);
      if (kind === "telemetry") {
        current = ch;
        ch.readValue = async () => ch.notify(23);
      }
      return ch;
    },
  });
  cmd.writeValueWithResponse = async () => ops.push("old write");
  diag.readValue = async () => ops.push("old diagnostics");
  await reconnect();
  assert.deepEqual(found.sort(), ["cmd", "diag", "frame", "state", "telemetry"]);
  assert.deepEqual(reports, [["state", 27, 0], ["telemetry", 23, 0]]);

  finishRead(new DataView(telemetry.bytes.buffer));
  telemetry.notify();
  state.notify(20);
  frame.notify();
  current.bytes[2] = 42;
  current.notify(23);
  assert.equal(bridge.writeBle(device.id, [1, 2, 3]), true);
  await settle();
  assert.deepEqual(ops, ["state", "write"]);
  assert.deepEqual(reports.slice(2), [["telemetry", 23, 42]]);
});

test("a stalled recovery releases the link and drops queued commands", async () => {
  const timers = fakeTimers();
  const { bridge, ops, reports, state, device } = await snapshotLink(Date.now, timers);
  const disconnects = [];
  bridge.registerCallbacks({ onBleDisconnected: (_, resume) => disconnects.push(resume) });
  let finish;
  state.readValue = () => new Promise(resolve => { finish = resolve; });
  state.notify(20);
  await Promise.resolve();
  bridge.writeBle("bulb", [1, 2, 99]);
  timers.current()();
  await settle();
  assert.equal(timers.pending.size, 0);
  assert.equal(device.gatt.connected, false);
  assert.equal(disconnects.length, 1);
  assert.deepEqual(ops, []);
  await disconnects[0]();
  ops.length = reports.length = 0;
  finish(new DataView(state.bytes.buffer));
  await settle();
  assert.deepEqual(ops, []);
  assert.deepEqual(reports, []);
  assert.equal(bridge.writeBle("bulb", [1, 2, 60]), true);
  await settle();
  assert.deepEqual(ops, ["write"]);
});

test("a clipped read cannot confirm the state after a failed write", async () => {
  const { bridge, reports, cmd, state, device } = await snapshotLink();
  cmd.writeValueWithResponse = async () => { throw new Error("lost write"); };
  let reads = 0;
  state.readValue = async () => {
    reads++;
    return state.notify(20);
  };
  bridge.writeBle("bulb", [1, 2, 80]);
  await settle();
  assert.deepEqual(reports, []);
  assert.equal(reads, 2);
  assert.equal(device.gatt.connected, false);
});

test("failed write reconciliation satisfies pending state recovery", async () => {
  const { bridge, ops, reports, cmd, state } = await snapshotLink();
  cmd.writeValueWithResponse = async () => { throw new Error("lost write"); };
  bridge.writeBle("bulb", [1, 2, 80]);
  state.notify(20);
  await settle();
  assert.deepEqual(ops, ["state"]);
  assert.deepEqual(reports, [["reread", 27, 0]]);
});

test("a clipped update after a read event invalidates the old snapshot", async () => {
  const { ops, reports, state } = await snapshotLink();
  state.notify(20);
  await Promise.resolve();
  state.bytes[2] = 90;
  state.notify(20);
  await settle();
  assert.deepEqual(ops, ["state", "state"]);
  assert.deepEqual(reports, [["state", 27, 90]]);
});

test("even repeated clipped events from full reads have a bounded follow-up", async () => {
  const { ops, reports, state } = await snapshotLink();
  state.readValue = async () => {
    ops.push("read");
    if (ops.length < 5) state.notify(20);
    return new DataView(state.bytes.buffer);
  };
  state.notify(20);
  await settle();
  assert.deepEqual(ops, ["read", "read"]);
  assert.deepEqual(reports, [["state", 27, 0]]);
});

test("a stalled OS connection releases the ID and late completion respects a retry", async () => {
  const timers = fakeTimers();
  const { bridge, device } = await snapshotLink(Date.now, timers);
  const errors = [];
  bridge.registerCallbacks({ onBleError: msg => errors.push(msg) });
  const gatt = device.gatt;
  const original = gatt.connect;
  const hangUp = gatt.disconnect;
  const connect = () => bridge.connectBle("service", "cmd", "state", "telemetry", "frame", "diag");
  for (const [cancel, retry] of [[false, false], [false, true], [true, false], [true, true]]) {
    bridge.disconnectBle(device.id);
    let finish;
    gatt.connect = () => new Promise(resolve => {
      finish = () => resolve(original.call(gatt));
    });
    const opening = connect();
    await settle();
    assert.equal(bridge.connectingBle().length, 1);
    let hungUp = false;
    gatt.disconnect = () => { hungUp = true; };
    if (cancel) bridge.disconnectBle(device.id);
    else timers.current()();
    await opening;
    assert.ok(hungUp, "The browser should stop trying too");
    gatt.disconnect = hangUp;
    assert.equal(bridge.connectingBle().length, 0);
    if (!cancel) assert.match(errors.shift(), /setup timed out.*retry/i);
    gatt.connect = original;
    if (retry) await connect();
    finish();
    await settle();
    assert.equal(gatt.connected, retry);
    assert.equal(bridge.writeBle(device.id, [1, 2, 42]), retry);
    await settle();
    assert.equal(timers.pending.size, 0);
    assert.deepEqual(errors, []);
  }
});

for (const stall of ["service", "find:frame", "sub:state", "sub:telemetry", "sub:frame",
                     "read:state", "read:telemetry", "read:diag"]) {
  test(`stalled setup at ${stall} releases the bulb and ignores late completion`, async () => {
    const timers = fakeTimers();
    const { bridge, device, reports, ops } = await snapshotLink(Date.now, timers);
    bridge.disconnectBle(device.id);
    await settle();
    const errors = [];
    const connected = [];
    bridge.registerCallbacks({
      onBleError: msg => errors.push(msg),
      onBleConnected: id => connected.push(id),
    });
    const gatt = device.gatt;
    const original = { ...gatt };
    let wake, finish;
    gatt.connect = () => new Promise(resolve => {
      wake = () => resolve(original.connect.call(gatt));
    });
    const hang = () => new Promise(resolve => { finish = resolve; });
    if (stall === "service") gatt.getPrimaryService = hang;
    gatt.getCharacteristic = async kind => {
      if (stall === "find:" + kind) return hang();
      const ch = await original.getCharacteristic(kind);
      if (stall === "sub:" + kind) ch.startNotifications = hang;
      if (stall === "read:" + kind) ch.readValue = hang;
      return ch;
    };
    const connect = () => bridge.connectBle("service", "cmd", "state", "telemetry", "frame", "diag");
    const opening = connect();
    await settle();
    assert.equal(timers.current().delay, 620_000); // waiting for the OS to connect
    wake();
    await settle();
    assert.equal(typeof finish, "function");
    assert.equal(timers.current().delay, 5000);
    assert.equal(bridge.writeBle(device.id, [1, 2, 42]), false);
    const expire = timers.current();
    expire();
    assert.equal(gatt.connected, false);
    await opening;
    assert.equal(timers.pending.size, 0);
    assert.deepEqual(connected, []);
    assert.deepEqual(reports, []);
    assert.equal(errors.length, 1);
    assert.match(errors[0], /setup timed out.*retry/i);

    Object.assign(gatt, original);
    await connect();
    ops.length = reports.length = 0;
    expire();
    finish(new DataView(new ArrayBuffer(27)));
    await settle();
    assert.deepEqual(connected, [device.id]);
    assert.equal(errors.length, 1);
    assert.deepEqual(ops, []);
    assert.deepEqual(reports, []);
    assert.equal(gatt.connected, true);
    assert.equal(timers.pending.size, 0);
  });
}

for (const method of ["writeValueWithResponse", "writeValue"]) {
  test(`stalled ${method} warns after pausing and never replays queued edits`, async () => {
    const timers = fakeTimers();
    const { bridge, device, cmd, state, ops, reports } = await snapshotLink(Date.now, timers);
    const events = [];
    bridge.registerCallbacks({
      onBleDisconnected: (_, resume) => events.push(resume),
      onBleError: msg => events.push(msg),
    });
    let fail;
    delete cmd.writeValueWithResponse;
    cmd[method] = () => new Promise((_, reject) => { fail = reject; });
    device.gatt.disconnect = function () { this.connected = false; };
    bridge.writeBle(device.id, [1, 2, 1]);
    bridge.writeBle(device.id, [1, 2, 2]);
    state.notify(20);
    const expire = timers.current();
    expire();
    assert.equal(device.gatt.connected, false);
    assert.equal(bridge.writeBle(device.id, [1, 2, 3]), false);
    await settle();
    assert.equal(timers.pending.size, 0);
    assert.equal(events.length, 2);
    assert.match(events[1], /write timed out.*may have applied.*reconnect/i);
    assert.deepEqual(ops, []);
    await events[0]();
    ops.length = reports.length = 0;
    device.dispatchEvent(new Event("gattserverdisconnected"));
    expire();
    fail(new Error("late rejection"));
    state.notify();
    await settle();
    assert.deepEqual(ops, []);
    assert.deepEqual(reports, []);
    assert.equal(events.length, 2);
    assert.equal(bridge.writeBle(device.id, [1, 2, 4]), true);
    await settle();
    assert.deepEqual(ops, ["write"]);
    assert.equal(timers.pending.size, 0);
  });
}

test("manual disconnect cancels a pending write without a later timeout warning", async () => {
  const timers = fakeTimers();
  const { bridge, device, cmd } = await snapshotLink(Date.now, timers);
  const events = [];
  bridge.registerCallbacks({
    onBleDisconnected: (_, resume) => events.push(resume),
    onBleError: msg => events.push(msg),
  });
  let finish;
  cmd.writeValueWithResponse = () => new Promise(resolve => { finish = resolve; });
  bridge.writeBle(device.id, [1, 2, 1]);
  const expire = timers.current();
  bridge.disconnectBle(device.id);
  assert.equal(timers.pending.size, 0);
  expire();
  finish();
  await settle();
  assert.deepEqual(events, [undefined]);
});
