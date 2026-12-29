// Writes firmware.bin to the controller board over Web Serial.
// esptool.js and md5.js are pinned npm releases added by nix/flasher.nix.
import { ESPLoader, Transport } from "./esptool.js";
import { md5 } from "./md5.js";

const PARTITION_TABLE = 0x8000;
const PARTITION_MAGIC = 0x50aa;
const FLASH_SECTOR = 0x1000;

const $ = (id) => document.getElementById(id);
const button = $("install");

function status(text, kind = "") {
  $("status").textContent = text;
  $("status").className = kind;
}

const terminal = {
  clean() { $("log").textContent = ""; },
  write(text) { $("log").append(text); },
  writeLine(text) { $("log").append(`${text}\n`); },
};

// The image starts at flash address 0. Skip the data partitions between the
// partition table and the app, and stop where the image ends, so that saved
// settings survive. Only the boot selection has to go, or a bulb that last
// updated over Bluetooth would keep starting that firmware from its other slot.
async function readImage(bytes) {
  const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
  const hex = Array.from(digest, b => b.toString(16).padStart(2, "0")).join("");
  if (hex !== "@firmwareSha256@") throw new Error("firmware.bin does not match this installer");
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const partitions = [];
  for (let at = PARTITION_TABLE; view.getUint16(at, true) === PARTITION_MAGIC; at += 32) {
    partitions.push({
      kind: view.getUint16(at + 2), // type and subtype
      address: view.getUint32(at + 4, true),
      size: view.getUint32(at + 8, true),
    });
  }
  const bootSelection = partitions.find(({ kind }) => kind === 0x0100);
  const app = partitions.find(({ kind }) => kind >> 8 === 0)?.address;
  // Only these ranges are writable on the supported board (partitions.csv).
  if (app === 0x10000 && bytes.length <= 0x1f0000 &&
      bootSelection?.address === 0x3d0000 && bootSelection.size === 0x2000) {
    // The app ends with its own SHA-256, so a cut or padded file fails here.
    const hash = new Uint8Array(await crypto.subtle.digest("SHA-256", bytes.subarray(app, -32)));
    if (!hash.every((byte, i) => byte === bytes.at(i - 32))) throw new Error("firmware.bin is damaged");
    // esp_app_desc_t follows the image and segment headers.
    const version = new TextDecoder().decode(bytes.subarray(app + 48, app + 80)).split("\0")[0];
    // Start of the build ID, which `hw info` prints on the bulb.
    const rawId = bytes.subarray(app + 176, app + 208);
    const build = rawId.some(Boolean)
      ? Array.from(rawId.subarray(0, 6), (byte) => byte.toString(16).padStart(2, "0")).join("")
      : "";
    const files = [
      { address: 0, data: bytes.slice(0, PARTITION_TABLE + FLASH_SECTOR) },
      { address: bootSelection.address, data: new Uint8Array(bootSelection.size).fill(0xff) },
      { address: app, data: bytes.slice(app) },
    ];
    return { version, build, files };
  }
  throw new Error("firmware.bin has an unsupported flash layout");
}

async function install({ version, files }) {
  $("open").hidden = true;
  $("progress").hidden = true;
  let port;
  try {
    port = await navigator.serial.requestPort({
      filters: [{ usbVendorId: 0x303a, usbProductId: 0x1001 }],
    });
  } catch (err) {
    if (err.name === "NotFoundError") { // The list was closed, or site settings block it.
      status("No bulb selected. If no list appeared, allow serial ports in this site's browser settings.");
      return;
    }
    terminal.writeLine(err);
    status("The page around this installer is blocking USB access.", "failed");
    $("open").hidden = false;
    return;
  }

  const total = files.reduce((sum, file) => sum + file.data.length, 0);
  const progress = $("progress");
  const transport = new Transport(port);
  let failure = "Couldn't connect. Close other programs that use the bulb's USB port. "
    + "Then hold SW1, tap SW2, release SW1 and try again.";
  button.disabled = true;
  progress.hidden = false;
  progress.removeAttribute("value");
  status("Connecting…");
  try {
    // USB ignores the baud rate. Keeping one rate avoids reopening the port.
    const loader = new ESPLoader({ transport, terminal, baudrate: 115200 });
    await loader.detectChip();
    if (loader.chip.CHIP_NAME !== "ESP32-C3") {
      failure = `This is an ${loader.chip.CHIP_NAME}, not a bulb controller. Replug it to restart it.`;
      throw new Error(failure);
    }
    await loader.runStub();

    failure = "The install didn't finish, so the bulb may not start. Check the cable and try again.";
    status("Installing. Keep the cable connected.");
    window.onbeforeunload = (event) => event.preventDefault();
    await loader.writeFlash({
      fileArray: files,
      flashMode: "keep",
      flashFreq: "keep",
      flashSize: "keep",
      eraseAll: false,
      compress: true,
      calculateMD5Hash: md5, // Read back and compared after each file.
      reportProgress(index, written, size) {
        const before = files.slice(0, index).reduce((sum, file) => sum + file.data.length, 0);
        progress.value = (before + (written / size) * files[index].data.length) / total;
      },
    });
    failure = `Version ${version} is installed, but the bulb didn't restart. Tap SW2.`;
    // The library's hard_reset only releases RTS, which never resets a chip on native USB.
    await loader.after("custom_reset", undefined, "D0|R1|W100|R0");
    status(`Version ${version} is installed. If the bulb doesn't start, tap SW2.`, "done");
  } catch (err) {
    terminal.writeLine(err);
    progress.hidden = true;
    status(failure, "failed");
  } finally {
    window.onbeforeunload = null;
    await transport.disconnect().catch((err) => terminal.writeLine(err));
    button.disabled = false;
  }
}

if (!navigator.serial) {
  button.hidden = true;
  status("This browser can't use USB devices. Open this page in Chrome or Edge on a computer.");
} else {
  try {
    const response = await fetch("./firmware.bin");
    if (!response.ok) throw new Error(`firmware.bin: HTTP ${response.status}`);
    const image = await readImage(new Uint8Array(await response.arrayBuffer()));
    button.textContent = `Install version ${image.version}`;
    if (image.build) {
      $("build").querySelector("code").textContent = image.build;
      $("build").hidden = false;
    }
    button.onclick = () => install(image);
    button.disabled = false;
  } catch (err) {
    terminal.writeLine(err);
    status("Couldn't load the firmware. Reload the page to try again.", "failed");
  }
}
