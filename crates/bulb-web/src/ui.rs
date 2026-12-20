//! Browser bindings and input handling for the light controller.

use std::{cell::RefCell, rc::Rc};

use bulb_core::{
    index_to_designator, BuiltinPattern, BulbName, Command, CustomPattern, CustomStop, LightMode,
    PaintMotion, Rgbw, TransitionMode, CHAR_COMMAND_UUID, CHAR_FRAME_UUID, CHAR_STATE_UUID,
    CHAR_TELEMETRY_UUID, LED_COUNT, MAX_CUSTOM_STOPS, PALETTE_SWATCHES, PRESET_COUNT, SERVICE_UUID,
};
use js_sys::{Date, Function, Object, Reflect, Uint8Array};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{
    Document, Element, Event, HtmlCanvasElement, HtmlDialogElement, HtmlElement, HtmlInputElement,
    KeyboardEvent, PointerEvent, Window,
};

use crate::model::{
    format_countdown, format_hhmm, format_runtime, hex_to_bytes, parse_hhmm, pattern_label,
    pct_from_u8, preset_preview_css, rgbw_to_css, rgbw_to_hex_rgb, white_temperature, ActiveTab,
    AppModel, BuildSubMode, BulbBackend, OutAction, TransportKind, WsStatus, ANIMATED_PATTERNS,
};
use crate::view::{self, COLORS, MOTIONS, TABS, TIMERS, TRANSITIONS, WHITES};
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
    last_frame: Option<[Rgbw; LED_COUNT]>,
    last_frame_ms: f64,
    last_sync_ms: f64,
    last_status: Option<(u8, bool, bool, u32, bool)>,
    toast_until_ms: f64,
    last_device_list: String,
    last_device: String,
    slider_touch: Option<SliderTouch>,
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
            last_device: String::new(),
            slider_touch: None,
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
        let dialog: HtmlDialogElement = self.el(id).unchecked_into();
        if id == "settings" {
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

    fn status(&self) -> (u8, bool, bool, u32, bool) {
        let t = self.model.active_telemetry();
        (
            t.battery_pct,
            t.charging,
            t.is_sleeping,
            t.sleep_remaining_secs,
            self.model.active_state().power,
        )
    }

    fn sync_ui(&mut self) {
        let state = self.model.active_state();
        let tel = self.model.active_telemetry();
        let kind = self.model.active_device().transport();
        // An open settings form or preset save belongs only to the bulb that opened it.
        if self.last_device != self.model.active_id {
            self.last_device.clone_from(&self.model.active_id);
            self.slider_touch = None;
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
            self.el(&format!("pane-{id}")).set_hidden(!selected);
        }
        match self.model.active_tab {
            ActiveTab::White => {
                let active = match state.mode {
                    LightMode::Solid { color } => white_temperature(color),
                    _ => None,
                };
                for (k, _, _) in WHITES {
                    self.pressed(&format!("kelvin-{k}"), active == Some(k));
                }
                self.range(
                    "kelvin",
                    self.model.kelvin,
                    &format!("{} K", self.model.kelvin),
                );
                self.percent("kelvin-white", self.model.kelvin_white_ch);
            }
            ActiveTab::Color => {
                self.palette(
                    "swatch",
                    if let LightMode::Solid { color } = state.mode {
                        Some(color)
                    } else {
                        None
                    },
                );
                self.range("hue", self.model.hue, &format!("{}°", self.model.hue));
                let color = rgbw_to_css(Rgbw::from_hsv(self.model.hue, 255, 255));
                let _ = self
                    .el("sl-sat")
                    .style()
                    .set_property("--track", &format!("linear-gradient(90deg,#fff,{color})"));
                self.percent("sat", self.model.saturation);
                self.percent("white", self.model.white_ch);
            }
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
                    self.el("row-pat-intensity")
                        .set_hidden(pat == BuiltinPattern::Christmas);
                    self.percent("pat-intensity", params.intensity);
                    self.el("pattern-colors")
                        .set_hidden(pat == BuiltinPattern::Rainbow);
                    self.input("pat-c1-in")
                        .set_value(&rgbw_to_hex_rgb(params.primary));
                    self.input("pat-c2-in")
                        .set_value(&rgbw_to_hex_rgb(params.secondary));
                }
            }
            ActiveTab::Custom => self.sync_custom(),
        }
        if let Some(dialog) = self.dialog() {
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
                    let runtime = format_runtime(tel.estimated_runtime_mins, tel.is_sleeping);
                    self.text("runtime", &runtime);
                    self.range(
                        "power-cap",
                        state.power_limit_ma,
                        &format!("{} mA", state.power_limit_ma),
                    );
                    self.el("sim-charge").set_hidden(kind != TransportKind::Sim);
                    self.checked("sim-charge", tel.charging);
                }
                "console" => {
                    self.text("console-bulb", state.name.as_str());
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
                    let schedule = state.sleep.schedule;
                    self.checked("schedule", schedule.enabled);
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

    fn palette(&self, group: &str, selected: Option<Rgbw>) {
        for (i, &color) in PALETTE_SWATCHES.iter().enumerate() {
            self.pressed(&format!("{group}-{i}"), selected == Some(color));
        }
    }

    fn sync_custom(&self) {
        let model = &self.model;
        let seq = model.build_sub_mode == BuildSubMode::Sequence;
        self.pressed("edit-sequence", seq);
        self.pressed("edit-paint", !seq);
        self.el("sequence").set_hidden(!seq);
        self.el("paint").set_hidden(seq);
        let active = matches!(model.active_state().mode, LightMode::Custom{custom} if matches!(custom,CustomPattern::Sequence{..})==seq);
        self.el("apply-custom")
            .set_hidden(active && model.active_state().power);
        if seq {
            let len = model.seq_len as usize;
            for (idx, stop) in model.seq_stops.iter().enumerate() {
                let id = format!("step-{idx}");
                let btn = self.el(&id);
                btn.set_hidden(idx >= len);
                let _ = btn
                    .style()
                    .set_property("--color", &rgbw_to_css(stop.color));
                self.pressed(&id, idx == model.seq_selected);
            }
            self.el("add-stop").set_hidden(len >= MAX_CUSTOM_STOPS);
            self.el("remove-stop").set_hidden(len <= 1);
            let stop = model.seq_stops[model.seq_selected];
            self.input("seq-color-in")
                .set_value(&rgbw_to_hex_rgb(stop.color));
            self.palette("stop-color", Some(stop.color));
            self.range(
                "seq-dur",
                stop.duration_ds,
                &format!("{:.1} s", stop.duration_ds as f32 / 10.0),
            );
            for (tr, _) in TRANSITIONS {
                self.pressed(&format!("tr-{}", tr.slug()), tr == model.seq_transition);
            }
            self.percent("seq-speed", model.seq_speed);
        } else {
            for (i, &color) in model.paint_leds.iter().enumerate() {
                let button = self.el(&format!("led-{i}"));
                let (r, g, b) = color.to_srgb_preview();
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
            self.palette("brush", Some(model.paint_brush));
            self.input("brush-custom-in")
                .set_value(&rgbw_to_hex_rgb(model.paint_brush));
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
        if html != self.last_device_list {
            self.el("device-list").set_inner_html(&html);
            self.last_device_list = html;
        }
        self.el("btn-ble").set_hidden(!self.model.ble_supported);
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
        }
        match id.as_str() {
            "btn-device" => self.open("devices"),
            "btn-settings" => self.open("settings"),
            "btn-presets" => self.open("presets"),
            "btn-timer" => self.open("timer"),
            "btn-console" => self.open("console"),
            "btn-ble" => bridge::connect_ble(
                SERVICE_UUID,
                CHAR_COMMAND_UUID,
                CHAR_STATE_UUID,
                CHAR_TELEMETRY_UUID,
                CHAR_FRAME_UUID,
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
            "apply-custom" => self.play_custom(),
            "reset-pattern" => {
                if let LightMode::Builtin { pattern, .. } = state.mode {
                    self.send_command(Command::SetBuiltinPattern {
                        pattern,
                        params: pattern.default_params(),
                    });
                }
            }
            "add-stop" => {
                let count = self.model.seq_len as usize;
                if count < MAX_CUSTOM_STOPS {
                    self.model.seq_stops[count] = CustomStop {
                        color: PALETTE_SWATCHES[count % PALETTE_SWATCHES.len()],
                        duration_ds: self.model.seq_stops[count - 1].duration_ds,
                    };
                    self.model.seq_len += 1;
                    self.model.seq_selected = count;
                    self.play_custom();
                }
            }
            "remove-stop" => {
                let count = self.model.seq_len as usize;
                if count > 1 {
                    let i = self.model.seq_selected;
                    self.model.seq_stops.copy_within(i + 1..count, i);
                    self.model.seq_len -= 1;
                    self.model.seq_selected = i.min(count - 2);
                    self.play_custom();
                }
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
            "schedule" => {
                let mut sleep = state.sleep;
                sleep.schedule.enabled = !sleep.schedule.enabled;
                if sleep.schedule.enabled {
                    let (local_minute_of_day, unix_secs) = browser_clock();
                    self.send_command(Command::SyncClock {
                        local_minute_of_day,
                        unix_secs,
                    });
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
                    self.set_temperature(k);
                }
            }
            "swatch" | "stop-color" | "brush" => {
                if let Some(&color) = PALETTE_SWATCHES.get(index) {
                    match group {
                        "swatch" => {
                            self.model.sync_color_from_solid(color);
                            if index < 3 {
                                self.model.active_tab = ActiveTab::White;
                            }
                            self.send_command(Command::SetSolidColor { color });
                        }
                        "stop-color" => {
                            self.model.seq_stops[self.model.seq_selected].color = color;
                            self.play_custom();
                        }
                        _ => self.model.paint_brush = color,
                    }
                }
            }
            "pat" => {
                if let Some(pattern) = BuiltinPattern::from_slug(value) {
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

    fn set_temperature(&mut self, kelvin: u16) {
        self.model.kelvin = kelvin;
        let color = Rgbw::from_kelvin(kelvin);
        self.model.kelvin_white_ch = color.w;
        self.send_command(Command::SetSolidColor { color });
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
            "sl-kelvin" => self.set_temperature(number),
            "sl-kelvin-white" | "sl-white" => {
                let color = self.model.mix_white(byte);
                self.send_command(Command::SetSolidColor { color });
            }
            "sl-hue" | "sl-sat" => {
                if id == "sl-hue" {
                    self.model.hue = number;
                } else {
                    self.model.saturation = byte;
                }
                self.send_command(Command::SetSolidColor {
                    color: self.model.current_color_mode_rgbw(),
                });
            }
            "sl-pat-speed" | "sl-pat-intensity" | "pat-c1-in" | "pat-c2-in" => {
                let LightMode::Builtin {
                    pattern,
                    mut params,
                } = state.mode
                else {
                    return;
                };
                match id.as_str() {
                    "sl-pat-speed" => params.speed = byte,
                    "sl-pat-intensity" => params.intensity = byte,
                    "pat-c1-in" => {
                        if let Some(c) = Rgbw::from_hex(&value) {
                            params.primary = c;
                        }
                    }
                    _ => {
                        if let Some(c) = Rgbw::from_hex(&value) {
                            params.secondary = c;
                        }
                    }
                }
                self.send_command(Command::SetBuiltinPattern { pattern, params });
            }
            "seq-color-in" | "sl-seq-dur" | "sl-seq-speed" | "sl-paint-speed" => {
                let stop = &mut self.model.seq_stops[self.model.seq_selected];
                match id.as_str() {
                    "seq-color-in" => {
                        if let Some(c) = Rgbw::from_hex(&value) {
                            stop.color = c;
                        }
                    }
                    "sl-seq-dur" => stop.duration_ds = number,
                    "sl-seq-speed" => self.model.seq_speed = byte,
                    _ => self.model.paint_speed = byte,
                }
                self.play_custom();
            }
            "brush-custom-in" => {
                if let Some(c) = Rgbw::from_hex(&value) {
                    self.model.paint_brush = c;
                }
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
        let frame = self.model.active_device().render_frame(ts);
        if self.last_frame != Some(frame) {
            canvas::render_bulb_canvas(
                &self.canvas,
                &frame,
                self.model.show_pcb_overlay,
                self.window.device_pixel_ratio().clamp(1.0, 3.0),
            );
            self.last_frame = Some(frame);
        }
        if ts - self.last_sync_ms >= 500.0 {
            self.last_sync_ms = ts;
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

fn mode_label(mode: LightMode) -> &'static str {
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
    }
}

fn wire_events(app: &Rc<RefCell<AppController>>) -> Result<(), JsValue> {
    let doc = app.borrow().document.clone();
    on_event(app, &doc, "app", "click", |ctrl, event| {
        let Some(target) = event.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
            return;
        };
        if let Ok(Some(button)) = target.closest("button") {
            ctrl.click(button);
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

    Ok(())
}

/// Register JS callbacks on `window.BulbBridge` for Web BLE & WebSocket events.
fn register_bridge_callbacks(app: &Rc<RefCell<AppController>>) -> Result<(), JsValue> {
    let cbs = Object::new();

    // onBleConnected(id, name)
    {
        let app_c = Rc::clone(app);
        let cb = Closure::<dyn FnMut(String, String)>::new(move |id: String, name: String| {
            let mut ctrl = app_c.borrow_mut();
            ctrl.model.on_ble_connected(&id, &name);
            let (local_min, unix_secs) = browser_clock();
            ctrl.send_command(Command::SyncClock {
                local_minute_of_day: local_min,
                unix_secs,
            });
            ctrl.sync_ui();
            ctrl.show_toast(&format!("Connected to {name}"));
        });
        let _ = Reflect::set(&cbs, &JsValue::from_str("onBleConnected"), cb.as_ref());
        app.borrow_mut()._closures.push(cb.into_js_value());
    }

    // onBleDisconnected(id)
    {
        let app_c = Rc::clone(app);
        let cb = Closure::<dyn FnMut(String)>::new(move |id: String| {
            let mut ctrl = app_c.borrow_mut();
            ctrl.model.on_ble_disconnected(&id);
            ctrl.sync_ui();
            ctrl.show_toast("Bluetooth disconnected");
        });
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
            if ctrl.model.on_ws_devices_json(&json).is_ok() {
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
            ctrl.model.on_ws_text_result_json(&json);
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

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_attr(s: &str) -> String {
    escape_html(s).replace('"', "&quot;")
}
