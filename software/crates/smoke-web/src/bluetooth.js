// Injected into the temporary smoke-test page only. Replaces Chrome's Bluetooth with a fake that
// passes each read and write to a simulated bulb in smoke-web. The bulb answers in Rust, so
// nothing here knows the protocol. GATT holds the UUIDs from bulb-core.
(() => {
  const error = (name, message) => new DOMException(message, name);
  const gone = () => error("NetworkError", "GATT Server is disconnected.");

  let link = null; // The bulb accepts one connection at a time.
  let writes = 0;
  let reports = 0;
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
      const buffer = await response.arrayBuffer();
      if (link !== on) return;
      it.value = new DataView(buffer);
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

  const drop = () => {
    const { lose } = link;
    link = null;
    lose(gone());
    device.dispatchEvent(new Event("gattserverdisconnected"));
  };

  const device = Object.assign(new EventTarget(), {
    id: "bulb-1",
    name: "Mantel",
    gatt: {
      get connected() {
        return !!link;
      },
      async connect() {
        await step("connect");
        if (link) return device.gatt;
        const on = { subscribed: new Set(), found: {}, reporting: 0, sent: Promise.resolve(), reported: Promise.resolve() };
        on.lost = new Promise((_, reject) => on.lose = reject);
        on.lost.catch(() => {});
        link = on;
        return device.gatt;
      },
      disconnect: () => link && drop(),
      async getPrimaryService(service) {
        const on = link;
        return operation(on, "find service", () => {
          if (service !== GATT.service) throw error("NotFoundError", "No Services found in device.");
          return {
            getCharacteristic(uuid) {
              const name = Object.keys(GATT).find(key => GATT[key] === uuid);
              return operation(on, `find ${name}`, () => on.found[name] ??= characteristic(on, name));
            },
          };
        });
      },
    },
  });
  Object.defineProperty(navigator, "bluetooth", {
    value: {
      async requestDevice({ filters }) {
        await step("choose");
        if (filters[0].services[0] !== GATT.service) throw new Error("The chooser would hide the bulb");
        return device;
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
      await drag("sl-power-cap", [440, 430, 420, 410, 400], state => state.power_limit_ma);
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
      const reconnect = document.querySelector("[data-reconnect]");
      check(reconnect?.textContent.includes("Mantel"), "The last bulb should be available to reconnect");
      before.set("choose", () => { throw new Error("Reconnect should skip the chooser"); });
      reconnect.click();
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
