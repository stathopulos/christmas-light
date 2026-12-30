const $ = id => document.getElementById(id);
const status = text => { $("status").textContent = text; };
const worker = new Worker("./worker.js", { type: "module" });
let device, channel, service, characteristic, deadline, timer, stopped = false;
let installing = false, attempt = 0, confirmBy;
const attemptMs = 10000;
const rollback = " Check the installed version before retrying. Unless confirmed, the bulb returns to its previous firmware within five minutes.";

function finish(message, definitive = false) {
  if (stopped) return;
  stopped = true;
  clearTimeout(timer);
  worker.terminate();
  device?.gatt.disconnect();
  $("key").value = $("password").value = "";
  for (const id of ["choose", "files", "credentials", "cancel", "meter"]) $(id).hidden = true;
  $("again").hidden = false;
  status(message + (installing && !definitive ? rollback : ""));
}

function watchdog(ms, message) {
  clearTimeout(timer);
  timer = setTimeout(() => finish(message), ms);
}

// Web Bluetooth has no abort signal. Ignore late completions from abandoned links.
async function bounded(operation, ms) {
  let timeout;
  try {
    return await Promise.race([operation, new Promise((_, reject) => {
      timeout = setTimeout(() => {
        channel = undefined;
        device.gatt.disconnect();
        reject(Error("Bluetooth operation timed out"));
      }, ms);
    })]);
  } finally {
    clearTimeout(timeout);
  }
}

async function connect() {
  const current = ++attempt;
  const server = await device.gatt.connect();
  if (stopped) return server.disconnect();
  if (current !== attempt) return;
  const primary = await server.getPrimaryService(service);
  if (stopped) return server.disconnect();
  if (current !== attempt) return;
  const next = await primary.getCharacteristic(characteristic);
  if (stopped) return server.disconnect();
  if (current === attempt) channel = next;
}

async function io(bytes) {
  const reply = { op: "reply" };
  try {
    const remaining = deadline ? (confirmBy ?? deadline) - performance.now() : Infinity;
    if (!channel || remaining <= 0) throw Error("Confirmation link unavailable");
    const operation = bytes ? channel.writeValueWithResponse(bytes) : channel.readValue();
    const view = deadline ? await bounded(operation, Math.min(attemptMs, remaining)) : await operation;
    if (!bytes) {
      reply.bytes = new Uint8Array(view.buffer, view.byteOffset, view.byteLength);
    }
  } catch {
    reply.failed = true;
  }
  if (!stopped) worker.postMessage(reply);
}

async function restart() {
  status("Reconnecting to the same bulb to confirm the new firmware…");
  deadline ??= performance.now() + 150000;
  watchdog(deadline - performance.now(), "Could not verify the update in time.");
  confirmBy = undefined;
  while (!stopped) {
    channel = undefined;
    device.gatt.disconnect();
    await new Promise(resolve => setTimeout(resolve, 3000));
    if (stopped) return;
    try {
      await bounded(connect(), attemptMs);
      if (!stopped) worker.postMessage({ op: "verify" });
      return;
    } catch {
      ++attempt;
      // The bulb may still be restarting or out of range.
    }
  }
}

worker.onerror = () => finish("Could not run the firmware updater.");
worker.onmessage = ({ data }) => {
  if (stopped) return;
  switch (data.op) {
    case "io": io(data.bytes); break;
    case "ready":
      if (!navigator.bluetooth) return finish("Use a browser with Web Bluetooth over HTTPS or localhost.");
      ({ service, characteristic } = data);
      $("choose").disabled = false;
      status("Press the bulb button to wake it.");
      break;
    case "installed":
      clearTimeout(timer);
      $("bulb").textContent = (device.name || "Bulb") + " · Installed " + data.installed;
      $("files").hidden = false;
      status("Choose app.bin from a trusted firmware release.");
      break;
    case "target":
      $("image").disabled = false;
      $("target").textContent = "Target " + data.target;
      $("credentials").hidden = false;
      status("Check both versions before signing.");
      break;
    case "progress":
      // The operating system can take about 30 seconds to report a lost Install reply.
      watchdog(data.sent === data.total ? 45000 : 30000, "Transfer stalled.");
      $("meter").hidden = false;
      $("meter").value = data.sent / data.total;
      installing = data.sent === data.total;
      status(installing ? "Installing…" : "Sending firmware · " + Math.floor(100 * data.sent / data.total) + "%");
      break;
    case "confirming":
      confirmBy = Math.min(deadline, performance.now() + data.ms);
      status("Checking the running image and confirming it with your key…");
      break;
    case "restart": restart(); break;
    case "done": finish("Verified. The bulb is running and has kept the selected firmware.", true); break;
    case "error": finish(data.reason, data.definitive); break;
  }
};

$("choose").onclick = async () => {
  $("choose").disabled = true;
  try {
    device = await navigator.bluetooth.requestDevice({ filters: [{ services: [service] }] });
    if (stopped) return;
    $("choose").hidden = true;
    $("cancel").hidden = false;
    status("Checking bulb…");
    watchdog(30000, "Connection timed out.");
    await connect();
    if (stopped) return;
    const view = await channel.readValue();
    if (stopped) return;
    worker.postMessage({ op: "status", bytes: new Uint8Array(view.buffer, view.byteOffset, view.byteLength) });
  } catch (error) {
    if (stopped) return;
    if (!device) {
      $("choose").disabled = false;
      if (error.name === "NotFoundError") return status("No bulb selected. Wake the bulb and try again.");
      if (["NotAllowedError", "SecurityError"].includes(error.name)) {
        return status("Allow Bluetooth permission in your browser and system settings, then try again.");
      }
      return status("Could not open the Bluetooth picker. Check that Bluetooth is on and try again.");
    }
    finish(error.name === "NotFoundError"
      ? "No firmware update service. Older bulbs may need a USB installation."
      : "Could not select or connect to a bulb.");
  }
};

$("image").onchange = () => {
  const file = $("image").files[0];
  $("credentials").hidden = true;
  $("target").textContent = "";
  if (!file) return;
  if (file.size > 4 * 1024 * 1024) return finish("Choose an unpacked app.bin.");
  $("image").disabled = true;
  worker.postMessage({ op: "image", file });
};
$("credentials").oninput = $("credentials").onchange = () => {
  $("send").disabled = !$("key").files.length || !$("password").value;
};
$("send").onclick = () => {
  const key = $("key").files[0];
  if (!key || !$("password").value) return;
  if (key.size > 65536) return finish("Choose a single encrypted OpenSSH key.");
  $("credentials").hidden = $("files").hidden = true;
  $("send").disabled = true;
  status("Unlocking key and starting transfer…");
  watchdog(60000, "Key unlock or transfer timed out.");
  worker.postMessage({ op: "send", key, password: $("password").value });
  $("key").value = $("password").value = "";
};
$("cancel").onclick = () => finish("Cancelled.");
addEventListener("pagehide", () => finish("Update interrupted."));
