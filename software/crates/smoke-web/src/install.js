// Injected into the temporary smoke-test page only. Replaces the USB port with
// the serial port of an emulated ESP32-C3 and installs the bundled firmware.
(() => {
  let socket;
  let reset = false;
  const port = {
    getInfo: () => ({ usbVendorId: 0x303a, usbProductId: 0x1001 }),
    async open() {
      socket = new WebSocketStream(SERIAL_URL, { protocols: ["binary"] });
      const { readable, writable } = await socket.opened;
      port.readable = readable.pipeThrough(new TransformStream({
        transform: (chunk, out) => out.enqueue(new Uint8Array(chunk)),
      }));
      port.writable = writable;
    },
    async close() {
      socket.close();
      port.readable = port.writable = null;
    },
    // The emulator has no USB control lines. It starts in download mode instead.
    async setSignals({ requestToSend }) {
      if (requestToSend) reset = true;
      else if (requestToSend === false && reset) port.restarted = true;
    },
  };
  Object.defineProperty(navigator, "serial", { value: { requestPort: async () => port } });

  const status = document.getElementById("status");
  const button = document.getElementById("install");
  new MutationObserver((_, observer) => {
    if (!button.disabled && !button.dataset.clicked) {
      button.dataset.clicked = "true";
      button.click();
    }
    if (status.textContent.startsWith("Installing")) reset = port.restarted = false;
    if (!status.className) return;
    observer.disconnect();
    const log = `${status.textContent}\n${document.getElementById("log").textContent}`;
    const passed = status.className === "done" && port.restarted;
    const { innerText } = document.getElementById("build");
    fetch("/result", { method: "POST", body: passed ? `installed ${innerText}` : log });
  }).observe(document.body, { attributes: true, childList: true, subtree: true });
})();
