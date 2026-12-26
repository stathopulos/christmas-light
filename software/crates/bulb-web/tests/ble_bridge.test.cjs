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
