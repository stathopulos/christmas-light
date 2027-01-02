// Injected into the temporary smoke-test page only. Replaces Chrome's Bluetooth with a fake that
// passes each read and write to a simulated bulb in smoke-web. The bulb answers in Rust, so
// nothing here knows the protocol. GATT holds the UUIDs from bulb-core.
(() => {
  const error = (name, message) => new DOMException(message, name);
  const gone = () => error("NetworkError", "GATT Server is disconnected.");

  let link = null; // The bulb accepts one connection at a time.
  let writes = 0;
  let reports = 0;
  let hasDiagnostics = false;
  let invalidReport = null;
  let opLog = [];
  // One-time events right before an operation. They can fail it, delay it or cut the connection.
  const before = new Map();
  const step = async name => {
    const event = before.get(name);
    before.delete(name);
    return event?.();
  };
  const fail = (name, err) => before.set(name, () => { throw err; });
  const hold = name => {
    let release;
    const released = new Promise(resolve => release = resolve);
    before.set(name, () => released);
    return release;
  };

  // Chrome can reject operations that overlap, and rejects the current one when the bulb is lost.
  const operation = async (on, name, run) => {
    if (!on || link !== on) throw gone();
    if (on.busy) throw error("NetworkError", "GATT operation already in progress.");
    on.busy = true;
    opLog.push(name);
    try {
      return await Promise.race([on.lost, (async () => {
        await step(name);
        if (link === on) return run();
      })()]);
    } finally {
      on.busy = false;
    }
  };

  const characteristic = (on, name) => {
    const it = new EventTarget();
    const update = async () => {
      const response = await fetch(`/gatt/${name}`);
      if (!response.ok) throw error("NetworkError", "GATT operation failed for unknown reason.");
      const buffer = await response.arrayBuffer();
      if (link !== on) return;
      it.value = new DataView(buffer);
      if (invalidReport === name) it.value.setUint8(0, 255); // Full length, unsupported version.
      it.dispatchEvent(new Event("characteristicvaluechanged"));
      return it.value;
    };
    const write = async bytes => {
      const { ok } = await fetch(`/gatt/${name}`, { method: "POST", body: bytes });
      if (!ok) throw error("NotSupportedError", "GATT operation failed for unknown reason.");
      writes++;
      report();
    };
    return Object.assign(it, {
      properties: { write: name === "command", writeWithoutResponse: name === "command" },
      update,
      readValue: () => operation(on, `read ${name}`, update),
      startNotifications: () => operation(on, `subscribe ${name}`, () => {
        on.subscribed.add(it);
        return it;
      }),
      writeValueWithResponse: bytes => operation(on, "write", () => write(bytes)),
      // Chrome on a Mac resolves this before sending, so nobody learns of a failure.
      async writeValueWithoutResponse(bytes) {
        if (link !== on) throw gone();
        const ready = step("write");
        on.sent = on.sent.then(() => ready).then(() => link === on && write(bytes)).catch(() => {});
      },
    });
  };

  // Like the firmware, notify after every command and whenever the bulb changes by itself.
  const report = () => {
    const on = link;
    if (!on) return;
    on.reporting++;
    on.reported = on.reported.then(async () => {
      for (const it of on.subscribed) await it.update();
      on.reporting--;
      reports++;
    });
    return on.reported;
  };

  let activeDevice;
  const drop = () => {
    const { lose } = link;
    link = null;
    lose(gone());
    activeDevice.dispatchEvent(new Event("gattserverdisconnected"));
  };

  const makeDevice = (id, name) => {
    const dev = Object.assign(new EventTarget(), {
      id,
      name,
      gatt: {
        get connected() {
          return !!link && activeDevice === dev;
        },
        async connect() {
          await step("connect");
          if (link && activeDevice === dev) return dev.gatt;
          const on = { subscribed: new Set(), found: {}, reporting: 0, sent: Promise.resolve(), reported: Promise.resolve() };
          on.lost = new Promise((_, reject) => on.lose = reject);
          on.lost.catch(() => {});
          activeDevice = dev;
          link = on;
          return dev.gatt;
        },
        disconnect: () => link && activeDevice === dev && drop(),
        async getPrimaryService(service) {
          const on = link;
          return operation(on, "find service", () => {
            if (service !== GATT.service) throw error("NotFoundError", "No Services found in device.");
            return {
              getCharacteristic(uuid) {
                const charName = Object.keys(GATT).find(key => GATT[key] === uuid);
                return operation(on, `find ${charName}`, () => {
                  if (charName === "diagnostics" && !hasDiagnostics) {
                    throw error("NotFoundError", "No Characteristics matching UUID found in Service.");
                  }
                  return on.found[charName] ??= characteristic(on, charName);
                });
              },
            };
          });
        },
      },
    });
    return dev;
  };
  const device = makeDevice("bulb-1", "Mantel");
  const twinDevice = makeDevice("bulb-2", "Mantel");
  let chosenDevice = device;
  activeDevice = device;
  Object.defineProperty(navigator, "bluetooth", {
    value: {
      async requestDevice({ filters }) {
        await step("choose");
        if (filters[0].services[0] !== GATT.service) throw new Error("The chooser would hide the bulb");
        return chosenDevice;
      },
    },
  });

  const element = id => document.getElementById(id);
  const click = id => element(id).click();
  const check = (value, message) => {
    if (!value) throw new Error(message);
  };
  const toasts = [];
  const app = () => ({
    name: element("active-dev-name").textContent,
    via: element("transport").textContent,
    battery: element("battery").textContent,
    on: element("btn-power").getAttribute("aria-pressed") === "true",
    brightness: Number(element("sl-bri").value),
    mode: element("mode-name").textContent,
  });
  const until = async (condition, message) => {
    const deadline = performance.now() + 10_000;
    while (!await condition()) {
      check(performance.now() < deadline, `${message}. The app shows ${JSON.stringify(app())} and said ${JSON.stringify(toasts)}`);
      await new Promise(resolve => setTimeout(resolve, 10));
    }
  };
  // Every message since the last call, so an unexpected one fails too.
  const said = async (...expected) => {
    await until(() => toasts.length >= expected.length, `Expected the app to say ${JSON.stringify(expected)}`);
    const got = toasts.splice(0);
    check(JSON.stringify(got) === JSON.stringify(expected), `The app said ${JSON.stringify(got)}, not ${JSON.stringify(expected)}`);
  };

  // The bulb's own console, for its real state and for changes made without the app.
  const bulb = async (line = "status") => (await fetch("/console", { method: "POST", body: line })).json();
  const changeBulb = async line => {
    await bulb(line);
    await report();
  };
  // Wait for writes and notifications to land. A late one could hide a mistake in the next step.
  const showsBulb = mode => until(async () => {
    if (!link || link.busy || link.reporting) return false;
    const { state, telemetry } = await bulb();
    const real = {
      name: state.name,
      via: "Bluetooth",
      battery: `${telemetry.battery_pct}%`,
      on: state.power,
      brightness: state.brightness,
      mode,
    };
    return JSON.stringify(app()) === JSON.stringify(real);
  }, `The app should show ${mode}, like the bulb`);
  const connect = () => {
    click("btn-device");
    click("btn-ble");
  };
  const connected = async mode => {
    connect();
    await showsBulb(mode);
    await said("Connected to Mantel");
  };
  const disconnect = () => {
    click("btn-device");
    document.querySelector("[data-disconnect]").click();
  };
  const slide = (value, id = "sl-bri") => {
    const slider = element(id);
    slider.value = value;
    slider.dispatchEvent(new Event("input", { bubbles: true }));
  };

  // The app stops waiting for the bulb after 2 seconds. Don't blame it if the machine was that slow.
  const checkSince = (start, value, message) => check(value, performance.now() - start < 2000
    ? message
    : `The machine stalled, so this may not be the app's fault. ${message}`);
  // Faster than the bulb can answer. It should get the first and the last step.
  const drag = async (id, steps, setting) => {
    const [sent, reported, start] = [writes, reports, performance.now()];
    const first = hold("write");
    for (const value of steps) slide(value, id);
    const second = hold("write");
    first();
    await until(() => reports > reported, "The bulb should report the first step");
    check(setting((await bulb()).state) === steps[0], "The first step should go out right away");
    const [shown, last] = [element(id).value, steps.at(-1)];
    checkSince(start, shown === `${last}`, `The ${id} slider jumped back from ${last} to ${shown}`);
    second();
    await until(async () => setting((await bulb()).state) === last, `The bulb should get the last ${id} step`);
    await showsBulb("Red");
    checkSince(start, writes === sent + 2, `The bulb got ${writes - sent} steps from ${id} instead of 2`);
  };

  const tests = {
    async "connect and follow the bulb"() {
      for (const line of ["color indigo", "brightness 40", "sim battery 3700"]) await bulb(line);
      fail("choose", error("NotFoundError", "User cancelled the requestDevice() chooser."));
      connect();
      const unavailable = error("NotFoundError", "Bluetooth adapter not available.");
      fail("choose", unavailable);
      connect();
      await said(unavailable.message);
      await connected("Indigo");
      await until(async () => (await bulb()).telemetry.clock_synced, "The bulb's clock should be set");
      await changeBulb("sim button");
      await showsBulb("Off");
      await changeBulb("pattern fire");
      await showsBulb("Fire");
    },

    async "explain a paused schedule and set the time without changing it"() {
      await changeBulb("sleep schedule 17:00 22:00");
      click("btn-timer");
      const warning = element("schedule-paused");
      check(warning.hidden, "A running schedule should not need the clock");
      await fetch("/lose-clock", { method: "POST" });
      await report();
      await until(() => !warning.hidden, "Explain why the schedule is paused");
      const schedule = (await bulb()).state.sleep.schedule;
      click("sync-clock");
      await until(async () => warning.hidden && (await bulb()).telemetry.clock_synced,
        "Hide the warning after the clock is set");
      check(JSON.stringify((await bulb()).state.sleep.schedule) === JSON.stringify(schedule),
        "Setting the time changed the schedule");
      element("timer").close();
      await changeBulb("sleep schedule off");
    },

    async "choose how a sleeping bulb wakes without overwriting other settings"() {
      await changeBulb("sleep schedule 17:00 22:00");
      await changeBulb("sleep blewake 65");
      const original = (await bulb()).state.sleep;
      click("btn-timer");
      const menu = element("bluetooth-wake");
      const enabled = () => element("button-wake").getAttribute("aria-checked") === "true";
      const choose = seconds => {
        menu.value = String(seconds);
        menu.dispatchEvent(new Event("change", { bubbles: true }));
      };
      const expect = async (button, seconds) => {
        const expected = { ...original, wake_on_button: button, ble_wake_interval_secs: seconds };
        await until(async () => !link.busy && !link.reporting &&
          JSON.stringify((await bulb()).state.sleep) === JSON.stringify(expected),
          `Preserve the full configuration with button ${button} and interval ${seconds}`);
        check(enabled() === button, "Button wake switch and bulb disagree");
      };
      check(menu.value === "custom" && menu.selectedOptions[0].textContent.includes("65"),
        "Keep the interval set by a different client");
      const question = element("wake-confirm");
      try {
        click("button-wake");
        await expect(false, 65);
        choose(300);
        await expect(false, 300);
        const sent = writes;
        choose(0);
        check(menu.value === "300" && !question.hidden && question.textContent.includes("USB"),
          "Keep the previous interval until the user confirms");
        check(document.activeElement === element("cancel-wake-off"), "Cancel should receive focus");
        click("cancel-wake-off");
        check(question.hidden && document.activeElement === menu, "Cancel returns to the wake selector");
        await expect(false, 300);
        check(writes === sent, "Cancelling must not restart the timer");
        choose(0);
        await changeBulb("sleep blewake 60");
        await until(() => menu.value === "60" && question.hidden, "Drop stale confirmation after a wake change");
        check(document.activeElement === menu, "Invalidating a pending warning returns focus to the selector");
        click("confirm-wake-off");
        await expect(false, 60);
        choose(0);
        await changeBulb("sleep timer 15 fade=7");
        await until(() => !element("timer-restart").hidden, "Receive a concurrent timer change");
        check(!question.hidden, "An unrelated timer change must leave the wake choice open");
        original.timer_mins = 15;
        original.fade_out_secs = 7;
        click("confirm-wake-off");
        await expect(false, 0);
        check(element("wake-hint").textContent.includes("USB"), "Explain how to wake the bulb");
        click("button-wake");
        await expect(true, 0);
        click("button-wake");
        check(enabled() && !question.hidden, "Also confirm the last button wake");
        element("timer").close();
        click("btn-timer");
        check(question.hidden && enabled(), "Closing Timer cancels the pending change");
        choose(30);
        await expect(true, 30);
        await changeBulb("sleep blewake 65535");
        await until(() => menu.value === "custom" && element("wake-hint").textContent.includes("10 minutes"),
          "Show the firmware limit for long custom intervals");
        choose(30);
        await expect(true, 30);
        await changeBulb("sleep off");
      } finally {
        element("timer").close();
      }
      await changeBulb("sleep schedule off");
    },

    async "change the light"() {
      click("btn-power");
      await until(async () => !(await bulb()).state.power, "The bulb should turn off");
      await showsBulb("Off");
      click("tab-color");
      click("swatch-3");
      await until(async () => (await bulb()).state.mode.color?.r === 255, "The bulb should turn red");
      await showsBulb("Red");
    },

    async "drag sliders faster than the bulb can follow"() {
      await drag("sl-bri", [200, 170, 140, 110, 80, 60], state => state.brightness);
      click("btn-timer");
      await drag("sl-fade", [100, 200, 300, 400, 500], state => state.sleep.fade_out_secs);
      click("btn-settings");
      await drag("sl-power-cap", [340, 330, 320, 310, 300], state => state.power_limit_ma);
      document.querySelector("dialog[open]").close();
    },

    async "make other changes while the bulb is busy"() {
      const sent = writes;
      const busy = hold("write");
      slide(50);
      click("swatch-6");
      click("btn-power");
      click("swatch-9");
      for (const slot of ["slot-0", "slot-1"]) {
        click("btn-presets");
        click("save-mode");
        click(slot);
      }
      slide(40);
      slide(30);
      busy();
      await until(() => writes >= sent + 7, "The changes should follow");
      await showsBulb("Indigo");
      await said("Saved preset 1", "Saved preset 2");
      const { state, message } = await bulb("presets");
      check(state.power && state.brightness === 30, "The last changes should win");
      check(message.match(/\(bri=50\)/g)?.length === 2, `Both presets should be saved. The bulb has ${message}`);
      check(writes === sent + 7, "Only the slider step should be skipped");
    },

    async "lose a change"() {
      const lost = error("NetworkError", "GATT operation failed for unknown reason.");
      const sent = writes;
      for (const change of [() => click("btn-power"), () => slide(90), () => click("swatch-3")]) {
        fail("write", lost);
        change();
        await said(lost.message);
        await showsBulb("Indigo");
      }
      check(writes === sent, "The app waited 2 seconds and asked for the bulb's state, instead of reading it right away");
      // Reading the bulb's state must not undo a newer change, including power.
      fail("write", lost);
      slide(90);
      const read = hold("read state");
      await said(lost.message);
      const newer = hold("write");
      slide(120);
      read();
      await until(() => !before.has("write"), "The next change should still go out");
      check(app().brightness === 120, `The slider jumped back to ${app().brightness}`);
      newer();
      await showsBulb("Indigo");
      check((await bulb()).state.brightness === 120, "The next change should work");

      fail("write", lost);
      slide(80);
      const readForPower = hold("read state");
      await said(lost.message);
      const powerWrite = hold("write");
      click("btn-power");
      readForPower();
      await until(() => !before.has("write"), "Power off should still go out");
      check(!app().on, "Recovery read turned the UI back on while Power Off was pending");
      powerWrite();
      await showsBulb("Off");
      click("btn-power");
      await showsBulb("Indigo");

      // A single failed recovery read retries; a persistent failure releases the bulb.
      fail("write", lost);
      fail("read state", lost);
      click("btn-power");
      await said(lost.message);
      await showsBulb("Indigo");

      fail("write", lost);
      before.set("read state", () => {
        fail("read state", lost);
        throw lost;
      });
      click("btn-power");
      await said(lost.message, "Bluetooth disconnected");
      check(!link && app().via === "Simulator", "Unrecoverable reread should disconnect");
      await connected("Indigo");
    },

    async "drop out with changes waiting, then come back"() {
      const sent = writes;
      hold("write");
      slide(250);
      click("swatch-3");
      click("btn-power");
      drop();
      await said("Bluetooth paused. Reconnect from the bulb list.");
      check(app().via === "Simulator", "The app should let go of the bulb");
      check(!link, "The app reconnected without a request");
      click("btn-device");
      const reconnect = () => {
        const button = document.querySelector("[data-reconnect]");
        check(button?.textContent.includes("Mantel"), "The last bulb should be available to reconnect");
        button.click();
      };
      before.set("choose", () => { throw new Error("Reconnect should skip the chooser"); });
      const finishCancelled = hold("connect");
      reconnect();
      const cancel = document.querySelector("[data-disconnect]");
      check(cancel?.textContent === "Cancel", "A reconnection that takes long should be possible to cancel");
      cancel.click();
      await said("Bluetooth disconnected");
      reconnect();
      finishCancelled(); // It must not take the link from the new attempt.
      await showsBulb("Indigo");
      await said("Connected to Mantel");
      before.delete("choose");
      click("btn-device");
      check(!document.querySelector("[data-reconnect]"), "The stale reconnect action should be gone");
      element("devices").close();
      await until(() => writes === sent + 1, "Only the clock should be sent");
    },

    async "disconnect during a change"() {
      hold("write");
      click("btn-power");
      disconnect();
      await until(() => app().via === "Simulator", "The app should let go of the bulb");
      check(!link, "The bulb is still connected");
      await said("Bluetooth disconnected");
    },

    async "pick the same bulb again"() {
      const found = hold("find service");
      connect();
      await until(() => link, "The first pick should connect");
      before.set("choose", () => { setTimeout(found); });
      connect();
      await showsBulb("Indigo");
      await said("Still connecting to Mantel", "Connected to Mantel");
      // It can be busy, and another bulb can be on screen.
      const written = hold("write");
      click("btn-power");
      click("btn-device");
      document.querySelector("[data-device='local-1']").click();
      check(app().via === "Simulator", "Another bulb should be on screen");
      connect();
      await said("Connected to Mantel");
      written();
      await showsBulb("Off");
      click("btn-power");
      await showsBulb("Indigo");
      disconnect();
      await said("Bluetooth disconnected");
    },

    async "choose another bulb while one connects"() {
      const found = hold("find service");
      connect();
      await until(() => link, "The pick should connect");
      const choose = id => {
        click("btn-device");
        document.querySelector(`[data-device='${id}']`).click();
      };
      choose("local-1");
      found();
      await said("Connected to Mantel");
      check(app().via === "Simulator", "A slow connection replaced a newer choice");
      choose("ble:bulb-1");
      await showsBulb("Indigo");
      disconnect();
      await said("Bluetooth disconnected");
    },

    async "fail to connect, then succeed"() {
      const missing = error("NotFoundError", "No Characteristics matching UUID found in Service.");
      fail("find command", missing);
      connect();
      await said(missing.message);
      check(!link, "A bulb without a characteristic is still connected");
      const subFail = error("NetworkError", "GATT notification start failed.");
      fail("subscribe state", subFail);
      connect();
      await said(subFail.message);
      check(!link && app().via === "Simulator", "Failed state subscription kept the bulb connected");
      for (const moment of ["find state", "read telemetry"]) {
        before.set(moment, drop);
        connect();
        await said("Bluetooth disconnected");
        check(app().via === "Simulator", "The app shows a bulb that dropped out");
      }
      for (const kind of ["state", "telemetry"]) {
        const initialWrites = writes;
        invalidReport = kind;
        connect();
        await said("Cannot read bulb " + kind + ". Reconnect to retry.");
        invalidReport = null;
        check(!link && app().via === "Simulator" && writes === initialWrites,
          "Invalid " + kind + " must release the link before any write");
      }
      // Someone presses the button after the app has read the state.
      before.set("read telemetry", () => changeBulb("sim button"));
      await connected("Off");
      click("btn-power");
      await showsBulb("Indigo");
      disconnect();
      await said("Bluetooth disconnected");
      // The app can miss its first look at the bulb and still catch up.
      fail("read state", error("NetworkError", "GATT operation failed for unknown reason."));
      await connected("Indigo");
    },

    async "show diagnostics, recovery warning, copy fallback, reconnect and blocked storage"() {
      const hexToBytes = hex => Uint8Array.from(hex.match(/../g), pair => parseInt(pair, 16));
      const setDiagnostics = async bytes => {
        hasDiagnostics = bytes !== null;
        await fetch("/diagnostics", {
          method: "POST",
          body: bytes ?? new Uint8Array(0),
        });
      };
      // Fixture from crates/bulb-testkit/fixtures/e77feae/diagnostics.json (recovery cleared first).
      const fixtureCrash = hexToBytes(
        "0100020301020304050607083930000000000000000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f024223014234123840"
      );
      const expectedReport =
        "crash=exception uptime_ms=12345 in_a_row=3 build_id=000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f\n" +
        "CRASH text withheld\n" +
        "CRASH pc 0x42012342 0x40381234";

      // Older firmware without Diagnostics shows no banner or settings diagnostics section.
      check(element("diag-banner").hidden, "Older firmware should show no diagnostics banner");
      click("btn-settings");
      check(element("diag-section").hidden, "Older firmware should hide settings diagnostics");
      element("settings").close();
      disconnect();
      await said("Bluetooth disconnected");

      // Clean no-record diagnostics ([1, 0, 0]) shows no warning and reads after telemetry, before clock sync.
      await setDiagnostics(Uint8Array.of(1, 0, 0));
      opLog = [];
      await connected("Indigo");
      await until(async () => (await bulb()).telemetry.clock_synced, "Clock should sync after diagnostics read");
      const orderOk = () => {
        const rs = opLog.indexOf("read state");
        const rt = opLog.indexOf("read telemetry");
        const rd = opLog.indexOf("read diagnostics");
        const wr = opLog.indexOf("write");
        return rs >= 0 && rs < rt && rt < rd && rd < wr;
      };
      check(orderOk(), `Unexpected connect GATT order: ${JSON.stringify(opLog)}`);
      check(element("diag-banner").hidden, "Clean diagnostics should hide banner");
      click("btn-settings");
      const clean = element("diag-clean");
      check(element("settings").open && clean.checkVisibility() && clean.textContent === "No crash report stored.",
        "Settings should confirm the clean diagnostics read");
      check(element("diag-recovery").hidden && element("diag-report-details").hidden,
        "Clean diagnostics should show neither recovery nor a report");
      element("settings").close();

      click("btn-device");
      document.querySelector("[data-device='local-1']").click();
      click("btn-settings");
      check(element("diag-section").hidden && clean.hidden, "Simulator inherited clean Bluetooth diagnostics");
      element("settings").close();
      click("btn-device");
      document.querySelector("[data-device='ble:bulb-1']").click();
      click("btn-settings");
      check(clean.checkVisibility(), "Returning to the bulb should restore its clean result");
      element("settings").close();
      disconnect();
      await said("Bluetooth disconnected");
      check(element("diag-section").hidden && clean.hidden, "Disconnect leaked clean diagnostics");

      // Recovery active without crash record ([1, 1, 0]) shows persistent temporary settings warning.
      await setDiagnostics(Uint8Array.of(1, 1, 0));
      await connected("Indigo");
      check(!element("diag-banner").hidden && !element("diag-banner-recovery").hidden,
        "Recovery warning should be visible on main screen");
      check(element("diag-banner-crash").hidden, "No crash notice without a record");
      click("diag-banner");
      check(clean.hidden, "Recovery must not show a clean result");
      check(element("settings").open && !element("diag-recovery").hidden && element("diag-report-details").hidden,
        "Recovery settings should show warning without crash report");
      element("settings").close();
      check(!element("diag-banner").hidden && !element("diag-banner-recovery").hidden,
        "Recovery warning must remain visible after closing settings");
      disconnect();
      await said("Bluetooth disconnected");
      check(element("diag-banner").hidden, "Recovery warning must clear on disconnect");

      // New crash report: notice stays until viewed, localStorage stores only token, not full report.
      localStorage.clear();
      await setDiagnostics(fixtureCrash);
      await connected("Indigo");
      check(!element("diag-banner").hidden && !element("diag-banner-crash").hidden,
        "New crash notice should show");
      check(element("diag-banner-recovery").hidden, "Recovery should be hidden when flag is clear");
      check(localStorage.getItem("lastViewedCrash.bulb-1") === null,
        "Crash must not be acknowledged before viewing");

      // Opening Settings alone must not acknowledge the crash until the report is opened.
      click("btn-settings");
      check(!element("diag-report-details").hidden && !element("diag-report-details").open,
        "Crash report should start collapsed when opening Settings directly");
      check(clean.hidden, "A stored report must not show a clean result");
      check(!element("diag-new-badge").hidden, "Unviewed report should show New badge");
      check(localStorage.getItem("lastViewedCrash.bulb-1") === null,
        "Opening Settings without expanding report must not acknowledge crash");
      element("settings").close();
      check(!element("diag-banner").hidden, "Crash notice should still show until report is viewed");

      // Opening the report via the banner reveals the redacted report and acknowledges per-device token.
      click("diag-banner");
      check(element("settings").open && element("diag-report-details").open,
        "Banner should open Settings with the crash report expanded");
      check(element("diag-report").textContent === expectedReport,
        `Unexpected report text: ${JSON.stringify(element("diag-report").textContent)}`);
      check(localStorage.getItem("lastViewedCrash.bulb-1") === "0102030405060708",
        "Viewed crash should persist only its event token");
      for (let i = 0; i < localStorage.length; i++) {
        const val = localStorage.getItem(localStorage.key(i)) || "";
        check(!val.includes("CRASH") && !val.includes("uptime_ms"),
          "Full crash report must never be persisted in localStorage");
      }
      check(element("diag-banner").hidden, "Crash notice should disappear once viewed");

      const clipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard");
      const copies = [];
      let allowed = false;
      Object.defineProperty(navigator, "clipboard", {
        configurable: true,
        value: { async writeText(text) { if (!allowed) throw new Error("blocked"); copies.push(text); } },
      });
      try {
        click("btn-copy-report");
        await said("Select the report text to copy");
        allowed = true;
        click("btn-copy-report");
        await said("Crash report copied");
        check(copies.length === 1 && copies[0] === expectedReport, "Copy should have the exact report");
        check(element("copy-report-label").textContent === "Copied", "Copy button should show Copied");
      } finally {
        if (clipboard) Object.defineProperty(navigator, "clipboard", clipboard);
        else delete navigator.clipboard;
      }
      element("settings").close();

      // Switching to simulator must not leak report or warning.
      click("btn-device");
      document.querySelector("[data-device='local-1']").click();
      check(element("diag-banner").hidden && element("diag-report").textContent === "",
        "Switching to simulator leaked diagnostics");
      click("btn-device");
      document.querySelector("[data-device='ble:bulb-1']").click();

      // Drop out and reconnect with recovery bit toggled ON + trailing extension bytes:
      // recovery warning shows, same crash stays acknowledged, GATT order stays serialized.
      const withRecoveryAndExt = Uint8Array.of(...fixtureCrash, 0xff, 0x01);
      withRecoveryAndExt[1] = 1;
      await setDiagnostics(withRecoveryAndExt);
      drop();
      await said("Bluetooth paused. Reconnect from the bulb list.");
      check(element("diag-banner").hidden && element("diag-report").textContent === "",
        "Disconnecting leaked diagnostics");
      opLog = [];
      click("btn-device");
      document.querySelector("[data-reconnect]").click();
      await showsBulb("Indigo");
      await said("Connected to Mantel");
      await until(async () => (await bulb()).telemetry.clock_synced, "Clock should sync on reconnect");
      check(orderOk(), `Unexpected reconnect GATT order: ${JSON.stringify(opLog)}`);
      check(!element("diag-banner-recovery").hidden && element("diag-banner-crash").hidden,
        "Toggling recovery and adding extension bytes must not re-alert the same crash");
      disconnect();
      await said("Bluetooth disconnected");

      // Truncated / malformed packet shows no warning and retains the acknowledged token.
      await setDiagnostics(fixtureCrash.slice(0, -1));
      await connected("Indigo");
      check(element("diag-banner").hidden, "Truncated diagnostics must not show a warning");
      click("btn-settings");
      check(element("diag-section").hidden && clean.hidden, "Truncated diagnostics must not show a clean result");
      element("settings").close();
      check(localStorage.getItem("lastViewedCrash.bulb-1") === "0102030405060708",
        "Malformed diagnostics must retain acknowledged token");
      disconnect();
      await said("Bluetooth disconnected");

      await setDiagnostics(fixtureCrash);
      await connected("Indigo");
      check(element("diag-banner").hidden, "Same crash after malformed read should remain acknowledged");
      disconnect();
      await said("Bluetooth disconnected");

      // Successful no-record read clears the acknowledged token so a later matching event is new.
      await setDiagnostics(Uint8Array.of(1, 0, 0));
      await connected("Indigo");
      check(localStorage.getItem("lastViewedCrash.bulb-1") === null,
        "Successful no-record read should clear localStorage acknowledgement");
      disconnect();
      await said("Bluetooth disconnected");

      await setDiagnostics(fixtureCrash);
      await connected("Indigo");
      check(!element("diag-banner-crash").hidden,
        "Crash after a successful no-record clear should alert again");
      click("diag-banner");
      element("settings").close();
      disconnect();
      await said("Bluetooth disconnected");

      // Changing only the event ID marks a new crash; expanding it via Settings summary acknowledges it.
      const nextEvent = fixtureCrash.slice();
      nextEvent[4] = 9;
      await setDiagnostics(nextEvent);
      await connected("Indigo");
      check(!element("diag-banner-crash").hidden, "New event ID should show a new crash notice");
      click("btn-settings");
      check(!element("diag-report-details").open && localStorage.getItem("lastViewedCrash.bulb-1") === "0102030405060708",
        "Opening Settings alone should keep the previous token until the new report is expanded");
      click("diag-report-summary");
      await until(() => element("diag-banner").hidden && localStorage.getItem("lastViewedCrash.bulb-1") === "0902030405060708",
        "Expanding the report summary in Settings should acknowledge the new crash");
      element("settings").close();
      disconnect();
      await said("Bluetooth disconnected");

      // Another bulb with the same name ("Mantel") has its own per-device acknowledgement.
      chosenDevice = twinDevice;
      await setDiagnostics(nextEvent);
      await connected("Indigo");
      check(!element("diag-banner-crash").hidden,
        "A second bulb with the same name must not inherit bulb-1 acknowledgement");
      disconnect();
      await said("Bluetooth disconnected");
      chosenDevice = device;

      // Blocked localStorage must not break diagnostics, in-session acknowledgement, or no-record clearing.
      const origGet = Storage.prototype.getItem;
      const origSet = Storage.prototype.setItem;
      const origRemove = Storage.prototype.removeItem;
      const blocked = () => { throw error("SecurityError", "Storage blocked"); };
      Storage.prototype.getItem = blocked;
      Storage.prototype.setItem = blocked;
      Storage.prototype.removeItem = blocked;
      try {
        const blockedEvent = fixtureCrash.slice();
        blockedEvent[4] = 77;
        await setDiagnostics(blockedEvent);
        await connected("Indigo");
        check(!element("diag-banner-crash").hidden, "Blocked storage should still show new crash");
        click("diag-banner");
        check(element("diag-banner").hidden, "Blocked storage should still acknowledge in session");
        element("settings").close();
        drop();
        await said("Bluetooth paused. Reconnect from the bulb list.");
        click("btn-device");
        document.querySelector("[data-reconnect]").click();
        await showsBulb("Indigo");
        await said("Connected to Mantel");
        check(element("diag-banner").hidden, "Blocked storage should keep in-session acknowledgement on reconnect");
        disconnect();
        await said("Bluetooth disconnected");
      } finally {
        Storage.prototype.getItem = origGet;
        Storage.prototype.setItem = origSet;
        Storage.prototype.removeItem = origRemove;
        await setDiagnostics(null);
      }
    },
  };

  window.addEventListener("TrunkApplicationStarted", async () => {
    let result = "passed";
    let current;
    try {
      new MutationObserver(records => {
        for (const { addedNodes } of records) for (const node of addedNodes) toasts.push(node.textContent);
      }).observe(element("toast"), { childList: true });
      for (const [name, run] of Object.entries(tests)) {
        current = name;
        await run();
        await said();
      }
    } catch (err) {
      result = `${current}: ${err.message}`;
    }
    fetch("/result", { method: "POST", body: result });
  });
})();
