//! Browser bindings and input handling for the light controller.

use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

use bulb_core::{
    diagnostics::CHAR_DIAGNOSTICS_UUID, index_to_designator, BuiltinPattern, BulbName, Command,
    CustomPattern, Hsv, LightMode, PaintMotion, Rgbw, SleepConfig, TransitionMode,
    CHAR_COMMAND_UUID, CHAR_FRAME_UUID, CHAR_STATE_UUID, CHAR_TELEMETRY_UUID, LED_COUNT,
    MAX_CUSTOM_STOPS, PALETTE_SWATCHES, PRESET_COUNT, SERVICE_UUID,
};
use js_sys::{Array, Date, Function, Object, Reflect, Uint8Array};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{
    Document, Element, Event, HtmlCanvasElement, HtmlDetailsElement, HtmlDialogElement,
    HtmlElement, HtmlInputElement, HtmlSelectElement, KeyboardEvent, PointerEvent, Window,
};

use bulb_core::text_cmd::battery_time;

use crate::model::{
    format_countdown, format_hhmm, hex_to_bytes, parse_hhmm, pattern_label, pct_from_u8,
    preset_preview_css, rgbw_hex, rgbw_to_css, white_temperature, ActiveTab, AppModel,
    BuildSubMode, BulbBackend, ColorTarget, OutAction, PickerMode, TransportKind, WsStatus,
    ANIMATED_PATTERNS,
};
use crate::view::{self, COLORS, MOTIONS, PICKERS, TABS, TIMERS, TRANSITIONS, WHITES};
use crate::{bridge, canvas, icons};

// Native ranges can emit input on touch-down, before the browser decides
// whether this is a tap, a horizontal drag or a vertical page scroll.
struct SliderTouch {
    input: HtmlInputElement,
    start: (i32, i32),
    pending: Option<String>,
}

pub struct AppController {
    window: Window,
    document: Document,
    model: AppModel,
    canvas: HtmlCanvasElement,
    // The drawn frame and its undimmed colors.
    last_frame: Option<[[Rgbw; LED_COUNT]; 2]>,
    last_frame_ms: f64,
    last_sync_ms: f64,
    last_status: Option<(u8, bool, bool, u32, bool, bool)>,
    toast_until_ms: f64,
    last_device_list: String,
    paused_ble: BTreeMap<String, (String, Function)>,
    last_device: String,
    pending_wake_off: Option<(bool, u16)>,
    slider_touch: Option<SliderTouch>,
    // Preserve the knob positions through RGB quantization, even at zero value.
    hsv_edit: Option<(ColorTarget, Rgbw, Hsv)>,
    playhead: Option<usize>,
    copied_report: Option<(String, String)>,
    _closures: Vec<JsValue>,
}

impl AppController {
    pub fn mount(window: Window, document: Document) -> Result<Rc<RefCell<Self>>, JsValue> {
        let root = document.get_element_by_id("app").ok_or("missing #app")?;
        let mut model = AppModel::new(bridge::is_ble_supported());
        let (local_minute_of_day, unix_secs) = browser_clock();
        for dev in &mut model.devices {
            if let BulbBackend::LocalSim(ref mut sim) = dev.backend {
                sim.apply_command(Command::SyncClock {
                    local_minute_of_day,
                    unix_secs,
                });
            }
        }
        root.set_inner_html(&view::shell());
        let canvas = document
            .get_element_by_id("bulb-canvas")
            .ok_or("missing bulb preview")?
            .dyn_into()?;
        let app = Rc::new(RefCell::new(Self {
            window: window.clone(),
            document,
            model,
            canvas,
            last_frame: None,
            last_frame_ms: now_ms(&window),
            last_sync_ms: 0.0,
            last_status: None,
            toast_until_ms: 0.0,
            last_device_list: String::new(),
            paused_ble: BTreeMap::new(),
            last_device: String::new(),
            pending_wake_off: None,
            slider_touch: None,
            hsv_edit: None,
            playhead: None,
            copied_report: None,
            _closures: Vec::new(),
        }));
        wire_events(&app)?;
        register_bridge_callbacks(&app)?;
        register_global_text_cmd(&app)?;
        app.borrow_mut().sync_ui();
        start_raf_loop(&app)?;
        Ok(app)
    }

    fn el(&self, id: &str) -> HtmlElement {
        self.document
            .get_element_by_id(id)
            .unwrap_or_else(|| panic!("missing #{id}"))
            .unchecked_into()
    }

    fn input(&self, id: &str) -> HtmlInputElement {
        self.el(id).unchecked_into()
    }

    fn details(&self, id: &str) -> HtmlDetailsElement {
        self.el(id).unchecked_into()
    }

    fn text(&self, id: &str, value: &str) {
        let el = self.el(id);
        if el.text_content().as_deref() != Some(value) {
            el.set_text_content(Some(value));
        }
    }

    fn pressed(&self, id: &str, pressed: bool) {
        let _ = self
            .el(id)
            .set_attribute("aria-pressed", if pressed { "true" } else { "false" });
    }

    fn checked(&self, id: &str, checked: bool) {
        let _ = self
            .el(id)
            .set_attribute("aria-checked", if checked { "true" } else { "false" });
    }

    fn range(&self, id: &str, value: u16, label: &str) {
        let slider = self.input(&format!("sl-{id}"));
        let min = slider.min().parse::<f64>().unwrap_or_default();
        let max = slider.max().parse::<f64>().unwrap_or(255.0);
        if slider.value_as_number() != value as f64 {
            slider.set_value_as_number(value as f64);
        }
        let fill = (slider.value_as_number() - min) / (max - min) * 100.0;
        let _ = slider
            .style()
            .set_property("--fill", &format!("{fill:.1}%"));
        let _ = slider.set_attribute("aria-valuetext", label);
        self.text(&format!("val-{id}"), label);
    }

    fn percent(&self, id: &str, value: u8) {
        self.range(id, value.into(), &format!("{}%", pct_from_u8(value)));
    }

    fn dialog(&self) -> Option<HtmlDialogElement> {
        self.document
            .query_selector("dialog[open]")
            .ok()??
            .dyn_into()
            .ok()
    }

    fn open(&mut self, id: &str) {
        self.close();
        self.pending_wake_off = None;
        // A native dialog dismissal can leave the alert in the closed sheet.
        // Hide it before show_modal() chooses focus and announces the sheet.
        if id == "timer" {
            self.el("wake-confirm").set_hidden(true);
        }
        let dialog: HtmlDialogElement = self.el(id).unchecked_into();
        if id == "settings" {
            self.details("diag-report-details").set_open(false);
            self.copied_report = None;
            self.input("in-rename")
                .set_value(self.model.active_state().name.as_str());
        }
        if id == "devices" {
            self.input("hub-url").set_value(&self.model.ws_url);
        }
        if id == "presets" {
            self.model.preset_save_mode = false;
        }
        let _ = dialog.show_modal();
        self.sync_ui();
    }

    fn open_diagnostics(&mut self) {
        self.open("settings");
        if self
            .model
            .active_diagnostics()
            .and_then(|d| d.record.as_ref())
            .is_some()
        {
            self.details("diag-report-details").set_open(true);
            self.acknowledge_visible_report();
            self.sync_ui();
        }
    }

    fn acknowledge_visible_report(&mut self) {
        if let Some((remote_id, token)) = self.model.acknowledge_active_crash() {
            save_seen_crash(&self.window, &remote_id, &token);
        }
    }

    fn sync_diagnostics(&mut self, settings_open: bool) {
        let report_details = self.details("diag-report-details");
        let has_record = self
            .model
            .active_diagnostics()
            .and_then(|d| d.record.as_ref())
            .is_some();
        if settings_open && has_record && report_details.open() && self.model.has_new_crash() {
            self.acknowledge_visible_report();
        }

        let diag = self.model.active_diagnostics();
        let recovery = diag.is_some_and(|d| d.recovery);
        let record = diag.and_then(|d| d.record.as_deref());
        let token = diag.and_then(|d| d.token.as_deref());
        let new_crash = self.model.has_new_crash();

        let banner = self.el("diag-banner");
        banner.set_hidden(!(recovery || new_crash));
        let _ = banner
            .class_list()
            .toggle_with_force("has-recovery", recovery);
        self.el("diag-banner-recovery").set_hidden(!recovery);
        self.el("diag-banner-crash").set_hidden(!new_crash);

        let clean = diag.is_some() && !recovery && record.is_none();
        self.el("diag-section").set_hidden(diag.is_none());
        self.el("diag-clean").set_hidden(!clean);
        self.el("diag-recovery").set_hidden(!recovery);
        report_details.set_hidden(record.is_none());

        let Some(report) = record else {
            report_details.set_open(false);
            self.text("diag-report", "");
            return;
        };

        if settings_open {
            self.text("diag-report", report);
            self.el("diag-new-badge").set_hidden(!new_crash);
            let copied = token.is_some_and(|t| {
                self.copied_report.as_ref().is_some_and(|(dev, tok)| {
                    dev == &self.model.active_device().remote_id && tok == t
                })
            });
            self.text(
                "copy-report-label",
                if copied { "Copied" } else { "Copy report" },
            );
        }
    }

