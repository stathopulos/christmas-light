(async () => {
  const $ = id => document.getElementById(id);
  const report = body => fetch("/result", { method: "POST", body });
  const wait = async predicate => {
    for (let i = 0; i < 2000; i++) {
      if (predicate()) return;
      if (!$("again").hidden) break;
      await new Promise(resolve => setTimeout(resolve, 20));
    }
    throw Error($("status").textContent);
  };
  const select = (id, bytes) => {
    const files = new DataTransfer();
    files.items.add(new File([bytes], id));
    $(id).files = files.files;
    $(id).dispatchEvent(new Event("change"));
  };
  // Exercise discovery, read and write timeouts without spending the whole smoke budget.
  let releaseDiscovery;
  if (scenario === "stalled") {
    const schedule = window.setTimeout;
    window.setTimeout = (fn, ms, ...args) =>
      schedule(fn, ms === 10000 ? 150 : ms === 3000 ? 50 : ms, ...args);
  }
  let links = 0, requests = 0, writes = 0, keptReads = 0, mismatch = false;
  const check = ok => { if (!ok) mismatch = true; };
  let busy = false, retried = false;
  const install = fixture.writes.length - 2;
  const changedChallenge = ["switched", "newer", "receiving"].includes(scenario);
  const channel = {
    async readValue() {
      if (!gatt.connected) throw Error();
      if (scenario === "stalled" && links === 3) return new Promise(() => {});
      if (scenario === "stalled" && links === 5) releaseDiscovery({});
      const kept = writes === fixture.writes.length;
      if (kept) keptReads++;
      let bytes = scenario === "older" ? fixture.newer : fixture.installed;
      // Both the initial review and the post-unlock read must still pass.
      if (changedChallenge && writes === 1) bytes = fixture[scenario];
      if (scenario === "stale") bytes = fixture.stale;
      if (links > 1) bytes = fixture[scenario] || fixture.trial;
      if (busy) bytes = fixture.busy;
      if (kept) bytes = fixture.kept;
      return new DataView(new Uint8Array([99, ...bytes, 99]).buffer, 1, bytes.length);
    },
    async writeValueWithResponse(bytes) {
      if (scenario === "stalled" && links === 4) return new Promise(() => {});
      const expected = fixture.writes[writes++];
      check(expected?.length === bytes.length && bytes.every((b, i) => b === expected[i]));
      if (scenario === "cancel" && writes === 4) {
        $("cancel").click();
        return;
      }
      if (writes === fixture.writes.length && !retried) {
        busy = retried = true;
        writes--;
        throw Error();
      }
      busy = false;
      if ((scenario === "interrupt" && writes === 4) || writes === install || writes === fixture.writes.length) {
        // Lose the link mid-transfer, the Install reply or the confirmation reply.
        gatt.disconnect();
        throw Error();
      }
    },
  };
  const gatt = {
    disconnect() { this.connected = false; },
    async connect() {
      links++;
      // The tab leaves while the OS is reconnecting. The late connection
      // must be released without confirming the trial.
      if (scenario === "pagehide" && links === 2) {
        window.dispatchEvent(new PageTransitionEvent("pagehide"));
      }
      this.connected = true;
      return this;
    },
    async getPrimaryService(uuid) {
      check(uuid === fixture.service);
      return { async getCharacteristic(id) {
        check(id === fixture.characteristic);
        if (scenario === "stalled" && links === 2) {
          return new Promise(resolve => { releaseDiscovery = resolve; });
        }
        return channel;
      }};
    },
  };
  Object.defineProperty(navigator, "bluetooth", { value: {
    async requestDevice(options) {
      requests++;
      if (scenario === "picker") {
        if (requests === 1) throw new DOMException("User cancelled", "NotFoundError");
        if (requests === 2) throw new DOMException("Blocked", "SecurityError");
      }
      check(JSON.stringify(options) === JSON.stringify({ filters: [{ services: [fixture.service] }] }));
      return { name: "Mantel", gatt };
    },
  }});
  try {
    await wait(() => !$("choose").disabled);
    if (scenario === "picker") {
      $("choose").click();
      await wait(() => !$("choose").disabled);
      $("choose").click();
      await wait(() => !$("choose").disabled);
      check(/permission/i.test($("status").textContent));
    }
    $("choose").click();
    await wait(() => !$("files").hidden);
    if (scenario === "picker") {
      $("cancel").click();
      return report(!mismatch && !gatt.connected && requests === 3 && !writes ? "passed" : "picker retry");
    }
    const expected = { older: "1.2.4", stale: "1.2.3" }[scenario] || "1.2.2";
    check($("bulb").textContent.includes(expected));
    const malformed = scenario === "invalid";
    const candidate = scenario === "candidate";
    select("image", new Uint8Array(malformed || candidate ? fixture[scenario] : fixture.image));
    if (scenario === "older" || candidate || malformed) {
      await wait(() => !$("again").hidden);
      const reason = malformed ? "firmware version" : "older";
      check(writes === 0 && $("credentials").hidden && !gatt.connected);
      return report(!mismatch && $("status").textContent.includes(reason) ? "passed" : "version rejection: " + $("status").textContent);
    }
    await wait(() => !$("credentials").hidden);
    check($("target").textContent.includes("1.2.3"));
    select("key", fixture.key);
    $("password").value = "test";
    $("password").dispatchEvent(new Event("input", { bubbles: true }));
    $("send").click();
    await wait(() => !$("again").hidden);
    check(!$("password").value && !$("key").files.length && !gatt.connected && requests === 1);
    check($("status").textContent.includes("Verified") === ["success", "stalled"].includes(scenario));
    if (scenario === "success") check(links === 3 && keptReads > 0 && retried);
    else if (scenario === "stalled") check(links === 6 && keptReads > 0 && retried);
    else if (scenario === "pagehide") {
      check(links === 2 && writes === install && $("status").textContent.includes("five minutes"));
    } else if (changedChallenge) {
      check(links === 1 && writes === 1 && /changed|already in progress/.test($("status").textContent));
    } else if (scenario === "small") {
      check(links === 4 && writes === install && $("status").textContent.includes("packets are too small"));
    } else if (["stale", "wrong", "prior", "rollback"].includes(scenario)) {
      check(links === 2 && writes === install);
      if (scenario === "prior") check($("status").textContent.includes("does not match"));
      if (scenario === "rollback") {
        check($("status").textContent.includes("rolled back") && !$("status").textContent.includes("five minutes"));
      }
    } else check(writes === 4 && links === 1);
    await report(mismatch ? "Unexpected GATT sequence or outcome: " + $("status").textContent : "passed");
  } catch (error) {
    await report(error.message);
  }
})();
