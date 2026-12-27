// Injected into the temporary smoke-test page only. Run against the local simulator.
window.addEventListener("TrunkApplicationStarted", () => {
  const element = id => document.getElementById(id);
  const click = id => element(id).click();
  const state = () => window.bulbTextCmd("status").state;
  const check = (value, message) => {
    if (!value) throw new Error(message);
  };

  const bulbTop = () => element("bulb-canvas").getBoundingClientRect().top;
  const top = bulbTop();
  for (const tab of ["tab-patterns", "tab-custom", "tab-white"]) {
    click(tab);
    check(bulbTop() === top, `Bulb moved on ${tab}`);
    // A shorter tab clamps the scroll position of a longer one.
    scrollTo(0, 95);
    check(bulbTop() === top, `Bulb scrolled away on ${tab}`);
  }
  scrollTo(0, 0);
  click("tab-color");
  click("swatch-1");
  check(element("tab-color").getAttribute("aria-pressed") === "true", "White changed tabs");
  check(state().mode.color.w === 255, "Lost white channel");
  click("tab-custom");
  click("step-1");
  click("picker-rgbw");
  const field = element("hex-color");
  field.focus();
  field.value = "#ff80000c";
  const apply = document.querySelector("#hex-form button");
  apply.focus();
  apply.click();
  click("duplicate-stop");
  click("step-right");
  for (let i = 0; i < 3; i++) click("add-stop");
  click("btn-presets");
  click("save-mode");
  click("slot-7");
  click("tab-patterns");
  click("pat-christmas");
  check(state().mode.pattern === "christmas", "Holiday did not start");
  check(element("label-pat-intensity").textContent === "Fade sharpness" && element("sl-pat-intensity").checkVisibility(), "Missing fade control");
  click("btn-presets");
  click("slot-7");
  const loop = state().mode.custom;
  check(loop.len === 8 && element("add-stop").disabled, "Expected a full sequence");
  for (const index of [1, 3]) {
    const { r, g, b, w } = loop.stops[index].color;
    check(r === 255 && g === 128 && b === 0 && w === 12, "RGBW step did not survive recall");
  }
  click("btn-settings");
  const batteryTime = () => element("battery-time-label").textContent + ": " + element("battery-time").textContent;
  check(/^Estimated runtime: ~\d/.test(batteryTime()), batteryTime());
  click("sim-charge");
  check(/^Time to full: ~.*\(1500 mA\)$/.test(batteryTime()), batteryTime());
  document.body.dataset.smoke = "passed";
});