    fn close(&self) {
        if let Some(dialog) = self.dialog() {
            dialog.close();
        }
    }

    fn show_toast(&mut self, msg: &str) {
        self.toast_until_ms = now_ms(&self.window) + 2600.0;
        let el = self.el("toast");
        let host = self
            .dialog()
            .map(|d| d.unchecked_into())
            .unwrap_or_else(|| self.el("app"));
        let _ = host.append_child(&el);
        el.set_text_content(Some(msg));
        el.set_class_name("show");
    }

    fn sync_clock(&mut self) {
        let (local_minute_of_day, unix_secs) = browser_clock();
        self.send_command(Command::SyncClock {
            local_minute_of_day,
            unix_secs,
        });
    }

    fn send_command(&mut self, cmd: Command) {
        let now = now_ms(&self.window);
        match self.model.dispatch_command(cmd, now) {
            Ok((_, Some(action))) => execute_out_action(action),
            Ok((_, None)) => {}
            Err(err) => self.show_toast(&err),
        }
    }

    fn run_text_cmd(&mut self, line: &str) -> Result<bulb_core::text_cmd::TextResult, String> {
        let now = now_ms(&self.window);
        let result = self.model.execute_text_cmd(line, now);
        if let Err(err) = &result {
            self.model.push_console_log(line, &format!("Error: {err}"));
        }
        let result = result.map(|(res, out)| {
            if let Some(action) = out {
                execute_out_action(action);
            }
            res
        });
        self.sync_ui();
        result
    }

    fn status(&self) -> (u8, bool, bool, u32, bool, bool) {
        let t = self.model.active_telemetry();
        (
            t.battery_pct,
            t.charging,
            t.is_sleeping,
            t.sleep_remaining_secs,
            self.model.active_state().power,
            t.clock_synced,
        )
    }

