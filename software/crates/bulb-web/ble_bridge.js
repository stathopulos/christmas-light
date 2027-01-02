// Minimal browser transport bridge for Web Bluetooth + optional `bulb sim-server` WebSocket.
// All protocol encoding/decoding, pattern rendering, virtual bulb simulation, and UI live in Rust WASM.
(function () {
  "use strict";

  const bleDevices = new Map();
  let ws = null;
  // See `register_bridge_callbacks` in `ui.rs`.
  const callbacks = {};

  // High-rate drag opcodes safe to coalesce when already queued behind an in-flight BLE write:
  // 0x02 = SetBrightness, 0x03 = SetSolidColor, 0x04 = SetBuiltinPattern, 0x05 = SetCustomPattern,
  // 0x06 = SetSleepConfig, 0x0E = SetPowerLimit
  const COALESCE_OPCODES = new Set([0x02, 0x03, 0x04, 0x05, 0x06, 0x0e]);
  const REQUEST_STATE = 0x10;

  function isBleSupported() {
    return typeof navigator !== "undefined" && !!navigator.bluetooth;
  }

  function registerCallbacks(cbs) {
    Object.assign(callbacks, cbs);
  }

  // Dispatch UI callbacks on a microtask so synchronous bridge calls from Rust
  // event handlers never re-enter `RefCell::borrow_mut()`.
  function invokeAsync(fn, ...args) {
    queueMicrotask(() => {
      try {
        fn?.(...args);
      } catch (err) {
        console.error("BulbBridge callback error:", err);
      }
    });
  }

  function dataViewToBytes(dv) {
    return new Uint8Array(dv.buffer.slice(dv.byteOffset, dv.byteOffset + dv.byteLength));
  }

  function emitBleError(err) {
    const msg = err && err.message ? err.message : String(err || "BLE error");
    invokeAsync(callbacks.onBleError, msg);
  }

  const isOpen = (entry) => bleDevices.get(entry.id) === entry;

  // Forget a bulb and hang up. It accepts one connection at a time, so one left open would
  // keep every other app out. Returns false if that was already done.
  function closeBle(entry) {
    if (!isOpen(entry)) return false;
    bleDevices.delete(entry.id);
    entry.writeQueue.length = 0;
    entry.snapshots.clear();
    if (entry.operation) {
      clearTimeout(entry.operation.timer);
      entry.operation.reject(new Error("Bluetooth disconnected"));
    }
    entry.device.removeEventListener("gattserverdisconnected", entry.onDisconnect);
    try {
      // This also cancels an attempt to connect.
      entry.device.gatt.disconnect();
    } catch (_) {}
    return true;
  }

  // Setup and the command queue each run one GATT operation at a time. The
  // browser cannot cancel an individual operation, so release the whole link
  // and unblock our caller even if the browser promise never settles.
  async function runGatt(entry, start, { writing = false, timeout = 5000 } = {}) {
    if (!isOpen(entry)) throw new Error("Bluetooth disconnected");
    const operation = {};
    entry.operation = operation;
    try {
      return await new Promise((resolve, reject) => {
        operation.reject = reject;
        operation.timer = setTimeout(() => {
          if (!isOpen(entry) || entry.operation !== operation) return;
          if (!entry.ready) {
            closeBle(entry);
            emitBleError("Bluetooth setup timed out. Connect again to retry.");
            return;
          }
          entry.onDisconnect();
          if (writing) {
            emitBleError("Bluetooth write timed out. The change may have applied. Reconnect to check.");
          }
        }, timeout);
        Promise.resolve(start()).then(resolve, reject);
      });
    } finally {
      clearTimeout(operation.timer);
      entry.operation = null;
    }
  }

  // `uuids` has the service, then its command, state, telemetry, frame and diagnostics
  // characteristics. The last two are optional.
  async function connectBle(...uuids) {
    if (!isBleSupported()) {
      emitBleError("Web Bluetooth unavailable");
      return;
    }
    let device;
    try {
      device = await navigator.bluetooth.requestDevice({
        filters: [{ services: [uuids[0]] }],
      });
    } catch (err) {
      // Closing the chooser is not an error. A missing adapter or permission is, but only the
      // message tells them apart.
      const closed = err && err.name === "NotFoundError" && /cancel/i.test(err.message);
      if (!closed) emitBleError(err);
      return;
    }
    return openBle(device, uuids);
  }

  async function openBle(device, uuids) {
    const [serviceUuid, cmdUuid, stateUuid, telemUuid, frameUuid, diagUuid] = uuids;
    const id = device.id;
    const name = device.name || "Christmas Bulb";
    // The chooser also lists bulbs that are connected or connecting. Another setup would
    // share the link, so its GATT operations could overlap with the first one's.
    const existing = bleDevices.get(id);
    // Connecting can take minutes. The app compares this with what was chosen meanwhile.
    const chosenAt = performance.now();
    if (existing) {
      existing.chosenAt = chosenAt;
      if (existing.ready) invokeAsync(callbacks.onBleConnected, id, name, chosenAt);
      else emitBleError("Still connecting to " + name);
      return;
    }

    const entry = {
      id,
      device,
      chosenAt,
      cmdChar: null,
      stateChar: null,
      ready: false,
      activeAt: Date.now(),
      onDisconnect: null,
      operation: null,
      snapshots: new Map(),
      reading: null,
      busy: false,
      writeQueue: [],
    };
    bleDevices.set(id, entry);

    try {
      // The OS can wait for a sleeping bulb's next advertisement. Allow the
      // longest wake interval plus setup time, without reserving the ID forever.
      const server = await runGatt(entry, async () => {
        const link = await device.gatt.connect();
        // The browser can finish connecting after cancellation or timeout.
        // A retry may already be using the same GATT server.
        if (!bleDevices.has(id) && link.connected) link.disconnect();
        return link;
      }, { timeout: 620_000 });
      if (!isOpen(entry)) return;
      entry.onDisconnect = (event) => {
        // A previous disconnect event can arrive after a manual reconnect.
        if (event && device.gatt.connected) return;
        if (!closeBle(entry)) return;
        if (!entry.ready) {
          emitBleError("Bluetooth disconnected");
          return;
        }
        // A peripheral can release its idle client. Offer a fresh session on request
        // without opening the chooser, replaying writes or reclaiming the bulb on a timer.
        invokeAsync(callbacks.onBleDisconnected, id, () => openBle(device, uuids));
      };
      device.addEventListener("gattserverdisconnected", entry.onDisconnect);
      const service = await runGatt(entry, () => server.getPrimaryService(serviceUuid));
      entry.cmdChar = await runGatt(entry, () => service.getCharacteristic(cmdUuid));
      entry.stateChar = await runGatt(entry, () => service.getCharacteristic(stateUuid));
      const telemChar = await runGatt(entry, () => service.getCharacteristic(telemUuid));

      const optional = (uuid) =>
        runGatt(entry, () => service.getCharacteristic(uuid)).catch(() => null);
      const frameChar = await optional(frameUuid);
      const diagChar = await optional(diagUuid);
      if (!isOpen(entry)) return;

      let initState = null;
      let initTelem = null;
      const attachNotify = async (ch, kind, required = false) => {
        if (!ch) return;
        try {
          await runGatt(entry, () => ch.startNotifications());
          if (!isOpen(entry)) return;
          ch.addEventListener("characteristicvaluechanged", (ev) => {
            if (!isOpen(entry)) return;
            const val = ev.target && ev.target.value;
            if (!val) return;
            const bytes = dataViewToBytes(val);
            if (kind === "state" || kind === "telemetry") {
              // A notification holds three bytes less than the ATT MTU, which can be as low as
              // 23. The rest is cut off. A full one supersedes a pending read.
              const clipped = !callbacks.validSnapshot(kind, bytes);
              if (entry.reading?.kind === kind) {
                // The read's own value event can arrive after a clipped change
                // from the bulb. Remember the change across the whole read.
                if (clipped) {
                  entry.reading.clipped.push(bytes);
                  entry.reading.full = [];
                } else {
                  entry.reading.full.push(val);
                }
                return;
              }
              if (clipped) {
                if (!entry.snapshots.has(kind)) {
                  entry.snapshots.set(kind, ch);
                  if (entry.ready) queueMicrotask(() => flushBle(entry));
                }
                return;
              }
              entry.snapshots.delete(kind);
            }
            if (!entry.ready) {
              if (kind === "state") initState = bytes;
              else if (kind === "telemetry") initTelem = bytes;
              return;
            }
            invokeAsync(callbacks.onBleNotify, id, kind, bytes);
          });
        } catch (err) {
          if (required) throw err;
          // Optional characteristic may not support notifications on some adapters
        }
      };

      await attachNotify(entry.stateChar, "state", true);
      await attachNotify(telemChar, "telemetry");
      if (frameChar) await attachNotify(frameChar, "frame");

      // A sleep edit writes the entire configuration. Never let controls or
      // automatic clock sync start from defaults after a failed or short read.
      const initialRead = async (kind, ch) => {
        for (let attempt = 0; attempt < 2 && isOpen(entry); attempt++) {
          try {
            const bytes = await readSnapshot(entry, kind, ch);
            if (callbacks.validSnapshot(kind, bytes)) return bytes;
          } catch (_) {
            // A transient read failure gets a single retry on the same link.
          }
        }
        throw new Error("Cannot read bulb " + kind + ". Reconnect to retry.");
      };
      initState = await initialRead("state", entry.stateChar);
      initTelem = await initialRead("telemetry", telemChar);
      let initDiag = null;
      if (diagChar && isOpen(entry)) {
        try {
          const val = await runGatt(entry, () => diagChar.readValue());
          if (val) initDiag = dataViewToBytes(val);
        } catch (_) {}
      }
      if (!isOpen(entry)) return;

      entry.activeAt = Date.now();
      entry.ready = true;
      invokeAsync(callbacks.onBleConnected, id, name, entry.chosenAt);
      invokeAsync(callbacks.onBleNotify, id, "state", initState);
      invokeAsync(callbacks.onBleNotify, id, "telemetry", initTelem);
      if (initDiag) invokeAsync(callbacks.onBleNotify, id, "diagnostics", initDiag);
      if (entry.snapshots.size) queueMicrotask(() => flushBle(entry));
    } catch (err) {
      // A disconnect was already reported.
      if (closeBle(entry)) emitBleError(err);
    }
  }

  // Bulbs that are still connecting, as [id, name] pairs. `disconnectBle` cancels.
  function connectingBle() {
    return [...bleDevices.values()]
      .filter((entry) => !entry.ready)
      .map((entry) => [entry.id, entry.device.name || "Christmas Bulb"]);
  }

  function disconnectBle(id) {
    const entry = bleDevices.get(id);
    if (entry && closeBle(entry)) invokeAsync(callbacks.onBleDisconnected, id);
  }

  // Wait for the bulb to accept each write. Without a response, Chrome on a Mac reports success
  // before sending anything. Lost writes would go unnoticed and drag steps would never coalesce.
  async function writeCharacteristic(cmdChar, payload) {
    if (typeof cmdChar.writeValueWithResponse === "function") {
      await cmdChar.writeValueWithResponse(payload);
    } else {
      await cmdChar.writeValue(payload);
    }
  }

  // readValue() can itself fire characteristicvaluechanged. Keep full reports, and read again
  // after a clipped one. In some browsers that is only the start of the value just read, so
  // from the second read on (`again`) one has to differ from it.
  async function readSnapshot(entry, kind, ch, again = false) {
    entry.snapshots.delete(kind);
    const read = { kind, clipped: [], full: [] };
    entry.reading = read;
    let value;
    try {
      value = await runGatt(entry, () => ch.readValue());
      const bytes = dataViewToBytes(value);
      const differs = (report) => report.some((byte, i) => byte !== bytes[i]);
      const changed = again ? read.clipped.some(differs) : read.clipped.length > 0;
      if (changed && callbacks.validSnapshot(kind, bytes) && isOpen(entry)) {
        entry.snapshots.set(kind, ch);
      }
    } catch (err) {
      if (!read.full.length) throw err;
    } finally {
      entry.reading = null;
    }
    // The bulb answers a long read with what it had at the start, so a report from during the read
    // is newer. The read's own event has the same object as its result.
    return dataViewToBytes(read.full.filter((report) => report !== value).pop() || value);
  }

  async function flushBle(entry) {
    if (entry.busy) return;
    entry.busy = true;
    let failed = false;
    const followedUp = new Set();
    // Disconnecting empties the queue.
    while (entry.writeQueue.length || entry.snapshots.size) {
      if (!entry.writeQueue.length) {
        // These reads reset the bulb's ten-minute idle timer. Release a narrow link
        // ourselves when the only activity has been processing notifications.
        if (Date.now() - entry.activeAt >= 10 * 60 * 1000) {
          // Drop the queue synchronously. The browser can deliver its
          // gattserverdisconnected event later, after another user action.
          entry.onDisconnect();
          break;
        }
        const [kind, ch] = entry.snapshots.entries().next().value;
        let bytes;
        try {
          bytes = await readSnapshot(entry, kind, ch, followedUp.has(kind));
        } catch (_) {
          // Wait for another notification instead of retrying a failed read.
        }
        if (!isOpen(entry)) break;
        if (kind === "state" && entry.writeQueue.length) {
          // A newer optimistic edit arrived during the read.
          entry.snapshots.set(kind, ch);
          continue;
        }
        if (entry.snapshots.has(kind) && !followedUp.has(kind)) {
          // Skip this value, because a newer one follows. Show the next even if it keeps changing.
          followedUp.add(kind);
          continue;
        }
        // The next clipped report starts over.
        if (!entry.snapshots.has(kind)) followedUp.delete(kind);
        if (bytes && callbacks.validSnapshot(kind, bytes)) {
          invokeAsync(callbacks.onBleNotify, entry.id, kind, bytes);
        }
        continue;
      }
      const payload = entry.writeQueue.shift();
      try {
        await runGatt(entry, () => writeCharacteristic(entry.cmdChar, payload), { writing: true });
      } catch (err) {
        // A disconnect was already reported.
        if (!isOpen(entry)) break;
        failed = true;
        // Web Bluetooth does not expose the negotiated MTU. Keep the original
        // error and give a size hint only after an actual failure.
        emitBleError(payload.length > 20
          ? `${err?.message || err}. This ${payload.length}-byte command needs an ATT MTU of at least ${payload.length + 3}. Try a shorter command or reconnect.`
          : err);
      }
      if (failed && entry.writeQueue.length === 0) {
        // The app already shows the lost change. Replace it with what the bulb has.
        let rereadOk = false;
        for (
          let attempt = 0;
          attempt < 2 && isOpen(entry) && entry.writeQueue.length === 0;
          attempt++
        ) {
          try {
            const state = await readSnapshot(entry, "state", entry.stateChar);
            if (!isOpen(entry)) break;
            // A change made during the read is newer. Read again after sending it.
            if (entry.writeQueue.length > 0) {
              rereadOk = true;
              break;
            }
            // A clipped response cannot undo the optimistic edit in the UI.
            if (!callbacks.validSnapshot("state", state)) continue;
            invokeAsync(callbacks.onBleNotify, entry.id, "reread", state);
            failed = false;
            rereadOk = true;
            break;
          } catch (_) {
            if (!isOpen(entry)) break;
          }
        }
        if (!isOpen(entry)) break;
        if (entry.writeQueue.length > 0) continue;
        if (!rereadOk) {
          // Could not reconcile after a lost write; release the link instead of keeping stale UI.
          if (closeBle(entry)) invokeAsync(callbacks.onBleDisconnected, entry.id);
          break;
        }
      }
    }
    entry.busy = false;
  }

  function writeBle(id, bytes) {
    const entry = bleDevices.get(id);
    if (!entry?.ready) return false;
    entry.activeAt = Date.now();
    const payload = new Uint8Array(bytes);
    const opcode = payload[1];
    // A read that is pending brings the state too. Another command would make it start over.
    if (opcode === REQUEST_STATE && (entry.reading?.kind === "state" || entry.snapshots.has("state"))) return true;
    const lastIdx = entry.writeQueue.length - 1;
    // Zero brightness doesn't wake a sleeping bulb, but the step before it does.
    const dimToZero = opcode === 0x02 && payload[2] === 0;
    if (COALESCE_OPCODES.has(opcode) && !dimToZero && entry.writeQueue[lastIdx]?.[1] === opcode) {
      // Only the newest step of a drag matters. Other commands stay in the queue.
      entry.writeQueue[lastIdx] = payload;
    } else {
      entry.writeQueue.push(payload);
    }
    flushBle(entry);
    return true;
  }

  function connectWs(url) {
    disconnectWs();
    invokeAsync(callbacks.onWsStatus, "connecting");
    try {
      const socket = new WebSocket(url);
      ws = socket;
      socket.addEventListener("open", () => {
        if (ws !== socket) return;
        invokeAsync(callbacks.onWsStatus, "connected");
      });
      socket.addEventListener("close", () => {
        if (ws !== socket) return;
        ws = null;
        invokeAsync(callbacks.onWsStatus, "disconnected");
      });
      socket.addEventListener("error", () => {
        if (ws !== socket) return;
        invokeAsync(callbacks.onWsStatus, "error");
      });
      socket.addEventListener("message", (ev) => {
        if (ws === socket) invokeAsync(callbacks.onWsMessage, ev.data);
      });
    } catch (_) {
      ws = null;
      invokeAsync(callbacks.onWsStatus, "error");
    }
  }

  function disconnectWs() {
    if (!ws) return;
    const old = ws;
    ws = null;
    try {
      old.close();
    } catch (_) {}
    invokeAsync(callbacks.onWsStatus, "disconnected");
  }

  function wsSend(message) {
    if (ws?.readyState === WebSocket.OPEN) ws.send(JSON.stringify(message));
  }

  function wsSendGattWrite(deviceId, hex) {
    wsSend({ type: "gatt_write", device_id: deviceId, hex });
  }

  function wsSendTextCmd(deviceId, line) {
    wsSend({ type: "text_cmd", device_id: deviceId, line });
  }

  async function copyText(text, deviceId, token) {
    let ok = true;
    try {
      await navigator.clipboard.writeText(text);
    } catch (_) {
      ok = false;
    }
    invokeAsync(callbacks.onCopyResult, deviceId, token, ok);
  }

  window.BulbBridge = {
    isBleSupported,
    registerCallbacks,
    connectBle,
    connectingBle,
    disconnectBle,
    writeBle,
    copyText,
    connectWs,
    disconnectWs,
    wsSendGattWrite,
    wsSendTextCmd,
  };
})();
