import init, { service, characteristic, current, Update } from "./sender.js";

// Rust performs one acknowledged operation at a time. Only the window can use GATT.
let pending, definitive = false;
self.definitiveFailure = () => { definitive = true; };
self.exchange = bytes => new Promise((resolve, reject) => {
  pending = { resolve, reject };
  postMessage({ op: "io", bytes });
});
self.progress = (sent, total) => postMessage({ op: "progress", sent, total });
self.confirming = ms => postMessage({ op: "confirming", ms });
self.delay = ms => new Promise(resolve => setTimeout(resolve, ms));

let installed, update;
self.onmessage = async ({ data }) => {
  try {
    switch (data.op) {
      case "reply":
        if (data.failed) pending.reject();
        else pending.resolve(data.bytes);
        pending = null;
        break;
      case "status":
        installed = data.bytes;
        postMessage({ op: "installed", installed: current(installed) });
        break;
      case "image":
        update?.free();
        update = new Update(new Uint8Array(await data.file.arrayBuffer()), installed);
        postMessage({ op: "target", target: update.target() });
        break;
      case "send":
        update.unlock(new Uint8Array(await data.key.arrayBuffer()), data.password);
        data.password = data.key = null;
        await update.send();
        postMessage({ op: "restart" });
        break;
      case "verify":
        postMessage({ op: await update.verify() ? "done" : "restart" });
        break;
    }
  } catch (error) {
    postMessage({ op: "error", definitive, reason: typeof error === "string" ? error : "Cannot process this update." });
  }
};
await init();
postMessage({ op: "ready", service: service(), characteristic: characteristic() });