    fn sync_ui(&mut self) {
        let state = self.model.active_state();
        let tel = self.model.active_telemetry();
        let kind = self.model.active_device().transport();
        // An open settings form or preset save belongs only to the bulb that opened it.
        if self.last_device != self.model.active_id {
            self.last_device.clone_from(&self.model.active_id);
            self.pending_wake_off = None;
            self.slider_touch = None;
            self.hsv_edit = None;
            self.copied_report = None;
            self.details("diag-report-details").set_open(false);
            self.text("diag-report", "");
            self.model.console_lines.clear();
            self.model.console_dirty = true;
            self.model.cmd_history.clear();
            self.model.history_cursor = None;
            self.model.last_gatt_hex.clear();
            self.input("console-input").set_value("");
            self.close();
        }
        self.text("active-dev-name", state.name.as_str());
        self.text("transport", kind.label());
        let previous = self.last_status.replace(self.status());
        if previous
            .is_none_or(|(pct, charging, ..)| pct != tel.battery_pct || charging != tel.charging)
        {
            self.el("battery").set_inner_html(&format!(
                "{}{}%",
                icons::battery_svg(tel.battery_pct, tel.charging),
                tel.battery_pct
            ));
        }
        let on = state.power && !tel.is_sleeping;
        self.pressed("btn-power", on);
        let action = if tel.is_sleeping {
            "Wake bulb"
        } else if on {
            "Turn off"
        } else {
            "Turn on"
        };
        let _ = self.el("btn-power").set_attribute("aria-label", action);
        self.el("btn-power").set_title(action);
        self.percent("bri", state.brightness);

        let label = if tel.is_sleeping {
            "Sleeping"
        } else if !state.power {
            "Off"
        } else {
            mode_label(state.mode)
        };
        self.text("mode-name", label);
        let view = if self.model.show_pcb_overlay {
            "Show bulb"
        } else {
            "Show 3 × 3 LEDs"
        };
        let preview = self.el("btn-pcb-toggle");
        let _ = preview.set_attribute("aria-label", &format!("{label}. {view}"));
        preview.set_title(view);
        self.pressed("btn-pcb-toggle", self.model.show_pcb_overlay);
        self.text(
            "timer-label",
            &if tel.sleep_remaining_secs > 0 {
                format_countdown(tel.sleep_remaining_secs)
            } else if tel.is_sleeping {
                "Sleeping".into()
            } else {
                "Timer".into()
            },
        );

        for (tab, id) in TABS {
            let selected = self.model.active_tab == tab;
            self.pressed(&format!("tab-{id}"), selected);
        }
        self.el("pane-patterns")
            .set_hidden(self.model.active_tab != ActiveTab::Patterns);
        self.el("pane-custom")
            .set_hidden(self.model.active_tab != ActiveTab::Custom);
        match self.model.active_tab {
            ActiveTab::White | ActiveTab::Color => {}
            ActiveTab::Patterns => {
                let current = match state.mode {
                    LightMode::Builtin { pattern, params } if pattern != BuiltinPattern::Solid => {
                        Some((pattern, params))
                    }
                    _ => None,
                };
                for pat in ANIMATED_PATTERNS {
                    self.pressed(
                        &format!("pat-{}", pat.slug()),
                        current.is_some_and(|(p, _)| p == pat),
                    );
                }
                self.el("pattern-options").set_hidden(current.is_none());
                if let Some((pat, params)) = current {
                    self.percent("pat-speed", params.speed);
                    let label = if pat == BuiltinPattern::Christmas {
                        "Fade sharpness"
                    } else {
                        "Intensity"
                    };
                    self.text("label-pat-intensity", label);
                    self.percent("pat-intensity", params.intensity);
                    self.el("pattern-colors")
                        .set_hidden(pat == BuiltinPattern::Rainbow);
                    for (id, target, color) in [
                        ("primary", ColorTarget::Primary, params.primary),
                        ("accent", ColorTarget::Accent, params.secondary),
                    ] {
                        self.pressed(id, self.model.pattern_target == Some(target));
                        let _ = self
                            .el(id)
                            .style()
                            .set_property("--color", &rgbw_to_css(color));
                    }
                }
            }
            ActiveTab::Custom => self.sync_custom(),
        }
        self.el("playback")
            .set_hidden(self.model.active_tab != ActiveTab::Custom);
        self.sync_picker();
        let open_dialog = self.dialog();
        self.sync_diagnostics(open_dialog.as_ref().is_some_and(|d| d.id() == "settings"));
        if let Some(dialog) = open_dialog {
            match dialog.id().as_str() {
                "devices" => self.sync_devices(),
                "settings" => {
                    self.text(
                        "battery-info",
                        &format!(
                            "{}% · {:.2} V",
                            tel.battery_pct,
                            tel.battery_mv as f64 / 1000.0
                        ),
                    );
                    self.text("draw", &format!("{} mA", tel.estimated_ma));
                    let (label, time) = battery_time(&tel);
                    self.text("battery-time-label", label);
                    self.text("battery-time", &time);
                    self.range(
                        "power-cap",
                        state.power_limit_ma,
                        &format!("{} mA", state.power_limit_ma),
                    );
                    self.el("sim-charge").set_hidden(kind != TransportKind::Sim);
                    self.checked("sim-charge", tel.charging);
                }
                "console" => {
                    let sleep = state.sleep;
                    let interval = match sleep.ble_wake_interval_secs {
                        0 => "off".to_string(),
                        secs => format!("{secs}s"),
                    };
                    self.text(
                        "console-bulb",
                        &format!(
                            "{} · Fade {}s · Button wake {} · BLE wake {interval}",
                            state.name,
                            sleep.fade_out_secs,
                            if sleep.wake_on_button { "on" } else { "off" },
                        ),
                    );
                    if self.model.console_dirty {
                        let log = self.el("console-log");
                        log.set_text_content(Some(&self.model.console_lines.join("\n")));
                        log.set_scroll_top(log.scroll_height());
                        self.model.console_dirty = false;
                    }
                    self.text("console-hex", &self.model.last_gatt_hex);
                }
                "presets" => self.sync_presets(),
                "timer" => {
                    self.text(
                        "countdown",
                        &if tel.sleep_remaining_secs > 0 {
                            format_countdown(tel.sleep_remaining_secs)
                        } else {
                            String::new()
                        },
                    );
                    for (mins, _) in TIMERS {
                        self.pressed(&format!("timer-{mins}"), state.sleep.timer_mins == mins);
                    }
                    let fade = state.sleep.fade_out_secs;
                    self.range("fade", fade, &format!("{fade} s"));
                    self.text(
                        "sleep-now",
                        if tel.is_sleeping {
                            "Wake up"
                        } else {
                            "Sleep now"
                        },
                    );
                    self.sync_wake_options(state.sleep);
                    let schedule = state.sleep.schedule;
                    self.checked("schedule", schedule.enabled);
                    self.el("schedule-paused")
                        .set_hidden(!schedule.enabled || tel.clock_synced);
                    self.el("times").set_hidden(!schedule.enabled);
                    for (id, time) in [
                        ("in-sched-on", schedule.on_minute),
                        ("in-sched-off", schedule.off_minute),
                    ] {
                        if self
                            .document
                            .active_element()
                            .is_none_or(|el| el.id() != id)
                        {
                            self.input(id).set_value(&format_hhmm(time));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn sync_wake_options(&mut self, sleep: SleepConfig) {
        // A different client may have changed one of the wake methods while the
        // question was open. Never confirm a change against an obsolete setting.
        if let Some(original) = self.pending_wake_off {
            if original != (sleep.wake_on_button, sleep.ble_wake_interval_secs) {
                self.pending_wake_off = None;
                if self.document.active_element().is_some_and(|el| {
                    matches!(el.id().as_str(), "cancel-wake-off" | "confirm-wake-off")
                }) {
                    self.focus_wake_control(original.0);
                }
            }
        }
        self.el("wake-confirm")
            .set_hidden(self.pending_wake_off.is_none());
        self.checked("button-wake", sleep.wake_on_button);
        let seconds = sleep.ble_wake_interval_secs;
        let select: HtmlSelectElement = self.el("bluetooth-wake").unchecked_into();
        // Preserve an interval set by another client. Opening the sheet should never
        // round it to one of the suggested values or restart a running timer.
        let custom = !view::WAKE_INTERVALS.iter().any(|&(s, _)| s == seconds);
        self.el("custom-wake").set_hidden(!custom);
        if custom {
            self.text("custom-wake", &format!("{seconds} seconds"));
            select.set_value("custom");
        } else {
            select.set_value(&seconds.to_string());
        }
        self.text("wake-hint", match seconds {
            0 if sleep.wake_on_button => "A sleeping bulb is hidden from apps. Press its button to wake it.",
            0 => "Both wake options are off. A sleeping bulb needs a schedule or USB to wake.",
            601.. => "The bulb limits the wait between Bluetooth windows to 10 minutes.",
            _ => "During sleep, the bulb is visible for 5 seconds at a time. Longer waits save battery.",
        });
        self.el("timer-restart").set_hidden(sleep.timer_mins == 0);
    }

    fn set_wake_options(&mut self, sleep: SleepConfig) {
        let current = self.model.active_state().sleep;
        self.pending_wake_off = None;
        if sleep == current {
            return;
        }
        if !sleep.wake_on_button && sleep.ble_wake_interval_secs == 0 {
            self.pending_wake_off = Some((current.wake_on_button, current.ble_wake_interval_secs));
            self.sync_wake_options(current);
            let _ = self.el("cancel-wake-off").focus();
            return;
        }
        self.send_command(Command::SetSleepConfig { sleep });
    }

    fn focus_wake_control(&self, button: bool) {
        let _ = self
            .el(if button {
                "button-wake"
            } else {
                "bluetooth-wake"
            })
            .focus();
    }

    fn finish_wake_change(&mut self, approve: bool) {
        let Some(original) = self.pending_wake_off.take() else {
            return;
        };
        let mut sleep = self.model.active_state().sleep;
        if !self.dialog().is_some_and(|d| d.id() == "timer")
            || original != (sleep.wake_on_button, sleep.ble_wake_interval_secs)
        {
            return;
        }
        self.focus_wake_control(sleep.wake_on_button);
        if approve {
            // Keep concurrent edits to the timer, schedule, fade and battery settings.
            sleep.wake_on_button = false;
            sleep.ble_wake_interval_secs = 0;
            self.send_command(Command::SetSleepConfig { sleep });
        }
    }

    fn sync_picker(&mut self) {
        let selection = self.model.picker_target();
        self.el("picker").set_hidden(selection.is_none());
        let Some((target, color)) = selection else {
            return;
        };
        let mode = match target {
            ColorTarget::White => PickerMode::White,
            ColorTarget::Solid if self.model.picker == PickerMode::White => PickerMode::Palette,
            _ => self.model.picker,
        };
        let standalone_white = target == ColorTarget::White;
        self.el("target-row").set_hidden(standalone_white);
        self.el("picker-modes").set_hidden(standalone_white);
        self.el("picker-white")
            .set_hidden(target == ColorTarget::Solid);
        let title = match target {
            ColorTarget::Solid | ColorTarget::White => color_name(color).into(),
            ColorTarget::Step(i) => format!("Step {} color", i + 1),
            ColorTarget::Brush => "Brush".into(),
            ColorTarget::Primary => "Primary".into(),
            ColorTarget::Accent => "Accent".into(),
        };
        self.text("target-name", &title);
        self.text("target-hex", &rgbw_hex(color));
        let _ = self
            .el("target-color")
            .style()
            .set_property("--color", &rgbw_to_css(color));
        for (m, id, _) in PICKERS {
            self.pressed(&format!("picker-{id}"), m == mode);
            self.el(&format!("input-{id}")).set_hidden(m != mode);
        }
        // A half-typed hex value belongs to the bulb and color it was typed for.
        let typing_hex = self.hsv_edit.is_some_and(|(t, ..)| t == target)
            && self
                .document
                .query_selector("#hex-form:focus-within")
                .is_ok_and(|form| form.is_some());
        if !self
            .hsv_edit
            .is_some_and(|(t, c, _)| (t, c) == (target, color))
        {
            self.hsv_edit = Some((target, color, color.bulb_hsv()));
        }
        match mode {
            PickerMode::Palette => {
                for (i, &swatch) in PALETTE_SWATCHES.iter().enumerate() {
                    self.pressed(&format!("swatch-{i}"), color == swatch);
                }
            }
            PickerMode::White => {
                let active = white_temperature(color);
                for (k, _, _) in WHITES {
                    self.pressed(&format!("kelvin-{k}"), active == Some(k));
                }
                self.range(
                    "kelvin",
                    active.unwrap_or(3000),
                    &active.map_or("Choose".into(), |k| format!("{k} K")),
                );
            }
            PickerMode::Rgbw => {
                if !typing_hex {
                    self.input("hex-color").set_value(&rgbw_hex(color));
                }
                for (id, value) in [("red", color.r), ("green", color.g), ("blue", color.b)] {
                    self.range(id, value.into(), &value.to_string());
                }
            }
            PickerMode::Hsv => {
                let (_, _, hsv) = self.hsv_edit.unwrap();
                self.range("hue", hsv.h, &format!("{}°", hsv.h));
                let c = rgbw_to_css(Rgbw::from_bulb_hsv(hsv.h, 255, 255));
                let _ = self
                    .el("sl-sat")
                    .style()
                    .set_property("--track", &format!("linear-gradient(90deg,#fff,{c})"));
                self.percent("sat", hsv.s);
                self.percent("value", hsv.v);
            }
        }
        if mode == PickerMode::Rgbw {
            self.range("white", color.w.into(), &color.w.to_string());
        } else {
            self.percent("white", color.w);
        }
    }

    fn set_color(&mut self, color: Rgbw) {
        if let Some(cmd) = self.model.edit_color(color) {
            self.send_command(cmd);
        }
    }

    fn disable(&self, id: &str, disable: bool) {
        let _ = self.el(id).toggle_attribute_with_force("disabled", disable);
    }

    fn sync_custom(&self) {
        let model = &self.model;
        let seq = model.build_sub_mode == BuildSubMode::Sequence;
        self.pressed("edit-sequence", seq);
        self.pressed("edit-paint", !seq);
        self.el("sequence").set_hidden(!seq);
        self.el("paint").set_hidden(seq);
        self.el("sequence-playback").set_hidden(!seq);
        self.el("paint-playback").set_hidden(seq);
        let playing = model.playing_custom();
        self.text("apply-custom", if playing { "Stop" } else { "Play" });
        let _ = self
            .el("apply-custom")
            .class_list()
            .toggle_with_force("playing", playing);
        if seq {
            let len = model.seq_len as usize;
            let mut total = 0u32;
            for (idx, stop) in model.seq_stops.iter().enumerate() {
                let id = format!("step-{idx}");
                let btn = self.el(&id);
                btn.set_hidden(idx >= len);
                if idx >= len {
                    continue;
                }
                total += u32::from(stop.duration_ds);
                let duration = f32::from(stop.duration_ds) / 10.0;
                self.text(&format!("length-{idx}"), &format!("{duration:.1}s"));
                let _ = btn.set_attribute(
                    "aria-label",
                    &format!(
                        "Step {}, {}, {duration:.1} seconds",
                        idx + 1,
                        color_name(stop.color)
                    ),
                );
                let _ = btn
                    .style()
                    .set_property("--color", &rgbw_to_css(stop.color));
                self.pressed(&id, idx == model.seq_selected);
            }
            let speed = (24.0 + 2.0 * f64::from(model.seq_speed)) / 256.0;
            self.text(
                "loop-time",
                &format!(
                    "{len} {} · {:.1} s loop",
                    if len == 1 { "step" } else { "steps" },
                    f64::from(total) / 10.0 / speed
                ),
            );
            self.disable("add-stop", len >= MAX_CUSTOM_STOPS);
            self.disable("duplicate-stop", len >= MAX_CUSTOM_STOPS);
            self.disable("remove-stop", len <= 1);
            self.disable("match-duration", len <= 1);
            self.pressed(
                "rest-step",
                model.seq_stops[model.seq_selected].color == Rgbw::BLACK,
            );
            self.disable("step-left", model.seq_selected == 0);
            self.disable("step-right", model.seq_selected + 1 == len);
            let stop = model.seq_stops[model.seq_selected];
            // Shrinking the range under the pointer would run away with a long step.
            let slider = self.input("sl-seq-dur");
            let step = model.seq_selected.to_string();
            let mut max = stop.duration_ds.max(100);
            if slider.get_attribute("data-step").as_ref() == Some(&step) {
                max = max.max(slider.max().parse().unwrap_or(max));
            }
            let _ = slider.set_attribute("data-step", &step);
            slider.set_max(&max.to_string());
            self.range(
                "seq-dur",
                stop.duration_ds,
                &format!("{:.1} s", stop.duration_ds as f32 / 10.0),
            );
            for (tr, _) in TRANSITIONS {
                self.pressed(&format!("tr-{}", tr.slug()), tr == model.seq_transition);
            }
            self.range("seq-speed", model.seq_speed.into(), &format!("{speed:.2}×"));
        } else {
            for (i, &color) in model.paint_leds.iter().enumerate() {
                let button = self.el(&format!("led-{i}"));
                let (r, g, b) = color.picker_preview();
                let dark = (r as u16 * 3 + g as u16 * 6 + b as u16) > 1350;
                let _ = button.style().set_property("--color", &rgbw_to_css(color));
                let _ = button
                    .style()
                    .set_property("--ink", if dark { "black" } else { "white" });
                let _ = button.set_attribute(
                    "aria-label",
                    &format!("{}, {}", index_to_designator(i).unwrap(), color_name(color)),
                );
            }
            self.pressed("eraser", model.paint_brush == Rgbw::BLACK);
            for (motion, _) in MOTIONS {
                self.pressed(
                    &format!("motion-{}", motion.slug()),
                    model.paint_motion == motion,
                );
            }
            self.el("row-paint-speed")
                .set_hidden(model.paint_motion == PaintMotion::Static);
            self.percent("paint-speed", model.paint_speed);
        }
    }

    fn sync_presets(&self) {
        let saving = self.model.preset_save_mode;
        self.text("save-mode", if saving { "Cancel" } else { "Save current" });
        self.text(
            "save-prompt",
            if saving {
                "Save to slot"
            } else {
                "Choose a preset"
            },
        );
        let device = self.model.active_device();
        let state = device.state();
        for (i, slot) in device.presets().iter().enumerate() {
            let id = format!("slot-{i}");
            let dot = self.el(&format!("slot-dot-{i}"));
            let unknown = !slot.occupied && device.transport() != TransportKind::Sim;
            let empty = !slot.occupied && !unknown && !saving;
            let _ = dot.class_list().toggle_with_force("empty", empty);
            dot.set_inner_html(if saving && !slot.occupied {
                icons::PLUS
            } else if unknown {
                icons::STAR
            } else {
                ""
            });
            let _ = dot
                .style()
                .set_property("--color", &preset_preview_css(slot));
            self.pressed(&id, !saving && state.active_preset == Some(i as u8));
            let slot_name = if slot.occupied {
                mode_label(slot.mode)
            } else if unknown {
                "On bulb"
            } else {
                "Empty"
            };
            let action = if saving { "Save to preset" } else { "Preset" };
            let title = format!("{action} {}, {slot_name}", i + 1);
            self.el(&id).set_title(&title);
            let _ = self.el(&id).set_attribute("aria-label", &title);
            let _ = self.el(&id).toggle_attribute_with_force("disabled", empty);
        }
    }

    fn sync_devices(&mut self) {
        let mut html = String::new();
        for dev in &self.model.devices {
            let name = escape_html(dev.state().name.as_str());
            let transport = dev.transport();
            let selected = if dev.id == self.model.active_id {
                icons::CHECK
            } else {
                ""
            };
            let id = escape_attr(&dev.id);
            let pct = dev.telemetry().battery_pct;
            let label = transport.label();
            html.push_str(&format!(r#"<div class="device-row"><button data-device="{id}"><span>{name}<small>{label} · {pct}%</small></span>{selected}</button>"#));
            if transport == TransportKind::Ble {
                html.push_str(&format!(
                    r#"<button class="text-button" data-disconnect="{}">Disconnect</button>"#,
                    escape_attr(&dev.remote_id)
                ));
            }
            html.push_str("</div>");
        }
        let connecting: BTreeMap<String, String> = bridge::connecting_ble()
            .iter()
            .filter_map(|pair| {
                let pair = Array::from(&pair);
                Some((pair.get(0).as_string()?, pair.get(1).as_string()?))
            })
            .collect();
        for (id, name) in &connecting {
            // The advertised name can be from before a rename.
            let name = self.paused_ble.get(id).map_or(name, |(name, _)| name);
            let name = escape_html(name);
            let id = escape_attr(id);
            html.push_str(&format!(r#"<div class="device-row"><button disabled><span>{name}<small>Connecting…</small></span></button><button class="text-button" data-disconnect="{id}">Cancel</button></div>"#));
        }
        for (id, (name, _)) in &self.paused_ble {
            if connecting.contains_key(id) {
                continue;
            }
            let id = escape_attr(id);
            let name = escape_html(name);
            html.push_str(&format!(r#"<div class="device-row"><button data-reconnect="{id}"><span>{name}<small>Reconnect Bluetooth</small></span></button></div>"#));
        }
        if html != self.last_device_list {
            self.el("device-list").set_inner_html(&html);
            self.last_device_list = html;
        }
        self.el("btn-ble").set_hidden(!self.model.ble_supported);
        self.el("ble-hint").set_hidden(!self.model.ble_supported);
        self.el("no-ble").set_hidden(self.model.ble_supported);
        self.text(
            "btn-ws",
            match self.model.ws_status {
                WsStatus::Connecting => "Cancel connection",
                WsStatus::Connected => "Disconnect hub",
                WsStatus::Disconnected | WsStatus::Error => "Connect",
            },
        );
        self.input("hub-url").set_disabled(matches!(
            self.model.ws_status,
            WsStatus::Connected | WsStatus::Connecting
        ));
    }

    fn play_custom(&mut self) {
        let custom = match self.model.build_sub_mode {
            BuildSubMode::Sequence => self.model.current_sequence_pattern(),
            BuildSubMode::Paint3x3 => self.model.current_paint_pattern(),
        };
        self.send_command(Command::SetCustomPattern { custom });
    }

    fn paint(&mut self, index: usize) {
        if index >= LED_COUNT {
            return;
        }
        let state = self.model.active_state();
        if state.power
            && self.model.paint_leds[index] == self.model.paint_brush
            && matches!(
                state.mode,
                LightMode::Custom {
                    custom: CustomPattern::Paint3x3 { .. }
                }
            )
        {
            return;
        }
        self.model.paint_leds[index] = self.model.paint_brush;
        self.play_custom();
    }

    fn click(&mut self, button: Element) {
        let state = self.model.active_state();
        let sleeping = self.model.active_telemetry().is_sleeping;
        let id = button.id();
        if button.has_attribute("data-close") {
            self.close();
            return;
        }
        if let Some(id) = button.get_attribute("data-device") {
            self.model.select_device(&id);
            self.close();
        } else if let Some(id) = button.get_attribute("data-disconnect") {
            bridge::disconnect_ble(&id);
        } else if let Some(id) = button.get_attribute("data-reconnect") {
            if let Some((_, reconnect)) = self.paused_ble.get(&id) {
                let _ = reconnect.call0(&JsValue::NULL);
            }
        }
        match id.as_str() {
            "btn-device" => self.open("devices"),
            "btn-settings" => self.open("settings"),
            "diag-banner" => self.open_diagnostics(),
            "btn-presets" => self.open("presets"),
            "btn-timer" => self.open("timer"),
            "btn-console" => self.open("console"),
            "btn-copy-report" => {
                let dev = self.model.active_device();
                if dev.transport() == TransportKind::Ble {
                    if let Some(diag) = dev.diagnostics() {
                        if let (Some(report), Some(token)) =
                            (diag.record.as_deref(), diag.token.as_deref())
                        {
                            bridge::copy_text(report, &dev.remote_id, token);
                        }
                    }
                }
            }
            "btn-ble" => bridge::connect_ble(
                SERVICE_UUID,
                CHAR_COMMAND_UUID,
                CHAR_STATE_UUID,
                CHAR_TELEMETRY_UUID,
                CHAR_FRAME_UUID,
                CHAR_DIAGNOSTICS_UUID,
            ),
            "btn-ws" => {
                if matches!(
                    self.model.ws_status,
                    WsStatus::Connected | WsStatus::Connecting
                ) {
                    bridge::disconnect_ws();
                } else {
                    let url = self.input("hub-url").value().trim().to_owned();
                    if !url.starts_with("ws://") && !url.starts_with("wss://") {
                        self.show_toast("Enter a ws:// or wss:// address");
                        return;
                    }
                    self.model.ws_url = url;
                    bridge::connect_ws(&self.model.ws_url);
                }
            }
            "btn-power" => self.send_command(if sleeping {
                Command::Wake
            } else {
                Command::SetPower { on: !state.power }
            }),
            "btn-pcb-toggle" => {
                self.model.show_pcb_overlay = !self.model.show_pcb_overlay;
                self.last_frame = None;
            }
            "edit-sequence" => self.model.build_sub_mode = BuildSubMode::Sequence,
            "edit-paint" => self.model.build_sub_mode = BuildSubMode::Paint3x3,
            "apply-custom" => {
                if self.model.playing_custom() {
                    self.send_command(Command::SetPower { on: false });
                } else {
                    self.play_custom();
                }
            }
            "rest-step" => self.set_color(Rgbw::BLACK),
            "match-duration" => {
                let duration = self.model.seq_stops[self.model.seq_selected].duration_ds;
                for stop in &mut self.model.seq_stops[..usize::from(self.model.seq_len)] {
                    stop.duration_ds = duration;
                }
                self.play_custom();
            }
            "reset-pattern" => {
                if let LightMode::Builtin { pattern, .. } = state.mode {
                    self.send_command(Command::SetBuiltinPattern {
                        pattern,
                        params: pattern.default_params(),
                    });
                }
            }
            "primary" | "accent" => {
                let target = if id == "primary" {
                    ColorTarget::Primary
                } else {
                    ColorTarget::Accent
                };
                self.model.pattern_target =
                    (self.model.pattern_target != Some(target)).then_some(target);
            }
            "add-stop" | "duplicate-stop" | "step-left" | "step-right" | "remove-stop" => {
                match id.as_str() {
                    "step-left" => self.model.move_step(-1),
                    "step-right" => self.model.move_step(1),
                    "remove-stop" => self.model.remove_step(),
                    _ => self.model.insert_step(id == "duplicate-stop"),
                }
                self.play_custom();
            }
            "fill" | "clear" => {
                self.model.paint_leds.fill(if id == "clear" {
                    Rgbw::BLACK
                } else {
                    self.model.paint_brush
                });
                self.play_custom();
            }
            "eraser" => self.model.paint_brush = Rgbw::BLACK,
            "save-mode" => self.model.preset_save_mode = !self.model.preset_save_mode,
            "sleep-now" => {
                self.send_command(if sleeping {
                    Command::Wake
                } else {
                    Command::SleepNow {
                        fade_out_secs: state.sleep.fade_out_secs,
                    }
                });
                self.close();
            }
            "cancel-wake-off" => self.finish_wake_change(false),
            "confirm-wake-off" => self.finish_wake_change(true),
            "button-wake" => self.set_wake_options(SleepConfig {
                wake_on_button: !state.sleep.wake_on_button,
                ..state.sleep
            }),
            "sync-clock" => self.sync_clock(),
            "schedule" => {
                let mut sleep = state.sleep;
                sleep.schedule.enabled = !sleep.schedule.enabled;
                if sleep.schedule.enabled {
                    self.sync_clock();
                }
                self.send_command(Command::SetSleepConfig { sleep });
            }
            "identify" => {
                self.send_command(Command::Identify);
                self.close();
                self.show_toast("Identifying bulb");
            }
            "sim-charge" => {
                if let BulbBackend::LocalSim(sim) = &mut self.model.active_device_mut().backend {
                    sim.set_charging(!sim.charging);
                }
            }
            _ => self.choose(&id),
        }
        self.sync_ui();
    }

    /// All repeating controls use group-value IDs generated once in view.rs.
    fn choose(&mut self, id: &str) {
        let Some((group, value)) = id.rsplit_once('-') else {
            return;
        };
        let index = value.parse::<usize>().unwrap_or(usize::MAX);
        match group {
            "tab" => {
                if let Some((tab, _)) = TABS.iter().find(|(_, name)| *name == value) {
                    self.model.active_tab = *tab;
                }
            }
            "kelvin" => {
                if let Ok(k) = value.parse() {
                    self.set_color(Rgbw::from_kelvin(k));
                }
            }
            "picker" => {
                if let Some((mode, _, _)) = PICKERS.iter().find(|(_, name, _)| *name == value) {
                    self.model.picker = *mode;
                }
            }
            "swatch" => {
                if let Some(&color) = PALETTE_SWATCHES.get(index) {
                    self.set_color(color);
                }
            }
            "pat" => {
                if let Some(pattern) = BuiltinPattern::from_slug(value) {
                    self.model.pattern_target = None;
                    let params = self.model.active_pattern_params(pattern);
                    self.send_command(Command::SetBuiltinPattern { pattern, params });
                }
            }
            "step" if index < self.model.seq_len as usize => self.model.seq_selected = index,
            "led" => self.paint(index),
            "tr" => {
                if let Some(tr) = TransitionMode::from_slug(value) {
                    self.model.seq_transition = tr;
                    self.play_custom();
                }
            }
            "motion" => {
                if let Some(motion) = PaintMotion::from_slug(value) {
                    self.model.paint_motion = motion;
                    self.play_custom();
                }
            }
            "timer" => {
                if let Ok(mins) = value.parse() {
                    let mut sleep = self.model.active_state().sleep;
                    sleep.timer_mins = mins;
                    self.send_command(Command::SetSleepConfig { sleep });
                }
            }
            "slot" if index < PRESET_COUNT => {
                let slot = index as u8;
                let save = self.model.preset_save_mode;
                self.model.preset_save_mode = false;
                self.send_command(if save {
                    Command::SavePreset { slot }
                } else {
                    Command::RecallPreset { slot }
                });
                self.close();
                if save {
                    self.show_toast(&format!("Saved preset {}", index + 1));
                }
            }
            _ => {}
        }
    }

    fn slider_pointer(&mut self, event: PointerEvent) {
        if !event.is_primary() || event.pointer_type() != "touch" {
            return;
        }
        let kind = event.type_();
        if kind == "pointerdown" {
            self.slider_touch = event
                .target()
                .and_then(|t| t.dyn_into::<HtmlInputElement>().ok())
                .filter(|input| input.type_() == "range")
                .map(|input| SliderTouch {
                    input,
                    start: (event.client_x(), event.client_y()),
                    pending: None,
                });
            return;
        }
        let Some(touch) = self.slider_touch.take() else {
            return;
        };
        let dx = (event.client_x() - touch.start.0).abs();
        let dy = (event.client_y() - touch.start.1).abs();
        if kind == "pointermove" && (dx < 12 || dx <= dy) {
            self.slider_touch = Some(touch);
            return;
        }
        // At a scroll boundary a vertical swipe can end with pointerup.
        if kind == "pointercancel" || (dy >= 12 && dy >= dx) {
            self.sync_ui();
        } else if let Some(value) = touch.pending {
            touch.input.set_value(&value);
            self.adjust(touch.input);
        }
    }

    fn adjust(&mut self, input: HtmlInputElement) {
        if let Some(touch) = &mut self.slider_touch {
            if touch.input == input {
                touch.pending = Some(input.value());
                return;
            }
        }
        let id = input.id();
        let value = input.value();
        let number = value.parse::<u16>().unwrap_or_default();
        let byte = number.min(255) as u8;
        let state = self.model.active_state();
        match id.as_str() {
            "sl-bri" => self.send_command(Command::SetBrightness { brightness: byte }),
            "sl-kelvin" => self.set_color(Rgbw::from_kelvin(number)),
            "sl-white" | "sl-red" | "sl-green" | "sl-blue" | "sl-hue" | "sl-sat" | "sl-value" => {
                let Some((target, mut color)) = self.model.picker_target() else {
                    return;
                };
                match id.as_str() {
                    "sl-white" => {
                        color.w = byte;
                        if let Some((_, c, _)) = &mut self.hsv_edit {
                            c.w = byte;
                        }
                    }
                    "sl-red" => color.r = byte,
                    "sl-green" => color.g = byte,
                    "sl-blue" => color.b = byte,
                    _ => {
                        let Some((_, _, mut hsv)) = self.hsv_edit else {
                            return;
                        };
                        match id.as_str() {
                            "sl-hue" => hsv.h = number,
                            "sl-sat" => hsv.s = byte,
                            _ => hsv.v = byte,
                        }
                        color = Rgbw {
                            w: color.w,
                            ..Rgbw::from_bulb_hsv(hsv.h, hsv.s, hsv.v)
                        };
                        self.hsv_edit = Some((target, color, hsv));
                    }
                }
                self.set_color(color);
            }
            "sl-pat-speed" | "sl-pat-intensity" => {
                let LightMode::Builtin {
                    pattern,
                    mut params,
                } = state.mode
                else {
                    return;
                };
                if id == "sl-pat-speed" {
                    params.speed = byte;
                } else {
                    params.intensity = byte;
                }
                self.send_command(Command::SetBuiltinPattern { pattern, params });
            }
            "sl-seq-dur" | "sl-seq-speed" | "sl-paint-speed" => {
                match id.as_str() {
                    "sl-seq-dur" => {
                        self.model.seq_stops[self.model.seq_selected].duration_ds = number
                    }
                    "sl-seq-speed" => self.model.seq_speed = byte,
                    _ => self.model.paint_speed = byte,
                }
                self.play_custom();
            }
            "sl-fade" | "in-sched-on" | "in-sched-off" => {
                let mut sleep = state.sleep;
                if id == "sl-fade" {
                    sleep.fade_out_secs = number;
                } else if let Some(t) = parse_hhmm(&value) {
                    if id == "in-sched-on" {
                        sleep.schedule.on_minute = t;
                    } else {
                        sleep.schedule.off_minute = t;
                    }
                } else {
                    return;
                }
                self.send_command(Command::SetSleepConfig { sleep });
            }
            "sl-power-cap" => self.send_command(Command::SetPowerLimit { limit_ma: number }),
            _ => return,
        }
        self.sync_ui();
    }

    fn submit(&mut self, id: &str) {
        match id {
            "hex-form" => {
                let input = self.input("hex-color");
                if let Some(color) = Rgbw::from_hex(&input.value()) {
                    self.set_color(color);
                    input.set_value(&rgbw_hex(color));
                    self.sync_ui();
                }
            }
            "console-form" => {
                let input = self.input("console-input");
                let line = input.value();
                if !line.trim().is_empty() {
                    let _ = self.run_text_cmd(&line);
                    input.set_value("");
                }
                let _ = input.focus();
            }
            "rename" => {
                let value = self.input("in-rename").value();
                let Some(name) =
                    BulbName::from_utf8_bytes(value.trim().as_bytes()).filter(|s| !s.is_empty())
                else {
                    self.show_toast("Enter a name up to 24 bytes");
                    return;
                };
                self.send_command(Command::SetName { name });
                self.close();
                self.sync_ui();
            }
            _ => {}
        }
    }

    fn on_animation_frame(&mut self, ts: f64) {
        if ts - self.last_frame_ms < 30.0 && self.last_frame.is_some() {
            return;
        }
        self.model.tick((ts - self.last_frame_ms).max(0.0));
        self.last_frame_ms = ts.max(self.last_frame_ms);
        let next = self.model.preview_step(ts);
        if next != self.playhead {
            if let Some(i) = self.playhead {
                let _ = self
                    .el(&format!("step-{i}"))
                    .remove_attribute("aria-current");
            }
            if let Some(i) = next {
                let _ = self
                    .el(&format!("step-{i}"))
                    .set_attribute("aria-current", "step");
            }
            self.playhead = next;
        }
        let device = self.model.active_device();
        let frame = if next.is_some() {
            device.render_preview(ts)
        } else {
            device.render_frame(ts)
        };
        let undimmed = device.undimmed(&frame, ts);
        if self.last_frame != Some([frame, undimmed]) {
            canvas::render_bulb_canvas(
                &self.canvas,
                &frame,
                &undimmed,
                self.model.show_pcb_overlay,
                self.window.device_pixel_ratio().clamp(1.0, 3.0),
            );
            self.last_frame = Some([frame, undimmed]);
        }
        if ts - self.last_sync_ms >= 500.0 {
            self.last_sync_ms = ts;
            if let Some(action) = self.model.request_overdue_state(ts) {
                execute_out_action(action);
            }
            if self.last_status != Some(self.status())
                || self
                    .dialog()
                    .is_some_and(|dialog| matches!(dialog.id().as_str(), "settings" | "devices"))
            {
                self.sync_ui();
            }
        }
        if self.toast_until_ms > 0.0 && ts >= self.toast_until_ms {
            self.toast_until_ms = 0.0;
            self.el("toast").set_class_name("");
        }
    }
}

fn color_name(color: Rgbw) -> &'static str {
    if color == Rgbw::BLACK {
        return "Off";
    }
    PALETTE_SWATCHES
        .iter()
        .position(|c| *c == color)
        .map(|i| COLORS[i])
        .unwrap_or("Custom color")
}

pub fn mode_label(mode: LightMode) -> &'static str {
    match mode {
        LightMode::Solid { color } => match white_temperature(color) {
            Some(k) if k <= 2400 => "Amber white",
            Some(k) if k < 3100 => "Warm white",
            Some(k) if k < 4000 => "Soft white",
            Some(k) if k < 5500 => "Natural white",
            Some(_) => "Cool white",
            None => color_name(color),
        },
        LightMode::Builtin { pattern, .. } => pattern_label(pattern),
        LightMode::Custom {
            custom: CustomPattern::Sequence { .. },
        } => "Sequence",
        LightMode::Custom {
            custom: CustomPattern::Paint3x3 { .. },
        } => "Painted LEDs",
        LightMode::Unknown => "Newer pattern",
    }
}

fn wire_events(app: &Rc<RefCell<AppController>>) -> Result<(), JsValue> {
    let doc = app.borrow().document.clone();
    on_event(app, &doc, "app", "click", |ctrl, event| {
        let Some(target) = event.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
            return;
        };
        if let Ok(Some(button)) = target.closest("button") {
            // A submit button transfers focus before click. Re-rendering here
            // would overwrite the text field before the form reads it.
            if button.closest("form").ok().flatten().is_none() {
                ctrl.click(button);
            }
        }
    })?;
    on_event(app, &doc, "app", "submit", |ctrl, event| {
        event.prevent_default();
        if let Some(form) = event.target().and_then(|t| t.dyn_into::<Element>().ok()) {
            ctrl.submit(&form.id());
        }
    })?;
    for kind in ["pointerdown", "pointermove", "pointerup", "pointercancel"] {
        on_event(app, &doc, "app", kind, move |ctrl, event| {
            if kind == "pointerdown" || ctrl.slider_touch.is_some() {
                if let Ok(pointer) = event.dyn_into::<PointerEvent>() {
                    ctrl.slider_pointer(pointer);
                }
            }
        })?;
    }
    on_event(app, &doc, "bluetooth-wake", "change", |ctrl, event| {
        if let Some(select) = event
            .target()
            .and_then(|t| t.dyn_into::<HtmlSelectElement>().ok())
        {
            if let Ok(seconds) = select.value().parse::<u16>() {
                ctrl.set_wake_options(SleepConfig {
                    ble_wake_interval_secs: seconds,
                    ..ctrl.model.active_state().sleep
                });
            }
            // Cancelled confirmation must also put the selector back.
            ctrl.sync_ui();
        }
    })?;
    for kind in ["input", "change"] {
        on_event(app, &doc, "app", kind, |ctrl, event| {
            if let Some(input) = event
                .target()
                .and_then(|t| t.dyn_into::<HtmlInputElement>().ok())
            {
                if (input.type_() == "time") == (event.type_() == "change") {
                    ctrl.adjust(input);
                }
            }
        })?;
    }
    // Pointer capture keeps drag painting inside the grid. Ordinary clicks and
    // keyboard activation still work without pointer events.
    for event_name in ["pointerdown", "pointermove"] {
        on_event(app, &doc, "paint-grid", event_name, |ctrl, event| {
            let Ok(pointer) = event.dyn_into::<PointerEvent>() else {
                return;
            };
            if !pointer.is_primary() || pointer.buttons() & 1 == 0 {
                return;
            }
            let grid = ctrl.el("paint-grid");
            if pointer.type_() == "pointerdown" {
                let _ = grid.set_pointer_capture(pointer.pointer_id());
            } else if !grid.has_pointer_capture(pointer.pointer_id()) {
                return;
            }
            let Some(el) = ctrl
                .document
                .element_from_point(pointer.client_x() as f32, pointer.client_y() as f32)
            else {
                return;
            };
            let Some(idx) = el
                .id()
                .strip_prefix("led-")
                .and_then(|s| s.parse::<usize>().ok())
            else {
                return;
            };
            if idx < LED_COUNT
                && (pointer.type_() == "pointerdown"
                    || ctrl.model.paint_leds[idx] != ctrl.model.paint_brush)
            {
                ctrl.paint(idx);
                ctrl.sync_ui();
            }
        })?;
    }
    let app_c = Rc::clone(app);
    let resize = Closure::<dyn FnMut()>::new(move || app_c.borrow_mut().last_frame = None);
    app.borrow()
        .window
        .add_event_listener_with_callback("resize", resize.as_ref().unchecked_ref())?;
    app.borrow_mut()._closures.push(resize.into_js_value());

    // Console Up/Down command history
    on_event(app, &doc, "console-input", "keydown", |ctrl, ev| {
        let Ok(kev) = ev.dyn_into::<KeyboardEvent>() else {
            return;
        };
        let key = kev.key();
        if key != "ArrowUp" && key != "ArrowDown" {
            return;
        }
        let len = ctrl.model.cmd_history.len();
        if len == 0 {
            return;
        }
        kev.prevent_default();
        let next = match (key.as_str(), ctrl.model.history_cursor) {
            ("ArrowUp", None) => Some(len - 1),
            ("ArrowUp", Some(i)) => Some(i.saturating_sub(1)),
            ("ArrowDown", Some(i)) if i + 1 < len => Some(i + 1),
            ("ArrowDown", _) => None,
            _ => None,
        };
        ctrl.model.history_cursor = next;
        let text = next
            .and_then(|i| ctrl.model.cmd_history.get(i))
            .cloned()
            .unwrap_or_default();
        ctrl.input("console-input").set_value(&text);
    })?;

    on_event(app, &doc, "diag-report-details", "toggle", |ctrl, _| {
        if ctrl.details("diag-report-details").open()
            && ctrl.dialog().is_some_and(|d| d.id() == "settings")
        {
            ctrl.acknowledge_visible_report();
            ctrl.sync_ui();
        }
    })?;

    Ok(())
}

/// Register JS callbacks on `window.BulbBridge` for Web BLE & WebSocket events.
fn register_bridge_callbacks(app: &Rc<RefCell<AppController>>) -> Result<(), JsValue> {
    let cbs = Object::new();

    // Pure codec check. The bridge can call this synchronously without
    // borrowing the controller or exposing a partially initialized device.
    {
        let cb = Closure::<dyn Fn(String, Uint8Array) -> bool>::new(
            |kind: String, bytes: Uint8Array| match kind.as_str() {
                "state" => bulb_core::decode_state(&bytes.to_vec()).is_ok(),
                "telemetry" => bulb_core::decode_telemetry(&bytes.to_vec()).is_ok(),
                _ => false,
            },
        );
        Reflect::set(&cbs, &JsValue::from_str("validSnapshot"), cb.as_ref())?;
        app.borrow_mut()._closures.push(cb.into_js_value());
    }

    // onBleConnected(id, name)
    {
        let app_c = Rc::clone(app);
        let cb = Closure::<dyn FnMut(String, String)>::new(move |id: String, name: String| {
            let mut ctrl = app_c.borrow_mut();
            ctrl.paused_ble.remove(&id);
            if let Some(seen) = load_seen_crash(&ctrl.window, &id) {
                ctrl.model.seed_seen_crash(&id, seen);
            }
            if ctrl.model.on_ble_connected(&id, &name) {
                let (local_min, unix_secs) = browser_clock();
                ctrl.send_command(Command::SyncClock {
                    local_minute_of_day: local_min,
                    unix_secs,
                });
            }
            let name = ctrl.model.active_device().state().name;
            ctrl.sync_ui();
            ctrl.show_toast(&format!("Connected to {name}"));
        });
        let _ = Reflect::set(&cbs, &JsValue::from_str("onBleConnected"), cb.as_ref());
        app.borrow_mut()._closures.push(cb.into_js_value());
    }

    // onBleDisconnected(id, reconnect?)
    {
        let app_c = Rc::clone(app);
        let cb =
            Closure::<dyn FnMut(String, Option<Function>)>::new(
                move |id: String, reconnect: Option<Function>| {
                    let mut ctrl = app_c.borrow_mut();
                    if let Some(reconnect) = reconnect {
                        if let Some(dev) = ctrl.model.devices.iter().find(|dev| {
                            dev.transport() == TransportKind::Ble && dev.remote_id == id
                        }) {
                            let name = dev.state().name.as_str().to_owned();
                            ctrl.paused_ble.insert(id.clone(), (name, reconnect));
                            ctrl.show_toast("Bluetooth paused. Reconnect from the bulb list.");
                        }
                    } else {
                        ctrl.show_toast("Bluetooth disconnected");
                    }
                    ctrl.model.on_ble_disconnected(&id);
                    ctrl.sync_ui();
                },
            );
        let _ = Reflect::set(&cbs, &JsValue::from_str("onBleDisconnected"), cb.as_ref());
        app.borrow_mut()._closures.push(cb.into_js_value());
    }

    // onBleNotify(id, charKind, uint8Array)
    {
        let app_c = Rc::clone(app);
        let cb = Closure::<dyn FnMut(String, String, Uint8Array)>::new(
            move |id: String, kind: String, arr: Uint8Array| {
                let bytes = arr.to_vec();
                let mut ctrl = app_c.borrow_mut();
                let now = now_ms(&ctrl.window);
                if let Ok(true) =
                    ctrl.model
                        .on_gatt_notify(TransportKind::Ble, &id, &kind, &bytes, now)
                {
                    if kind == "diagnostics"
                        && ctrl
                            .model
                            .ble_diagnostics(&id)
                            .is_some_and(|d| d.record.is_none())
                    {
                        clear_seen_crash(&ctrl.window, &id);
                    }
                    if kind != "frame" {
                        ctrl.sync_ui();
                    }
                }
            },
        );
        let _ = Reflect::set(&cbs, &JsValue::from_str("onBleNotify"), cb.as_ref());
        app.borrow_mut()._closures.push(cb.into_js_value());
    }

    // onBleError(msg)
    {
        let app_c = Rc::clone(app);
        let cb = Closure::<dyn FnMut(String)>::new(move |msg: String| {
            let mut ctrl = app_c.borrow_mut();
            ctrl.show_toast(&msg);
        });
        let _ = Reflect::set(&cbs, &JsValue::from_str("onBleError"), cb.as_ref());
        app.borrow_mut()._closures.push(cb.into_js_value());
    }

    // onCopyResult(deviceId, token, ok)
    {
        let app_c = Rc::clone(app);
        let cb = Closure::<dyn FnMut(String, String, bool)>::new(
            move |device_id: String, token: String, ok: bool| {
                let mut ctrl = app_c.borrow_mut();
                if ok {
                    let dev = ctrl.model.active_device();
                    if dev.transport() == TransportKind::Ble
                        && dev.remote_id == device_id
                        && dev.diagnostics().and_then(|d| d.token.as_deref())
                            == Some(token.as_str())
                    {
                        ctrl.copied_report = Some((device_id, token));
                        ctrl.sync_ui();
                    }
                    ctrl.show_toast("Crash report copied");
                } else {
                    ctrl.show_toast("Select the report text to copy");
                }
            },
        );
        let _ = Reflect::set(&cbs, &JsValue::from_str("onCopyResult"), cb.as_ref());
        app.borrow_mut()._closures.push(cb.into_js_value());
    }

    // onWsStatus(status, url)
    {
        let app_c = Rc::clone(app);
        let cb = Closure::<dyn FnMut(String, String)>::new(move |status: String, _url: String| {
            let mut ctrl = app_c.borrow_mut();
            let ws = match status.as_str() {
                "connected" => {
                    if ctrl.dialog().is_some_and(|d| d.id() == "devices") {
                        ctrl.close();
                    }
                    ctrl.show_toast("Hub connected");
                    WsStatus::Connected
                }
                "connecting" => WsStatus::Connecting,
                "error" => {
                    ctrl.show_toast("Simulator hub unavailable");
                    WsStatus::Error
                }
                _ => WsStatus::Disconnected,
            };
            ctrl.model.on_ws_status(ws);
            ctrl.sync_ui();
        });
        let _ = Reflect::set(&cbs, &JsValue::from_str("onWsStatus"), cb.as_ref());
        app.borrow_mut()._closures.push(cb.into_js_value());
    }

    // onWsDevices(jsonStr)
    {
        let app_c = Rc::clone(app);
        let cb = Closure::<dyn FnMut(String)>::new(move |json: String| {
            let mut ctrl = app_c.borrow_mut();
            let now = now_ms(&ctrl.window);
            if ctrl.model.on_ws_devices_json(&json, now).is_ok() {
                ctrl.sync_ui();
            }
        });
        let _ = Reflect::set(&cbs, &JsValue::from_str("onWsDevices"), cb.as_ref());
        app.borrow_mut()._closures.push(cb.into_js_value());
    }

    // onWsNotify(deviceId, charKind, hex)
    {
        let app_c = Rc::clone(app);
        let cb = Closure::<dyn FnMut(String, String, String)>::new(
            move |id: String, kind: String, hex: String| {
                if let Some(bytes) = hex_to_bytes(&hex) {
                    let mut ctrl = app_c.borrow_mut();
                    let now = now_ms(&ctrl.window);
                    if let Ok(true) =
                        ctrl.model
                            .on_gatt_notify(TransportKind::Ws, &id, &kind, &bytes, now)
                    {
                        if kind != "frame" {
                            ctrl.sync_ui();
                        }
                    }
                }
            },
        );
        let _ = Reflect::set(&cbs, &JsValue::from_str("onWsNotify"), cb.as_ref());
        app.borrow_mut()._closures.push(cb.into_js_value());
    }

    // onWsTextResult(jsonStr)
    {
        let app_c = Rc::clone(app);
        let cb = Closure::<dyn FnMut(String)>::new(move |json: String| {
            let mut ctrl = app_c.borrow_mut();
            let now = now_ms(&ctrl.window);
            ctrl.model.on_ws_text_result_json(&json, now);
            ctrl.sync_ui();
        });
        let _ = Reflect::set(&cbs, &JsValue::from_str("onWsTextResult"), cb.as_ref());
        app.borrow_mut()._closures.push(cb.into_js_value());
    }

    bridge::register_callbacks(&cbs);
    Ok(())
}

/// Expose `window.bulbTextCmd(line)` globally for Playwright / DevTools / AI automation loops.
fn register_global_text_cmd(app: &Rc<RefCell<AppController>>) -> Result<(), JsValue> {
    let app_c = Rc::clone(app);
    let cb = Closure::<dyn FnMut(String) -> JsValue>::new(move |line: String| {
        let mut ctrl = app_c.borrow_mut();
        let json = match ctrl.run_text_cmd(&line) {
            Ok(res) => serde_json::to_string(&res).unwrap_or_else(|_| r#"{"ok":true}"#.to_string()),
            Err(err) => serde_json::json!({ "ok": false, "error": err }).to_string(),
        };
        js_sys::JSON::parse(&json).unwrap_or_else(|_| JsValue::from_str(&json))
    });
    let win = app.borrow().window.clone();
    Reflect::set(&win, &JsValue::from_str("bulbTextCmd"), cb.as_ref())?;
    app.borrow_mut()._closures.push(cb.into_js_value());
    Ok(())
}

type RafSlot = Rc<RefCell<Option<Closure<dyn FnMut(f64)>>>>;

/// Drive the `requestAnimationFrame` canvas render & virtual bulb simulation loop.
fn start_raf_loop(app: &Rc<RefCell<AppController>>) -> Result<(), JsValue> {
    let f: RafSlot = Rc::new(RefCell::new(None));
    let g = Rc::clone(&f);
    let app_c = Rc::clone(app);

    *g.borrow_mut() = Some(Closure::<dyn FnMut(f64)>::new(move |ts: f64| {
        {
            let mut ctrl = app_c.borrow_mut();
            ctrl.on_animation_frame(ts);
        }
        let win = app_c.borrow().window.clone();
        if let Some(cb) = f.borrow().as_ref() {
            let _ = win.request_animation_frame(cb.as_ref().unchecked_ref::<Function>());
        }
    }));

    let win = app.borrow().window.clone();
    if let Some(cb) = g.borrow().as_ref() {
        win.request_animation_frame(cb.as_ref().unchecked_ref::<Function>())?;
    }
    Ok(())
}

fn execute_out_action(action: OutAction) {
    match action {
        OutAction::BleGattWrite { device_id, bytes } => {
            bridge::write_ble(&device_id, &bytes);
        }
        OutAction::WsGattWrite { device_id, hex } => {
            bridge::ws_send_gatt_write(&device_id, &hex);
        }
        OutAction::WsTextCmd { device_id, line } => {
            bridge::ws_send_text_cmd(&device_id, &line);
        }
    }
}

fn on_event<F>(
    app: &Rc<RefCell<AppController>>,
    doc: &Document,
    id: &str,
    event_name: &str,
    mut handler: F,
) -> Result<(), JsValue>
where
    F: FnMut(&mut AppController, Event) + 'static,
{
    let Some(el) = doc.get_element_by_id(id) else {
        return Ok(());
    };
    let app_c = Rc::clone(app);
    let cb = Closure::<dyn FnMut(Event)>::new(move |ev: Event| {
        let mut ctrl = app_c.borrow_mut();
        handler(&mut ctrl, ev);
    });
    el.add_event_listener_with_callback(event_name, cb.as_ref().unchecked_ref())?;
    app.borrow_mut()._closures.push(cb.into_js_value());
    Ok(())
}

fn now_ms(window: &Window) -> f64 {
    window
        .performance()
        .map(|p| p.now())
        .unwrap_or_else(Date::now)
}

fn browser_clock() -> (u16, u64) {
    let d = Date::new_0();
    let local_min = (d.get_hours() * 60 + d.get_minutes()) as u16 % 1440;
    let unix_secs = (d.get_time() / 1000.0).max(0.0) as u64;
    (local_min, unix_secs)
}

fn crash_storage_key(remote_id: &str) -> String {
    format!("lastViewedCrash.{remote_id}")
}

fn load_seen_crash(window: &Window, remote_id: &str) -> Option<String> {
    let storage = window.local_storage().ok()??;
    storage.get_item(&crash_storage_key(remote_id)).ok()?
}

fn save_seen_crash(window: &Window, remote_id: &str, token: &str) {
    if let Ok(Some(storage)) = window.local_storage() {
        let _ = storage.set_item(&crash_storage_key(remote_id), token);
    }
}

fn clear_seen_crash(window: &Window, remote_id: &str) {
    if let Ok(Some(storage)) = window.local_storage() {
        let _ = storage.remove_item(&crash_storage_key(remote_id));
    }
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_attr(s: &str) -> String {
    escape_html(s).replace('"', "&quot;")
}
