// Minimal browser transport bridge for Web Bluetooth + optional `bulb sim-server` WebSocket.
// All protocol encoding/decoding, pattern rendering, virtual bulb simulation, and UI live in Rust WASM.
(function () {
  "use strict";

  const bleDevices = new Map();
  let ws = null;
  let wsUrl = "ws://127.0.0.1:9753/ws";
  let callbacks = {
    onBleConnected: null,
    onBleDisconnected: null,
    onBleNotify: null,
    onBleError: null,
    onWsStatus: null,
    onWsDevices: null,
    onWsNotify: null,
    onWsTextResult: null,
  };

  // High-rate drag opcodes safe to coalesce when already queued behind an in-flight BLE write:
  // 0x02 = SetBrightness, 0x03 = SetSolidColor, 0x04 = SetBuiltinPattern, 0x05 = SetCustomPattern
  const COALESCE_OPCODES = new Set([0x02, 0x03, 0x04, 0x05]);

  function isBleSupported() {
    return typeof navigator !== "undefined" && !!navigator.bluetooth;
  }

  function registerCallbacks(cbs) {
    callbacks = Object.assign(callbacks, cbs || {});
  }

  // Always dispatch JS->WASM callbacks on a microtask so synchronous bridge calls from Rust
  // event handlers never re-enter `RefCell::borrow_mut()`.
  function invokeAsync(fn) {
    if (typeof fn !== "function") return;
    const args = Array.prototype.slice.call(arguments, 1);
    queueMicrotask(function () {
      try {
        fn.apply(null, args);
      } catch (err) {
        console.error("BulbBridge callback error:", err);
      }
    });
  }

  function dataViewToBytes(dv) {
    return new Uint8Array(dv.buffer.slice(dv.byteOffset, dv.byteOffset + dv.byteLength));
  }

  function emitBleError(err, id) {
    const msg = err && err.message ? err.message : String(err || "BLE error");
    invokeAsync(callbacks.onBleError, msg, id);
  }

  async function connectBle(serviceUuid, cmdUuid, stateUuid, telemUuid, frameUuid) {
    if (!isBleSupported()) {
      emitBleError("Web Bluetooth unavailable");
      return;
    }
    try {
      const device = await navigator.bluetooth.requestDevice({
        filters: [{ services: [serviceUuid] }],
      });
      const id = device.id || ("ble-" + Math.random().toString(36).slice(2, 8));
      const name = device.name || "Christmas Bulb";

      const server = await device.gatt.connect();
      const service = await server.getPrimaryService(serviceUuid);
      const cmdChar = await service.getCharacteristic(cmdUuid);
      const stateChar = await service.getCharacteristic(stateUuid);
      const telemChar = await service.getCharacteristic(telemUuid);

      let frameChar = null;
      try {
        frameChar = await service.getCharacteristic(frameUuid);
      } catch (_) {
        frameChar = null;
      }

      const entry = {
        id,
        name,
        device,
        cmdChar,
        stateChar,
        telemChar,
        frameChar,
        writing: false,
        writeQueue: [],
        manualDisconnect: false,
      };
      bleDevices.set(id, entry);

      device.addEventListener(
        "gattserverdisconnected",
        () => {
          if (bleDevices.get(id) === entry) {
            bleDevices.delete(id);
          }
          if (!entry.manualDisconnect) {
            invokeAsync(callbacks.onBleDisconnected, id);
          }
        },
        { once: true }
      );

      const attachNotify = async (ch, kind) => {
        if (!ch) return;
        try {
          await ch.startNotifications();
          ch.addEventListener("characteristicvaluechanged", (ev) => {
            const val = ev.target && ev.target.value;
            if (val) {
              invokeAsync(callbacks.onBleNotify, id, kind, dataViewToBytes(val));
            }
          });
        } catch (_) {
          // Characteristic may not support notifications on some adapters
        }
      };

      await attachNotify(stateChar, "state");
      await attachNotify(telemChar, "telemetry");
      if (frameChar) await attachNotify(frameChar, "frame");

      // Read initial snapshots BEFORE firing `onBleConnected` (which starts a `SyncClock` GATT write)
      // so initial reads never overlap with the clock-sync write on Web Bluetooth.
      let initState = null;
      let initTelem = null;
      try {
        initState = dataViewToBytes(await stateChar.readValue());
      } catch (_) {}
      try {
        initTelem = dataViewToBytes(await telemChar.readValue());
      } catch (_) {}

      invokeAsync(callbacks.onBleConnected, id, name);
      if (initState) invokeAsync(callbacks.onBleNotify, id, "state", initState);
      if (initTelem) invokeAsync(callbacks.onBleNotify, id, "telemetry", initTelem);
    } catch (err) {
      // Ignore user cancellation silently
      if (err && err.name === "NotFoundError") return;
      emitBleError(err);
    }
  }

  function disconnectBle(id) {
    const entry = bleDevices.get(id);
    if (!entry) return;
    entry.manualDisconnect = true;
    entry.writeQueue.length = 0;
    bleDevices.delete(id);
    try {
      if (entry.device && entry.device.gatt && entry.device.gatt.connected) {
        entry.device.gatt.disconnect();
      }
    } catch (_) {}
    invokeAsync(callbacks.onBleDisconnected, id);
  }

  async function writeCharacteristic(cmdChar, payload) {
    const props = cmdChar.properties || {};
    if (props.writeWithoutResponse && typeof cmdChar.writeValueWithoutResponse === "function") {
      await cmdChar.writeValueWithoutResponse(payload);
    } else if (typeof cmdChar.writeValueWithResponse === "function") {
      await cmdChar.writeValueWithResponse(payload);
    } else {
      await cmdChar.writeValue(payload);
    }
  }

  async function flushBleWrite(entry) {
    if (entry.writing) return;
    entry.writing = true;
    try {
      while (entry.writeQueue.length > 0 && !entry.manualDisconnect) {
        const payload = entry.writeQueue.shift();
        await writeCharacteristic(entry.cmdChar, payload);
      }
    } catch (err) {
      emitBleError(err, entry.id);
    } finally {
      entry.writing = false;
      if (entry.writeQueue.length > 0 && !entry.manualDisconnect) {
        flushBleWrite(entry);
      }
    }
  }

  function writeBle(id, bytes) {
    const entry = bleDevices.get(id);
    if (!entry) return false;
    const payload = new Uint8Array(bytes);
    const opcode = payload.length >= 2 ? payload[1] : -1;
    const lastIdx = entry.writeQueue.length - 1;
    if (
      lastIdx >= 0 &&
      COALESCE_OPCODES.has(opcode) &&
      entry.writeQueue[lastIdx].length >= 2 &&
      entry.writeQueue[lastIdx][1] === opcode
    ) {
      // Coalesce consecutive queued writes of the same high-rate drag opcode without dropping other commands.
      entry.writeQueue[lastIdx] = payload;
    } else {
      entry.writeQueue.push(payload);
    }
    flushBleWrite(entry);
    return true;
  }

  function connectWs(url) {
    if (url) wsUrl = url;
    if (ws) {
      disconnectWs();
    }
    invokeAsync(callbacks.onWsStatus, "connecting", wsUrl);
    try {
      const socket = new WebSocket(wsUrl);
      ws = socket;
      socket.addEventListener("open", () => {
        if (ws !== socket) return;
        invokeAsync(callbacks.onWsStatus, "connected", wsUrl);
      });
      socket.addEventListener("close", () => {
        if (ws !== socket) return;
        ws = null;
        invokeAsync(callbacks.onWsStatus, "disconnected", wsUrl);
      });
      socket.addEventListener("error", () => {
        if (ws !== socket) return;
        invokeAsync(callbacks.onWsStatus, "error", wsUrl);
      });
      socket.addEventListener("message", (ev) => {
        if (ws !== socket || typeof ev.data !== "string") return;
        try {
          const msg = JSON.parse(ev.data);
          if (!msg || typeof msg !== "object") return;
          if (msg.type === "devices") {
            invokeAsync(callbacks.onWsDevices, ev.data);
          } else if (msg.type === "gatt_notify") {
            invokeAsync(
              callbacks.onWsNotify,
              String(msg.device_id || ""),
              String(msg.char || ""),
              String(msg.hex || "")
            );
          } else if (msg.type === "text_result" || msg.type === "error") {
            invokeAsync(callbacks.onWsTextResult, ev.data);
          }
        } catch (_) {}
      });
    } catch (_) {
      ws = null;
      invokeAsync(callbacks.onWsStatus, "error", wsUrl);
    }
  }

  function disconnectWs() {
    if (!ws) return;
    const old = ws;
    ws = null;
    try {
      old.close();
    } catch (_) {}
    invokeAsync(callbacks.onWsStatus, "disconnected", wsUrl);
  }

  function isWsConnected() {
    return !!ws && ws.readyState === WebSocket.OPEN;
  }

  function wsSendGattWrite(deviceId, hex) {
    if (!isWsConnected()) return false;
    ws.send(JSON.stringify({ type: "gatt_write", device_id: deviceId, hex }));
    return true;
  }

  function wsSendTextCmd(deviceId, line) {
    if (!isWsConnected()) return false;
    ws.send(JSON.stringify({ type: "text_cmd", device_id: deviceId, line }));
    return true;
  }

  window.BulbBridge = {
    isBleSupported,
    registerCallbacks,
    connectBle,
    disconnectBle,
    writeBle,
    connectWs,
    disconnectWs,
    isWsConnected,
    wsSendGattWrite,
    wsSendTextCmd,
  };
})();
