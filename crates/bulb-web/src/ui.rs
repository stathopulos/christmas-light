//! Complete Rust DOM construction, state synchronization, event delegation,
//! and 60fps animation/canvas controller.

use std::cell::RefCell;
use std::rc::Rc;

use bulb_core::{
    index_to_designator, xy_to_index, BulbName, BuiltinPattern, Command, CustomStop, LightMode,
    PaintMotion, Rgbw, TransitionMode, CHAR_COMMAND_UUID, CHAR_FRAME_UUID, CHAR_STATE_UUID,
    CHAR_TELEMETRY_UUID, GRID_HEIGHT, GRID_WIDTH, LED_COUNT, MAX_CUSTOM_STOPS, PALETTE_SWATCHES,
    PRESET_COUNT, SERVICE_UUID,
};
use js_sys::{Date, Function, Object, Reflect, Uint8Array};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{
    Document, Element, Event, HtmlCanvasElement, HtmlElement, HtmlInputElement, KeyboardEvent,
    MouseEvent, PointerEvent, Window,
};

use crate::bridge;
use crate::canvas::{point_to_hue_sat, render_bulb_canvas, WheelCache};
use crate::icons;
use crate::model::{
    format_countdown, format_hhmm, format_runtime, hex_to_bytes, parse_hhmm, pattern_label,
    pattern_tile_gradient, pct_from_u8, preset_preview_css, rgb_from_hs, rgbw_to_css,
    rgbw_to_hex_rgb, ActiveTab, AppModel, BuildSubMode, BulbBackend, ColorSubMode, OutAction,
    TransportKind, WsStatus, ANIMATED_PATTERNS,
};

const KELVIN_PRESETS: [(u16, &str); 5] = [
    (2200, "2200K"),
    (2700, "2700K"),
    (3200, "3200K"),
    (4500, "4500K"),
    (6500, "6500K"),
];

const TIMER_PRESETS: [(u16, &str); 6] = [
    (0, "Off"),
    (15, "15m"),
    (30, "30m"),
    (60, "1h"),
    (120, "2h"),
    (240, "4h"),
];

const TRANSITIONS: [(TransitionMode, &str, &str); 4] = [
    (TransitionMode::Snap, "Snap", icons::SNAP),
    (TransitionMode::Fade, "Fade", icons::FADE),
    (TransitionMode::Ripple, "Ripple", icons::RIPPLE),
    (TransitionMode::Sparkle, "Sparkle", icons::SPARKLES),
];

const PAINT_MOTIONS: [(PaintMotion, &str, &str); 4] = [
    (PaintMotion::Static, "Static", icons::STATIC_DOT),
    (PaintMotion::Breathe, "Breathe", icons::PAT_BREATHE),
    (PaintMotion::Shimmer, "Shimmer", icons::SPARKLES),
    (PaintMotion::Rotate, "Rotate", icons::ROTATE),
];

/// Persistent handles to live DOM elements and runtime animation state.
pub struct AppController {
    pub window: Window,
    pub document: Document,
    pub model: AppModel,
    pub wheel_cache: WheelCache,
    pub bulb_canvas: HtmlCanvasElement,
    pub wheel_canvas: HtmlCanvasElement,
    pub wheel_dragging: bool,
    pub paint_dragging: bool,
    pub last_frame_ms: f64,
    pub last_sync_ms: f64,
    pub last_glow_update_ms: f64,
    pub toast_until_ms: f64,
    /// Last rendered console line count so we only update/scroll when new lines arrive.
    pub rendered_console_len: usize,
    /// Last active device id synced into the rename input (avoids clobbering typing).
    pub last_rename_dev_id: String,
    pub last_rename_value: String,
    /// Keeps long-lived `wasm_bindgen` closures alive for the page lifetime.
    _closures: Vec<JsValue>,
}

impl AppController {
    pub fn mount(window: Window, document: Document) -> Result<Rc<RefCell<Self>>, JsValue> {
        let root = document
            .get_element_by_id("app")
            .ok_or_else(|| JsValue::from_str("missing #app root"))?;

        let ble_supported = bridge::is_ble_supported();
        let mut model = AppModel::new(ble_supported);

        // Seed local virtual bulbs with browser wall clock so Daily Schedule works immediately.
        let (local_min, unix_secs) = browser_clock();
        for dev in &mut model.devices {
            if let BulbBackend::LocalSim(ref mut sim) = dev.backend {
                sim.apply_command(Command::SyncClock {
                    local_minute_of_day: local_min,
                    unix_secs,
                });
            }
        }

        root.set_inner_html(&build_shell_html(ble_supported));

        let bulb_canvas = get_el::<HtmlCanvasElement>(&document, "bulb-canvas")?;
        let wheel_canvas = get_el::<HtmlCanvasElement>(&document, "wheel-canvas")?;

        let app = Rc::new(RefCell::new(Self {
            window: window.clone(),
            document: document.clone(),
            model,
            wheel_cache: WheelCache::new(),
            bulb_canvas,
            wheel_canvas,
            wheel_dragging: false,
            paint_dragging: false,
            last_frame_ms: now_ms(&window),
            last_sync_ms: 0.0,
            last_glow_update_ms: 0.0,
            toast_until_ms: 0.0,
            rendered_console_len: 0,
            last_rename_dev_id: String::new(),
            last_rename_value: String::new(),
            _closures: Vec::new(),
        }));

        wire_events(&app)?;
        register_bridge_callbacks(&app)?;
        register_global_text_cmd(&app)?;

        app.borrow_mut().sync_ui();
        start_raf_loop(&app)?;

        Ok(app)
    }

    /// Show a brief bottom toast notification.
    pub fn show_toast(&mut self, msg: &str) {
        let now = now_ms(&self.window);
        self.toast_until_ms = now + 2200.0;
        if let Some(el) = self.document.get_element_by_id("toast") {
            el.set_text_content(Some(msg));
            let _ = el.class_list().add_1("show");
        }
    }

    /// Dispatch a GATT command through `AppModel` and send outbound BLE/WS bytes if remote.
    pub fn send_command(&mut self, cmd: Command) {
        let now = now_ms(&self.window);
        match self.model.dispatch_command(cmd, now) {
            Ok((_hex, out)) => {
                if let Some(action) = out {
                    execute_out_action(action);
                }
            }
            Err(err) => self.show_toast(&err),
        }
    }

    /// Execute a `bulb_core::text_cmd` line and return the structured `TextResult` or error.
    pub fn run_text_cmd(&mut self, line: &str) -> Result<bulb_core::text_cmd::TextResult, String> {
        let now = now_ms(&self.window);
        match self.model.execute_text_cmd(line, now) {
            Ok((res, out)) => {
                if let Some(action) = out {
                    execute_out_action(action);
                }
                self.sync_ui();
                Ok(res)
            }
            Err(err) => {
                self.model.push_console_log(line, &format!("err: {err}"));
                self.sync_ui();
                Err(err)
            }
        }
    }

    /// Synchronize every visible control with `self.model`.
    pub fn sync_ui(&mut self) {
        let doc = self.document.clone();
        let state = self.model.active_state();
        let telem = self.model.active_telemetry();
        let active_dev = self.model.active_device().clone();
        let transport = active_dev.transport();

        // Top Bar: Device pill
        if let Some(el) = doc.get_element_by_id("active-dev-name") {
            el.set_text_content(Some(state.name.as_str()));
        }
        if let Some(el) = doc.get_element_by_id("active-dev-dot") {
            el.set_class_name(&format!("transport-dot {}", transport.css_class()));
        }

        // BLE button state
        if let Some(el) = doc.get_element_by_id("btn-ble") {
            let has_ble = self
                .model
                .devices
                .iter()
                .any(|d| d.transport() == TransportKind::Ble);
            let mut cls = String::from("icon-btn");
            if !self.model.ble_supported {
                cls.push_str(" ble-unavail");
            } else if has_ble {
                cls.push_str(" ble-on");
            }
            el.set_class_name(&cls);
        }

        // WS button state
        if let Some(el) = doc.get_element_by_id("btn-ws") {
            let cls = match self.model.ws_status {
                WsStatus::Connected => "icon-btn ws-on",
                WsStatus::Connecting => "icon-btn ws-connecting",
                WsStatus::Disconnected | WsStatus::Error => "icon-btn",
            };
            el.set_class_name(cls);
        }

        // Battery pill
        if let Some(el) = doc.get_element_by_id("btn-batt") {
            let mut cls = String::from("batt-pill");
            if telem.charging {
                cls.push_str(" charging");
            } else if telem.battery_pct <= 15 {
                cls.push_str(" low");
            }
            el.set_class_name(&cls);
            el.set_inner_html(&format!(
                "{}<span>{}%</span>",
                icons::battery_svg(telem.battery_pct, telem.charging),
                telem.battery_pct
            ));
        }

        // Console toggle button & drawer
        if let Some(el) = doc.get_element_by_id("btn-console") {
            toggle_class(&el, "active", self.model.console_open);
        }
        if let Some(el) = doc.get_element_by_id("console-drawer") {
            toggle_class(&el, "open", self.model.console_open);
        }
        if self.rendered_console_len != self.model.console_lines.len() {
            if let Some(log_el) = doc.get_element_by_id("console-log") {
                log_el.set_text_content(Some(&self.model.console_lines.join("\n")));
                log_el.set_scroll_top(log_el.scroll_height());
            }
            self.rendered_console_len = self.model.console_lines.len();
        }
        if let Some(hex_el) = doc.get_element_by_id("console-hex") {
            if self.model.last_gatt_hex.is_empty() {
                hex_el.set_text_content(Some(""));
            } else {
                hex_el.set_text_content(Some(&format!("GATT: {}", self.model.last_gatt_hex)));
            }
        }

        // Power button
        if let Some(el) = doc.get_element_by_id("btn-power") {
            let cls = if telem.is_sleeping {
                "power-btn sleeping"
            } else if state.power {
                "power-btn on"
            } else {
                "power-btn"
            };
            el.set_class_name(cls);
        }

        // Device dropdown menu
        if let Some(menu) = doc.get_element_by_id("device-menu") {
            toggle_class(&menu, "open", self.model.device_menu_open);
            if self.model.device_menu_open {
                let mut html = String::new();
                for dev in &self.model.devices {
                    let st = dev.state();
                    let tm = dev.telemetry();
                    let t = dev.transport();
                    let selected = if dev.id == self.model.active_id {
                        " selected"
                    } else {
                        ""
                    };
                    let disc = if t == TransportKind::Ble {
                        format!(
                            r#"<span class="device-disc-btn" data-dev-disc="{}" title="Disconnect">{}</span>"#,
                            escape_attr(&dev.remote_id),
                            icons::CLOSE_X
                        )
                    } else {
                        String::new()
                    };
                    html.push_str(&format!(
                        r#"<div class="device-item{selected}" data-dev-id="{}"><div class="device-item-main"><span class="transport-dot {}"></span><span class="device-name">{}</span></div><div class="device-item-meta"><span class="device-tag">{}</span><span>{}%</span>{disc}</div></div>"#,
                        escape_attr(&dev.id),
                        t.css_class(),
                        escape_html(st.name.as_str()),
                        t.badge(),
                        tm.battery_pct
                    ));
                }
                menu.set_inner_html(&html);
            }
        }

        // Hero PCB toggle + floating badge
        if let Some(el) = doc.get_element_by_id("btn-pcb-toggle") {
            toggle_class(&el, "active", self.model.show_pcb_overlay);
        }
        if let Some(badge) = doc.get_element_by_id("hero-badge") {
            if telem.is_sleeping {
                badge.set_inner_html(&format!("{}<span>Sleep</span>", icons::MOON));
                let _ = badge.class_list().add_1("visible");
            } else if telem.sleep_remaining_secs > 0 {
                badge.set_inner_html(&format!(
                    "{}<span>{}</span>",
                    icons::MOON,
                    format_countdown(telem.sleep_remaining_secs)
                ));
                let _ = badge.class_list().add_1("visible");
            } else {
                let _ = badge.class_list().remove_1("visible");
            }
        }

        // Brightness slider
        let bri_pct = pct_from_u8(state.brightness);
        set_range_value(&doc, "sl-bri", state.brightness as i64);
        set_text(&doc, "val-bri", &format!("{bri_pct}%"));
        set_slider_fill(&doc, "sl-bri", bri_pct as f64);

        // 4-Tab Segmented Bar & Panes
        let tabs = [
            (ActiveTab::Color, "tab-btn-color", "pane-color"),
            (ActiveTab::Patterns, "tab-btn-patterns", "pane-patterns"),
            (ActiveTab::Build, "tab-btn-build", "pane-build"),
            (ActiveTab::Sleep, "tab-btn-sleep", "pane-sleep"),
        ];
        for (tab, btn_id, pane_id) in tabs {
            let active = self.model.active_tab == tab;
            if let Some(el) = doc.get_element_by_id(btn_id) {
                toggle_class(&el, "active", active);
            }
            if let Some(el) = doc.get_element_by_id(pane_id) {
                toggle_class(&el, "active", active);
            }
        }

        // Tab 1: Color (Color wheel+sliders vs White Kelvin mode)
        if self.model.active_tab == ActiveTab::Color {
            let is_color = self.model.color_sub_mode == ColorSubMode::Color;
            if let Some(el) = doc.get_element_by_id("sub-btn-color") {
                toggle_class(&el, "active", is_color);
            }
            if let Some(el) = doc.get_element_by_id("sub-btn-white") {
                toggle_class(&el, "active", !is_color);
            }
            if let Some(el) = doc.get_element_by_id("sub-pane-color") {
                toggle_class(&el, "active", is_color);
            }
            if let Some(el) = doc.get_element_by_id("sub-pane-white") {
                toggle_class(&el, "active", !is_color);
            }

            if is_color {
                let dpr = self.window.device_pixel_ratio().clamp(1.0, 3.0);
                self.wheel_cache.render(
                    &self.wheel_canvas,
                    self.model.wheel_hue,
                    self.model.wheel_sat,
                    dpr,
                );
                set_range_value(&doc, "sl-hue", self.model.wheel_hue as i64);
                set_text(&doc, "val-hue", &format!("{}°", self.model.wheel_hue));
                let sat_pct = pct_from_u8(self.model.wheel_sat);
                set_range_value(&doc, "sl-sat", self.model.wheel_sat as i64);
                set_text(&doc, "val-sat", &format!("{sat_pct}%"));
                let (hr, hg, hb) = rgb_from_hs(self.model.wheel_hue, 255);
                if let Some(el) = doc.get_element_by_id("sl-sat") {
                    if let Ok(he) = el.dyn_into::<HtmlElement>() {
                        let _ = he.style().set_property(
                            "background",
                            &format!("linear-gradient(90deg, #e8edf5 0%, rgb({hr},{hg},{hb}) 100%)"),
                        );
                    }
                }
                set_range_value(&doc, "sl-white", self.model.white_ch as i64);
                set_text(
                    &doc,
                    "val-white",
                    &format!("{}%", pct_from_u8(self.model.white_ch)),
                );
            } else {
                set_range_value(&doc, "sl-kelvin", self.model.kelvin as i64);
                set_text(&doc, "val-kelvin", &format!("{}K", self.model.kelvin));
                set_range_value(&doc, "sl-kelvin-white", self.model.kelvin_white_ch as i64);
                set_text(
                    &doc,
                    "val-kelvin-white",
                    &format!("{}%", pct_from_u8(self.model.kelvin_white_ch)),
                );
                for (k, _) in KELVIN_PRESETS {
                    if let Some(el) = doc.get_element_by_id(&format!("kchip-{k}")) {
                        toggle_class(&el, "active", self.model.kelvin.abs_diff(k) <= 75);
                    }
                }
            }

            let active_solid = match state.mode {
                LightMode::Solid { color } => Some(color),
                _ => None,
            };
            for (i, sw) in PALETTE_SWATCHES.iter().enumerate() {
                if let Some(el) = doc.get_element_by_id(&format!("swatch-{i}")) {
                    toggle_class(&el, "active", active_solid == Some(*sw));
                }
            }
        }

        // Tab 2: Patterns
        let active_pat = match state.mode {
            LightMode::Builtin { pattern, params } => Some((pattern, params)),
            _ => None,
        };
        for pat in ANIMATED_PATTERNS {
            if let Some(el) = doc.get_element_by_id(&format!("pat-{}", pat.slug())) {
                let is_on = matches!(active_pat, Some((p, _)) if p == pat);
                toggle_class(&el, "active", is_on);
            }
        }
        let params = active_pat
            .map(|(_, p)| p)
            .unwrap_or_else(|| BuiltinPattern::Fire.default_params());
        let spd_pct = pct_from_u8(params.speed);
        let int_pct = pct_from_u8(params.intensity);
        set_range_value(&doc, "sl-pat-speed", params.speed as i64);
        set_text(&doc, "val-pat-speed", &format!("{spd_pct}%"));
        set_slider_fill(&doc, "sl-pat-speed", spd_pct as f64);

        set_range_value(&doc, "sl-pat-intensity", params.intensity as i64);
        set_text(&doc, "val-pat-intensity", &format!("{int_pct}%"));
        set_slider_fill(&doc, "sl-pat-intensity", int_pct as f64);

        set_bg_color(&doc, "pat-c1-dot", &rgbw_to_css(params.primary));
        set_bg_color(&doc, "pat-c2-dot", &rgbw_to_css(params.secondary));
        set_input_value(&doc, "pat-c1-in", &rgbw_to_hex_rgb(params.primary));
        set_input_value(&doc, "pat-c2-in", &rgbw_to_hex_rgb(params.secondary));

        // Tab 3: Build
        let is_seq = self.model.build_sub_mode == BuildSubMode::Sequence;
        if let Some(el) = doc.get_element_by_id("sub-btn-seq") {
            toggle_class(&el, "active", is_seq);
        }
        if let Some(el) = doc.get_element_by_id("sub-btn-paint") {
            toggle_class(&el, "active", !is_seq);
        }
        if let Some(el) = doc.get_element_by_id("sub-pane-seq") {
            toggle_class(&el, "active", is_seq);
        }
        if let Some(el) = doc.get_element_by_id("sub-pane-paint") {
            toggle_class(&el, "active", !is_seq);
        }

        // Sequence Builder sync
        if let Some(row) = doc.get_element_by_id("seq-stops-row") {
            let mut html = String::new();
            let count = (self.model.seq_len as usize).clamp(1, MAX_CUSTOM_STOPS);
            for i in 0..count {
                let c = rgbw_to_css(self.model.seq_stops[i].color);
                let active = if i == self.model.seq_selected {
                    " active"
                } else {
                    ""
                };
                let del = if i == self.model.seq_selected && count > 1 {
                    format!(r#"<span class="stop-del" data-stop-del="{i}">×</span>"#)
                } else {
                    String::new()
                };
                html.push_str(&format!(
                    r#"<button type="button" class="stop-chip{active}" data-stop-idx="{i}" style="background:{c};" aria-label="Stop {}">{del}</button>"#,
                    i + 1
                ));
            }
            if count < MAX_CUSTOM_STOPS {
                html.push_str(&format!(
                    r#"<button type="button" class="stop-add" data-stop-add="1" aria-label="Add stop">{}</button>"#,
                    icons::PLUS
                ));
            }
            row.set_inner_html(&html);
        }
        let sel_idx = self
            .model
            .seq_selected
            .min((self.model.seq_len as usize).saturating_sub(1));
        let sel_stop = self.model.seq_stops[sel_idx];
        set_input_value(&doc, "seq-color-in", &rgbw_to_hex_rgb(sel_stop.color));
        for (tr, _, _) in TRANSITIONS {
            if let Some(el) = doc.get_element_by_id(&format!("tr-{}", tr.slug())) {
                toggle_class(&el, "active", self.model.seq_transition == tr);
            }
        }
        let dur_ds = sel_stop.duration_ds.clamp(2, 100);
        set_range_value(&doc, "sl-seq-dur", dur_ds as i64);
        set_text(
            &doc,
            "val-seq-dur",
            &format!("{:.1}s", dur_ds as f64 / 10.0),
        );
        set_slider_fill(&doc, "sl-seq-dur", ((dur_ds - 2) as f64 / 98.0) * 100.0);

        let seq_spd_pct = pct_from_u8(self.model.seq_speed);
        set_range_value(&doc, "sl-seq-speed", self.model.seq_speed as i64);
        set_text(&doc, "val-seq-speed", &format!("{seq_spd_pct}%"));
        set_slider_fill(&doc, "sl-seq-speed", seq_spd_pct as f64);

        // 3x3 Paint Grid sync
        for y in 0..GRID_HEIGHT as u8 {
            for x in 0..GRID_WIDTH as u8 {
                if let Some(idx) = xy_to_index(x, y) {
                    if let Some(cell) = doc.get_element_by_id(&format!("paint-cell-{idx}")) {
                        let c = self.model.paint_leds[idx];
                        let (r, g, b) = c.to_srgb_preview();
                        let lit = r.max(g).max(b);
                        let style = if lit > 8 {
                            format!("background:rgb({r},{g},{b});")
                        } else {
                            "background:#1a1e26;".to_string()
                        };
                        let _ = cell.set_attribute("style", &style);
                    }
                }
            }
        }
        for (i, sw) in PALETTE_SWATCHES.iter().enumerate() {
            if let Some(el) = doc.get_element_by_id(&format!("brush-{i}")) {
                toggle_class(&el, "active", self.model.paint_brush == *sw);
            }
        }
        if let Some(el) = doc.get_element_by_id("brush-eraser") {
            toggle_class(&el, "active", self.model.paint_brush == Rgbw::BLACK);
        }
        set_input_value(&doc, "brush-custom-in", &rgbw_to_hex_rgb(self.model.paint_brush));
        for (m, _, _) in PAINT_MOTIONS {
            if let Some(el) = doc.get_element_by_id(&format!("pm-{}", m.slug())) {
                toggle_class(&el, "active", self.model.paint_motion == m);
            }
        }
        let pm_spd_pct = pct_from_u8(self.model.paint_speed);
        set_range_value(&doc, "sl-paint-speed", self.model.paint_speed as i64);
        set_text(&doc, "val-paint-speed", &format!("{pm_spd_pct}%"));
        set_slider_fill(&doc, "sl-paint-speed", pm_spd_pct as f64);

        // Tab 4: Sleep & Device
        for (mins, _) in TIMER_PRESETS {
            if let Some(el) = doc.get_element_by_id(&format!("timer-{mins}")) {
                toggle_class(&el, "active", state.sleep.timer_mins == mins);
            }
        }
        if let Some(cd) = doc.get_element_by_id("sleep-countdown") {
            if telem.sleep_remaining_secs > 0 {
                cd.set_text_content(Some(&format_countdown(telem.sleep_remaining_secs)));
                let _ = cd.class_list().add_1("visible");
            } else {
                let _ = cd.class_list().remove_1("visible");
            }
        }
        let fade_s = state.sleep.fade_out_secs.min(300);
        set_range_value(&doc, "sl-fade", fade_s as i64);
        set_text(&doc, "val-fade", &format!("{fade_s}s"));
        set_slider_fill(&doc, "sl-fade", (fade_s as f64 / 300.0) * 100.0);

        if let Some(btn) = doc.get_element_by_id("btn-sleep-now") {
            if telem.is_sleeping {
                btn.set_class_name("sleep-now-btn wake");
                btn.set_inner_html(&format!("{}<span>Wake</span>", icons::SUN));
            } else {
                btn.set_class_name("sleep-now-btn");
                btn.set_inner_html(&format!("{}<span>Sleep Now</span>", icons::MOON));
            }
        }

        // Daily Schedule
        if let Some(sw) = doc.get_element_by_id("btn-sched-toggle") {
            toggle_class(&sw, "on", state.sleep.schedule.enabled);
        }
        set_input_value_if_unfocused(
            &doc,
            "in-sched-on",
            &format_hhmm(state.sleep.schedule.on_minute),
        );
        set_input_value_if_unfocused(
            &doc,
            "in-sched-off",
            &format_hhmm(state.sleep.schedule.off_minute),
        );

        // Presets (8 slots)
        if let Some(btn) = doc.get_element_by_id("btn-preset-save-mode") {
            toggle_class(&btn, "armed", self.model.preset_save_mode);
        }
        let presets = active_dev.presets();
        for (i, slot) in presets.iter().enumerate() {
            if let Some(el) = doc.get_element_by_id(&format!("preset-{i}")) {
                let is_active = state.active_preset == Some(i as u8);
                toggle_class(&el, "active", is_active);
                toggle_class(&el, "save-armed", self.model.preset_save_mode);
                if let Some(dot) = doc.get_element_by_id(&format!("preset-dot-{i}")) {
                    toggle_class(&dot, "empty", !slot.occupied);
                    if slot.occupied {
                        let _ = dot.set_attribute(
                            "style",
                            &format!("background:{};", preset_preview_css(slot)),
                        );
                    } else {
                        let _ = dot.remove_attribute("style");
                    }
                }
            }
        }

        // Device row: power cap, telemetry pills, rename
        let cap_ma = state.power_limit_ma.clamp(50, 720);
        set_range_value(&doc, "sl-power-cap", cap_ma as i64);
        set_text(&doc, "val-power-cap", &format!("{cap_ma}mA"));
        set_slider_fill(&doc, "sl-power-cap", ((cap_ma - 50) as f64 / 670.0) * 100.0);

        set_text(
            &doc,
            "pill-mv",
            &format!("{:.2}V", telem.battery_mv as f64 / 1000.0),
        );
        set_text(
            &doc,
            "pill-runtime",
            &format_runtime(telem.estimated_runtime_mins, telem.is_sleeping),
        );
        set_text(&doc, "pill-draw", &format!("{}mA", telem.estimated_ma));

        if let Some(chg_btn) = doc.get_element_by_id("btn-sim-charge") {
            let is_sim = transport == TransportKind::Sim;
            let _ = chg_btn.set_attribute(
                "style",
                if is_sim { "" } else { "display:none;" },
            );
            toggle_class(&chg_btn, "active", telem.charging);
        }

        let dev_name = state.name.as_str().to_string();
        if self.last_rename_dev_id != self.model.active_id || self.last_rename_value != dev_name {
            set_input_value_if_unfocused(&doc, "in-rename", &dev_name);
            self.last_rename_dev_id = self.model.active_id.clone();
            self.last_rename_value = dev_name;
        }
    }

    /// Single 60fps animation frame step.
    pub fn on_animation_frame(&mut self, ts_ms: f64) {
        let dt = (ts_ms - self.last_frame_ms).clamp(0.0, 120.0);
        self.last_frame_ms = ts_ms;

        self.model.tick(dt);

        let frame = self.model.active_device().render_frame(ts_ms);
        let is_sleeping = self.model.active_telemetry().is_sleeping;
        let dpr = self.window.device_pixel_ratio().clamp(1.0, 3.0);
        let glow = render_bulb_canvas(
            &self.bulb_canvas,
            &frame,
            self.model.pcb_overlay_alpha,
            is_sleeping,
            dpr,
        );

        // Update CSS ambient glow variables smoothly (~15 Hz is imperceptible and saves style recalcs)
        if ts_ms - self.last_glow_update_ms > 66.0 {
            self.last_glow_update_ms = ts_ms;
            if let Some(root_el) = self.document.document_element() {
                if let Ok(html_el) = root_el.dyn_into::<HtmlElement>() {
                    let st = html_el.style();
                    let _ = st.set_property("--glow-r", &glow.r.to_string());
                    let _ = st.set_property("--glow-g", &glow.g.to_string());
                    let _ = st.set_property("--glow-b", &glow.b.to_string());
                    let _ = st.set_property(
                        "--glow-a",
                        &format!("{:.3}", 0.08 + glow.intensity * 0.42),
                    );
                }
            }
        }

        // Refresh periodic numeric telemetry (countdowns, battery drain) ~2 Hz
        if ts_ms - self.last_sync_ms > 500.0 {
            self.last_sync_ms = ts_ms;
            self.sync_ui();
        }

        // Auto-hide toast when expired
        if self.toast_until_ms > 0.0 && ts_ms >= self.toast_until_ms {
            self.toast_until_ms = 0.0;
            if let Some(el) = self.document.get_element_by_id("toast") {
                let _ = el.class_list().remove_1("show");
            }
        }
    }
}

/// Build the complete semantic minimal-text HTML skeleton once at startup.
fn build_shell_html(ble_supported: bool) -> String {
    let ble_badge = if ble_supported {
        ""
    } else {
        r#"<span class="micro-badge">×</span>"#
    };

    // 12 festive swatch dots for Color tab
    let mut swatches_html = String::new();
    for (i, sw) in PALETTE_SWATCHES.iter().enumerate() {
        swatches_html.push_str(&format!(
            r#"<button type="button" id="swatch-{i}" class="swatch-dot" data-swatch-idx="{i}" style="background:{};" aria-label="Swatch {}"></button>"#,
            rgbw_to_css(*sw),
            i + 1
        ));
    }

    // 2×4 animated pattern tiles
    let mut patterns_html = String::new();
    for pat in ANIMATED_PATTERNS {
        let icon = match pat {
            BuiltinPattern::Fire => icons::PAT_FIRE,
            BuiltinPattern::Candle => icons::PAT_CANDLE,
            BuiltinPattern::Breathe => icons::PAT_BREATHE,
            BuiltinPattern::Twinkle => icons::PAT_TWINKLE,
            BuiltinPattern::Rainbow => icons::PAT_RAINBOW,
            BuiltinPattern::Aurora => icons::PAT_AURORA,
            BuiltinPattern::Christmas => icons::PAT_CHRISTMAS,
            BuiltinPattern::Snowfall => icons::PAT_SNOWFALL,
            BuiltinPattern::Solid => icons::SUN,
        };
        patterns_html.push_str(&format!(
            r#"<button type="button" id="pat-{}" class="pat-tile" data-pat="{}" style="--pat-grad:{};">{icon}<span>{}</span><div class="pat-pill-bar"></div></button>"#,
            pat.slug(),
            pat.slug(),
            pattern_tile_gradient(pat),
            pattern_label(pat)
        ));
    }

    // Mini festive swatches for sequence stop color editor (all 12 + custom color wheel)
    let mut seq_palette_html = String::new();
    for (i, sw) in PALETTE_SWATCHES.iter().enumerate() {
        seq_palette_html.push_str(&format!(
            r#"<button type="button" class="swatch-dot mini" data-seq-swatch="{i}" style="background:{};" aria-label="Stop color {}"></button>"#,
            rgbw_to_css(*sw),
            i + 1
        ));
    }
    seq_palette_html.push_str(
        r##"<label class="native-color-dot" title="Custom color"><input id="seq-color-in" type="color" class="hidden-color-input" value="#ff1810"/></label>"##,
    );

    // Transition pills
    let mut tr_html = String::new();
    for (tr, label, ico) in TRANSITIONS {
        tr_html.push_str(&format!(
            r#"<button type="button" id="tr-{}" class="mode-pill" data-tr="{}">{ico}<span>{label}</span></button>"#,
            tr.slug(),
            tr.slug()
        ));
    }

    // Physical 3×3 LED grid matching PCB layout (LED1 LED6 LED7 / LED2 LED5 LED8 / LED3 LED4 LED9)
    let mut paint_cells_html = String::new();
    for y in 0..GRID_HEIGHT as u8 {
        for x in 0..GRID_WIDTH as u8 {
            if let Some(idx) = xy_to_index(x, y) {
                let des = index_to_designator(idx).unwrap_or("LED?");
                let short = des.strip_prefix("LED").unwrap_or(des);
                paint_cells_html.push_str(&format!(
                    r#"<div id="paint-cell-{idx}" class="paint-cell" data-led-idx="{idx}" title="{des}">{short}</div>"#
                ));
            }
        }
    }

    // Brush palette for 3×3 Paint (all 12 swatches + custom + eraser = exact 2×7 grid)
    let mut brush_html = String::new();
    for (i, sw) in PALETTE_SWATCHES.iter().enumerate() {
        brush_html.push_str(&format!(
            r#"<button type="button" id="brush-{i}" class="swatch-dot mini" data-brush-idx="{i}" style="background:{};" aria-label="Brush {}"></button>"#,
            rgbw_to_css(*sw),
            i + 1
        ));
    }
    brush_html.push_str(
        r##"<label class="native-color-dot" title="Custom brush"><input id="brush-custom-in" type="color" class="hidden-color-input" value="#ff1810"/></label>"##,
    );
    brush_html.push_str(
        r#"<button type="button" id="brush-eraser" class="swatch-dot mini eraser" data-brush-eraser="1" title="Off / Erase" aria-label="Erase"></button>"#,
    );

    // Paint motion pills
    let mut pm_html = String::new();
    for (m, label, ico) in PAINT_MOTIONS {
        pm_html.push_str(&format!(
            r#"<button type="button" id="pm-{}" class="mode-pill" data-pm="{}">{ico}<span>{label}</span></button>"#,
            m.slug(),
            m.slug()
        ));
    }

    // Kelvin quick chips
    let mut kelvin_chips_html = String::new();
    for (k, label) in KELVIN_PRESETS {
        kelvin_chips_html.push_str(&format!(
            r#"<button type="button" id="kchip-{k}" class="chip-btn" data-kelvin="{k}">{label}</button>"#
        ));
    }

    // Sleep timer chips
    let mut timer_html = String::new();
    for (mins, label) in TIMER_PRESETS {
        timer_html.push_str(&format!(
            r#"<button type="button" id="timer-{mins}" class="chip-btn" data-timer="{mins}">{label}</button>"#
        ));
    }

    // 8 preset slots
    let mut presets_html = String::new();
    for i in 0..PRESET_COUNT {
        presets_html.push_str(&format!(
            r#"<button type="button" id="preset-{i}" class="preset-slot" data-preset="{i}" title="Preset {}"><span id="preset-dot-{i}" class="preset-dot"></span><span>{}</span></button>"#,
            i + 1,
            i + 1
        ));
    }

    format!(
        r##"
<main class="shell">
  <header class="topbar">
    <div class="topbar-left">
      <button type="button" id="btn-device" class="device-pill" aria-label="Select bulb">
        <span id="active-dev-dot" class="transport-dot sim"></span>
        <span id="active-dev-name" class="device-name">Porch Left</span>
        <span class="chevron-ico">{chevron}</span>
      </button>
      <button type="button" id="btn-ble" class="icon-btn" title="Bluetooth" aria-label="Connect Bluetooth">
        {ble}{ble_badge}
      </button>
      <button type="button" id="btn-ws" class="icon-btn" title="Sim Server WS" aria-label="Connect Sim Server">
        {ws}
      </button>
    </div>
    <div class="topbar-right">
      <button type="button" id="btn-batt" class="batt-pill" title="Battery" aria-label="Battery"></button>
      <button type="button" id="btn-console" class="icon-btn" title="Console" aria-label="Toggle Console">
        {term}
      </button>
      <button type="button" id="btn-power" class="power-btn on" title="Power" aria-label="Power">
        {power}
      </button>
    </div>
    <div id="device-menu" class="device-menu"></div>
  </header>

  <section id="console-drawer" class="console-drawer">
    <pre id="console-log" class="console-log"></pre>
    <form id="console-form" class="console-form">
      <span class="console-prompt">&gt;_</span>
      <input id="console-input" class="console-input" type="text" autocomplete="off" spellcheck="false" placeholder="pattern fire speed=170" />
      <button type="submit" class="console-send">Run</button>
    </form>
    <div id="console-hex" class="console-hex"></div>
  </section>

  <section class="hero-card">
    <div id="hero-wrap" class="hero-canvas-wrap" title="Tap for 3×3 LED view">
      <canvas id="bulb-canvas"></canvas>
      <div id="hero-badge" class="hero-badge"></div>
      <button type="button" id="btn-pcb-toggle" class="grid-toggle-btn" title="3×3 LEDs" aria-label="Toggle 3×3 LED view">
        {grid}
      </button>
    </div>
    <div class="slider-row">
      <span class="slider-ico">{sun}</span>
      <input id="sl-bri" class="tactile-range" type="range" min="0" max="255" value="215" aria-label="Brightness" />
      <span id="val-bri" class="num-pill">84%</span>
    </div>
  </section>

  <nav class="seg-bar" aria-label="Mode">
    <button type="button" id="tab-btn-color" class="seg-btn active" data-tab="color">{droplet}<span>Color</span></button>
    <button type="button" id="tab-btn-patterns" class="seg-btn" data-tab="patterns">{sparkles}<span>Patterns</span></button>
    <button type="button" id="tab-btn-build" class="seg-btn" data-tab="build">{wand}<span>Build</span></button>
    <button type="button" id="tab-btn-sleep" class="seg-btn" data-tab="sleep">{moon}<span>Sleep</span></button>
  </nav>

  <section class="panel">
    <!-- TAB 1: COLOR -->
    <div id="pane-color" class="tab-pane active">
      <div class="sub-seg">
        <button type="button" id="sub-btn-color" class="sub-seg-btn" data-csub="color">{droplet}<span>Color</span></button>
        <button type="button" id="sub-btn-white" class="sub-seg-btn active" data-csub="white">{kelvin}<span>White</span></button>
      </div>

      <div id="sub-pane-color" class="sub-pane">
        <div class="wheel-wrap">
          <canvas id="wheel-canvas" width="196" height="196"></canvas>
        </div>
        <div class="slider-row">
          <span class="slider-ico">H</span>
          <input id="sl-hue" class="tactile-range hue-range" type="range" min="0" max="359" value="22" aria-label="Hue" />
          <span id="val-hue" class="num-pill">22°</span>
        </div>
        <div class="slider-row">
          <span class="slider-ico">S</span>
          <input id="sl-sat" class="tactile-range sat-range" type="range" min="0" max="255" value="220" aria-label="Saturation" />
          <span id="val-sat" class="num-pill">86%</span>
        </div>
        <div class="slider-row">
          <span class="slider-ico">W</span>
          <input id="sl-white" class="tactile-range white-range" type="range" min="0" max="255" value="0" aria-label="White mix" />
          <span id="val-white" class="num-pill">0%</span>
        </div>
      </div>

      <div id="sub-pane-white" class="sub-pane active">
        <div id="kelvin-chips" class="kelvin-chips">{kelvin_chips_html}</div>
        <div class="slider-row">
          <span class="slider-ico">{kelvin}</span>
          <input id="sl-kelvin" class="tactile-range kelvin-range" type="range" min="1800" max="6500" step="50" value="2800" aria-label="Color temperature" />
          <span id="val-kelvin" class="num-pill">2800K</span>
        </div>
        <div class="slider-row">
          <span class="slider-ico">W</span>
          <input id="sl-kelvin-white" class="tactile-range white-range" type="range" min="0" max="255" value="255" aria-label="White channel" />
          <span id="val-kelvin-white" class="num-pill">100%</span>
        </div>
      </div>

      <div class="soft-sep"></div>
      <div id="swatch-grid" class="swatch-grid">{swatches_html}</div>
    </div>

    <!-- TAB 2: PATTERNS -->
    <div id="pane-patterns" class="tab-pane">
      <div id="pattern-grid" class="pattern-grid">{patterns_html}</div>
      <div class="slider-row">
        <span class="slider-ico">{zap}</span>
        <input id="sl-pat-speed" class="tactile-range" type="range" min="0" max="255" value="145" aria-label="Speed" />
        <span id="val-pat-speed" class="num-pill">57%</span>
      </div>
      <div class="slider-row">
        <span class="slider-ico">{intensity}</span>
        <input id="sl-pat-intensity" class="tactile-range" type="range" min="0" max="255" value="205" aria-label="Intensity" />
        <span id="val-pat-intensity" class="num-pill">80%</span>
      </div>
      <div class="color-pair-row">
        <label class="color-picker-chip">
          <span>Primary</span>
          <span id="pat-c1-dot" class="color-chip-preview"></span>
          <input id="pat-c1-in" type="color" class="hidden-color-input" value="#ff4800" />
        </label>
        <label class="color-picker-chip">
          <span>Accent</span>
          <span id="pat-c2-dot" class="color-chip-preview"></span>
          <input id="pat-c2-in" type="color" class="hidden-color-input" value="#ffc81e" />
        </label>
      </div>
    </div>

    <!-- TAB 3: BUILD -->
    <div id="pane-build" class="tab-pane">
      <div class="sub-seg">
        <button type="button" id="sub-btn-seq" class="sub-seg-btn active" data-sub="seq">{stops}<span>Sequence</span></button>
        <button type="button" id="sub-btn-paint" class="sub-seg-btn" data-sub="paint">{grid}<span>3×3 Paint</span></button>
      </div>

      <div id="sub-pane-seq" class="sub-pane active">
        <div id="seq-stops-row" class="stops-row"></div>
        <div id="seq-palette-row" class="mini-palette-row">{seq_palette_html}</div>
        <div id="seq-tr-row" class="pill-row">{tr_html}</div>
        <div class="slider-row">
          <span class="slider-ico">{clock}</span>
          <input id="sl-seq-dur" class="tactile-range" type="range" min="2" max="100" value="16" aria-label="Step duration" />
          <span id="val-seq-dur" class="num-pill">1.6s</span>
        </div>
        <div class="slider-row">
          <span class="slider-ico">{zap}</span>
          <input id="sl-seq-speed" class="tactile-range" type="range" min="0" max="255" value="128" aria-label="Sequence speed" />
          <span id="val-seq-speed" class="num-pill">50%</span>
        </div>
      </div>

      <div id="sub-pane-paint" class="sub-pane">
        <div class="paint-stage">
          <div id="paint-grid" class="paint-grid">{paint_cells_html}</div>
          <div class="paint-actions-col">
            <button type="button" id="btn-paint-fill" class="tool-btn" title="Fill all" aria-label="Fill all">{fill}</button>
            <button type="button" id="btn-paint-clear" class="tool-btn" title="Clear all" aria-label="Clear all">{trash}</button>
          </div>
        </div>
        <div id="brush-bar" class="mini-palette-row">{brush_html}</div>
        <div id="paint-motion-row" class="pill-row">{pm_html}</div>
        <div class="slider-row">
          <span class="slider-ico">{zap}</span>
          <input id="sl-paint-speed" class="tactile-range" type="range" min="0" max="255" value="128" aria-label="Motion speed" />
          <span id="val-paint-speed" class="num-pill">50%</span>
        </div>
      </div>
    </div>

    <!-- TAB 4: SLEEP & DEVICE -->
    <div id="pane-sleep" class="tab-pane">
      <div class="section-block">
        <div class="section-head">
          <span class="section-ico-label">{moon}<span>Timer</span></span>
          <span id="sleep-countdown" class="countdown-pill"></span>
        </div>
        <div id="timer-chips" class="timer-chips">{timer_html}</div>
        <div class="slider-row">
          <span class="slider-ico">{fade}</span>
          <input id="sl-fade" class="tactile-range" type="range" min="0" max="300" step="5" value="30" aria-label="Fade out seconds" />
          <span id="val-fade" class="num-pill">30s</span>
        </div>
        <div class="sleep-action-row">
          <button type="button" id="btn-sleep-now" class="sleep-now-btn">{moon}<span>Sleep Now</span></button>
        </div>
      </div>

      <div class="section-block">
        <div class="sched-row">
          <button type="button" id="btn-sched-toggle" class="toggle-switch" title="Daily schedule" aria-label="Daily schedule"></button>
          <div class="time-pair">
            <label class="time-chip">{sun}<input id="in-sched-on" class="time-input" type="time" value="17:00" aria-label="Auto on time" /></label>
            <span class="time-arrow">→</span>
            <label class="time-chip">{moon}<input id="in-sched-off" class="time-input" type="time" value="23:00" aria-label="Auto off time" /></label>
          </div>
        </div>
      </div>

      <div class="section-block">
        <div class="section-head">
          <span class="section-ico-label">{star}<span>Presets</span></span>
          <button type="button" id="btn-preset-save-mode" class="save-mode-btn" title="Save current look to a slot">{save}<span>Save</span></button>
        </div>
        <div id="presets-row" class="presets-row">{presets_html}</div>
      </div>

      <div class="section-block">
        <div class="device-ctrl-row">
          <button type="button" id="btn-identify" class="tool-btn" title="Identify flash" aria-label="Identify bulb">{flash}</button>
          <div class="slider-row" style="flex:1;">
            <span class="slider-ico">{zap}</span>
            <input id="sl-power-cap" class="tactile-range" type="range" min="50" max="720" step="10" value="450" aria-label="Power limit mA" />
            <span id="val-power-cap" class="num-pill">450mA</span>
          </div>
        </div>
        <div class="telemetry-pills">
          <span id="pill-mv" class="stat-pill">4.05V</span>
          <span id="pill-runtime" class="stat-pill">~24h</span>
          <span id="pill-draw" class="stat-pill">165mA</span>
          <button type="button" id="btn-sim-charge" class="stat-pill" title="Toggle simulated USB-C charging">{zap}<span>USB</span></button>
        </div>
        <div class="rename-row">
          <input id="in-rename" class="rename-input" type="text" maxlength="24" placeholder="Bulb name" aria-label="Bulb name" />
          <button type="button" id="btn-rename-save" class="rename-save-btn" title="Save name" aria-label="Save name">{check}</button>
        </div>
      </div>
    </div>
  </section>

  <div id="toast" class="toast"></div>
</main>
"##,
        chevron = icons::CHEVRON_DOWN,
        ble = icons::BLUETOOTH,
        ws = icons::WS_LINK,
        term = icons::TERMINAL,
        power = icons::POWER,
        grid = icons::GRID_3X3,
        sun = icons::SUN,
        droplet = icons::DROPLET,
        sparkles = icons::SPARKLES,
        wand = icons::WAND,
        moon = icons::MOON,
        kelvin = icons::THERMOMETER_K,
        zap = icons::ZAP,
        intensity = icons::INTENSITY,
        stops = icons::STOPS,
        clock = icons::CLOCK,
        fill = icons::FILL_ALL,
        trash = icons::TRASH,
        fade = icons::FADE,
        star = icons::STAR,
        save = icons::SAVE,
        flash = icons::BULB_FLASH,
        check = icons::CHECK,
    )
}

/// Wire all persistent DOM event listeners cleanly using delegation where lists mutate.
fn wire_events(app: &Rc<RefCell<AppController>>) -> Result<(), JsValue> {
    let doc = app.borrow().document.clone();

    // Top bar: Device selector toggle
    on_event(app, &doc, "btn-device", "click", |ctrl, _ev| {
        ctrl.model.device_menu_open = !ctrl.model.device_menu_open;
        ctrl.sync_ui();
    })?;

    // Delegated clicks inside device dropdown
    on_event(app, &doc, "device-menu", "click", |ctrl, ev| {
        let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
            return;
        };
        if let Ok(Some(disc)) = target.closest("[data-dev-disc]") {
            if let Some(id) = disc.get_attribute("data-dev-disc") {
                bridge::disconnect_ble(&id);
                ctrl.model.on_ble_disconnected(&id);
                ctrl.show_toast("Disconnected");
                ctrl.sync_ui();
                return;
            }
        }
        if let Ok(Some(item)) = target.closest("[data-dev-id]") {
            if let Some(id) = item.get_attribute("data-dev-id") {
                ctrl.model.select_device(&id);
                ctrl.sync_ui();
            }
        }
    })?;

    // Close device menu when tapping outside
    {
        let app_c = Rc::clone(app);
        let cb = Closure::<dyn FnMut(Event)>::new(move |ev: Event| {
            let mut ctrl = app_c.borrow_mut();
            if !ctrl.model.device_menu_open {
                return;
            }
            if let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) {
                let in_menu = target.closest("#device-menu").ok().flatten().is_some();
                let in_btn = target.closest("#btn-device").ok().flatten().is_some();
                if !in_menu && !in_btn {
                    ctrl.model.device_menu_open = false;
                    ctrl.sync_ui();
                }
            }
        });
        doc.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        app.borrow_mut()._closures.push(cb.into_js_value());
    }

    // BLE Connect button
    on_event(app, &doc, "btn-ble", "click", |ctrl, _ev| {
        if !ctrl.model.ble_supported {
            ctrl.show_toast("Web Bluetooth unavailable");
            return;
        }
        bridge::connect_ble(
            SERVICE_UUID,
            CHAR_COMMAND_UUID,
            CHAR_STATE_UUID,
            CHAR_TELEMETRY_UUID,
            CHAR_FRAME_UUID,
        );
    })?;

    // WebSocket Sim-Server button
    on_event(app, &doc, "btn-ws", "click", |ctrl, _ev| {
        if matches!(ctrl.model.ws_status, WsStatus::Connected | WsStatus::Connecting) {
            bridge::disconnect_ws();
        } else {
            let url = ctrl.model.ws_url.clone();
            bridge::connect_ws(&url);
        }
    })?;

    // Battery pill -> jump to Sleep & Device tab
    on_event(app, &doc, "btn-batt", "click", |ctrl, _ev| {
        ctrl.model.active_tab = ActiveTab::Sleep;
        ctrl.sync_ui();
    })?;

    // Console toggle
    on_event(app, &doc, "btn-console", "click", |ctrl, _ev| {
        ctrl.model.console_open = !ctrl.model.console_open;
        ctrl.sync_ui();
        if ctrl.model.console_open {
            if let Ok(input) = get_el::<HtmlInputElement>(&ctrl.document, "console-input") {
                let _ = input.focus();
            }
        }
    })?;

    // Console form submit
    on_event(app, &doc, "console-form", "submit", |ctrl, ev| {
        ev.prevent_default();
        if let Ok(input) = get_el::<HtmlInputElement>(&ctrl.document, "console-input") {
            let line = input.value();
            if !line.trim().is_empty() {
                let _ = ctrl.run_text_cmd(&line);
                input.set_value("");
            }
        }
    })?;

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
        if let Ok(input) = get_el::<HtmlInputElement>(&ctrl.document, "console-input") {
            input.set_value(&text);
        }
    })?;

    // Power button (wakes if sleeping, else toggles power)
    on_event(app, &doc, "btn-power", "click", |ctrl, _ev| {
        let sleeping = ctrl.model.active_telemetry().is_sleeping;
        let cmd = if sleeping {
            Command::Wake
        } else {
            Command::SetPower {
                on: !ctrl.model.active_state().power,
            }
        };
        ctrl.send_command(cmd);
        ctrl.sync_ui();
    })?;

    // Hero bulb tap + corner 3×3 button toggle PCB overlay; clicking sleep badge jumps to Sleep tab
    on_event(app, &doc, "hero-badge", "click", |ctrl, ev| {
        ev.stop_propagation();
        ctrl.model.active_tab = ActiveTab::Sleep;
        ctrl.sync_ui();
    })?;
    on_event(app, &doc, "hero-wrap", "click", |ctrl, _ev| {
        ctrl.model.show_pcb_overlay = !ctrl.model.show_pcb_overlay;
        ctrl.sync_ui();
    })?;

    // Brightness slider
    on_event(app, &doc, "sl-bri", "input", |ctrl, ev| {
        if let Some(v) = input_u8(&ev) {
            ctrl.send_command(Command::SetBrightness { brightness: v });
            ctrl.sync_ui();
        }
    })?;

    // 4-Tab Segmented Bar
    for (btn_id, tab) in [
        ("tab-btn-color", ActiveTab::Color),
        ("tab-btn-patterns", ActiveTab::Patterns),
        ("tab-btn-build", ActiveTab::Build),
        ("tab-btn-sleep", ActiveTab::Sleep),
    ] {
        on_event(app, &doc, btn_id, "click", move |ctrl, _ev| {
            ctrl.model.active_tab = tab;
            ctrl.sync_ui();
        })?;
    }

    // Color vs White sub-mode switcher
    on_event(app, &doc, "sub-btn-color", "click", |ctrl, _ev| {
        ctrl.model.color_sub_mode = ColorSubMode::Color;
        let color = ctrl.model.current_color_mode_rgbw();
        ctrl.send_command(Command::SetSolidColor { color });
        ctrl.sync_ui();
    })?;
    on_event(app, &doc, "sub-btn-white", "click", |ctrl, _ev| {
        ctrl.model.color_sub_mode = ColorSubMode::White;
        let color = ctrl.model.current_white_mode_rgbw();
        ctrl.send_command(Command::SetSolidColor { color });
        ctrl.sync_ui();
    })?;

    // Color Wheel Pointer Dragging (pure Hue + Saturation only, never modifies W!)
    on_event(app, &doc, "wheel-canvas", "pointerdown", |ctrl, ev| {
        if let Ok(pev) = ev.dyn_into::<PointerEvent>() {
            let _ = ctrl.wheel_canvas.set_pointer_capture(pev.pointer_id());
            ctrl.wheel_dragging = true;
            pick_wheel_at(ctrl, pev.client_x() as f64, pev.client_y() as f64);
        }
    })?;
    on_event(app, &doc, "wheel-canvas", "pointermove", |ctrl, ev| {
        if !ctrl.wheel_dragging {
            return;
        }
        if let Ok(pev) = ev.dyn_into::<PointerEvent>() {
            pick_wheel_at(ctrl, pev.client_x() as f64, pev.client_y() as f64);
        }
    })?;
    on_event(app, &doc, "wheel-canvas", "pointerup", |ctrl, _ev| {
        ctrl.wheel_dragging = false;
    })?;
    on_event(app, &doc, "wheel-canvas", "pointercancel", |ctrl, _ev| {
        ctrl.wheel_dragging = false;
    })?;

    // Color sub-mode sliders: Hue, Saturation, and independent White Mix (W)
    on_event(app, &doc, "sl-hue", "input", |ctrl, ev| {
        if let Some(h) = input_u16(&ev) {
            ctrl.model.color_sub_mode = ColorSubMode::Color;
            ctrl.model.wheel_hue = h % 360;
            let color = ctrl.model.current_color_mode_rgbw();
            ctrl.send_command(Command::SetSolidColor { color });
            ctrl.sync_ui();
        }
    })?;
    on_event(app, &doc, "sl-sat", "input", |ctrl, ev| {
        if let Some(s) = input_u8(&ev) {
            ctrl.model.color_sub_mode = ColorSubMode::Color;
            ctrl.model.wheel_sat = s;
            let color = ctrl.model.current_color_mode_rgbw();
            ctrl.send_command(Command::SetSolidColor { color });
            ctrl.sync_ui();
        }
    })?;
    on_event(app, &doc, "sl-white", "input", |ctrl, ev| {
        if let Some(w) = input_u8(&ev) {
            ctrl.model.color_sub_mode = ColorSubMode::Color;
            ctrl.model.white_ch = w;
            let color = ctrl.model.current_color_mode_rgbw();
            ctrl.send_command(Command::SetSolidColor { color });
            ctrl.sync_ui();
        }
    })?;

    // White sub-mode controls: Kelvin quick chips, Kelvin slider, and White die level
    on_event(app, &doc, "kelvin-chips", "click", |ctrl, ev| {
        let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
            return;
        };
        if let Some(ks) = target.get_attribute("data-kelvin") {
            if let Ok(k) = ks.parse::<u16>() {
                ctrl.model.color_sub_mode = ColorSubMode::White;
                ctrl.model.kelvin = k.clamp(1800, 6500);
                let c = Rgbw::from_kelvin(ctrl.model.kelvin);
                ctrl.model.kelvin_white_ch = c.w;
                ctrl.send_command(Command::SetSolidColor { color: c });
                ctrl.sync_ui();
            }
        }
    })?;
    on_event(app, &doc, "sl-kelvin", "input", |ctrl, ev| {
        if let Some(k) = input_u16(&ev) {
            ctrl.model.color_sub_mode = ColorSubMode::White;
            ctrl.model.kelvin = k.clamp(1800, 6500);
            let color = Rgbw::from_kelvin(ctrl.model.kelvin);
            ctrl.model.kelvin_white_ch = color.w;
            ctrl.send_command(Command::SetSolidColor { color });
            ctrl.sync_ui();
        }
    })?;
    on_event(app, &doc, "sl-kelvin-white", "input", |ctrl, ev| {
        if let Some(w) = input_u8(&ev) {
            ctrl.model.color_sub_mode = ColorSubMode::White;
            ctrl.model.kelvin_white_ch = w;
            let color = ctrl.model.current_white_mode_rgbw();
            ctrl.send_command(Command::SetSolidColor { color });
            ctrl.sync_ui();
        }
    })?;

    // 12 Curated Festive Swatch Dots (delegated)
    on_event(app, &doc, "swatch-grid", "click", |ctrl, ev| {
        let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
            return;
        };
        if let Some(idx_s) = target.get_attribute("data-swatch-idx") {
            if let Ok(idx) = idx_s.parse::<usize>() {
                if let Some(&color) = PALETTE_SWATCHES.get(idx) {
                    ctrl.model.sync_color_from_solid(color);
                    if idx < 3 {
                        ctrl.model.color_sub_mode = ColorSubMode::White;
                        ctrl.model.kelvin = match idx {
                            0 => 2400,
                            1 => 3000,
                            _ => 6000,
                        };
                        ctrl.model.kelvin_white_ch = color.w;
                    } else {
                        ctrl.model.color_sub_mode = ColorSubMode::Color;
                    }
                    ctrl.send_command(Command::SetSolidColor { color });
                    ctrl.sync_ui();
                }
            }
        }
    })?;

    // Tab 2: Patterns Grid (delegated)
    on_event(app, &doc, "pattern-grid", "click", |ctrl, ev| {
        let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
            return;
        };
        if let Ok(Some(tile)) = target.closest("[data-pat]") {
            if let Some(slug) = tile.get_attribute("data-pat") {
                if let Some(pat) = BuiltinPattern::from_slug(&slug) {
                    let params = ctrl.model.active_pattern_params(pat);
                    ctrl.send_command(Command::SetBuiltinPattern {
                        pattern: pat,
                        params,
                    });
                    ctrl.sync_ui();
                }
            }
        }
    })?;

    // Pattern Speed / Intensity / Primary / Secondary
    on_event(app, &doc, "sl-pat-speed", "input", |ctrl, ev| {
        if let Some(v) = input_u8(&ev) {
            let (pat, mut params) = current_or_default_pattern(ctrl);
            params.speed = v;
            ctrl.send_command(Command::SetBuiltinPattern {
                pattern: pat,
                params,
            });
            ctrl.sync_ui();
        }
    })?;
    on_event(app, &doc, "sl-pat-intensity", "input", |ctrl, ev| {
        if let Some(v) = input_u8(&ev) {
            let (pat, mut params) = current_or_default_pattern(ctrl);
            params.intensity = v;
            ctrl.send_command(Command::SetBuiltinPattern {
                pattern: pat,
                params,
            });
            ctrl.sync_ui();
        }
    })?;
    on_event(app, &doc, "pat-c1-in", "input", |ctrl, ev| {
        if let Some(c) = input_hex_color(&ev) {
            let (pat, mut params) = current_or_default_pattern(ctrl);
            params.primary = c;
            ctrl.send_command(Command::SetBuiltinPattern {
                pattern: pat,
                params,
            });
            ctrl.sync_ui();
        }
    })?;
    on_event(app, &doc, "pat-c2-in", "input", |ctrl, ev| {
        if let Some(c) = input_hex_color(&ev) {
            let (pat, mut params) = current_or_default_pattern(ctrl);
            params.secondary = c;
            ctrl.send_command(Command::SetBuiltinPattern {
                pattern: pat,
                params,
            });
            ctrl.sync_ui();
        }
    })?;

    // Tab 3: Build Sub-Mode Switcher
    on_event(app, &doc, "sub-btn-seq", "click", |ctrl, _ev| {
        ctrl.model.build_sub_mode = BuildSubMode::Sequence;
        let custom = ctrl.model.current_sequence_pattern();
        ctrl.send_command(Command::SetCustomPattern { custom });
        ctrl.sync_ui();
    })?;
    on_event(app, &doc, "sub-btn-paint", "click", |ctrl, _ev| {
        ctrl.model.build_sub_mode = BuildSubMode::Paint3x3;
        let custom = ctrl.model.current_paint_pattern();
        ctrl.send_command(Command::SetCustomPattern { custom });
        ctrl.sync_ui();
    })?;

    // Sequence Stops Row (delegated: select, delete, add)
    on_event(app, &doc, "seq-stops-row", "click", |ctrl, ev| {
        let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
            return;
        };
        if let Ok(Some(del)) = target.closest("[data-stop-del]") {
            if let Some(idx_s) = del.get_attribute("data-stop-del") {
                if let Ok(idx) = idx_s.parse::<usize>() {
                    let count = ctrl.model.seq_len as usize;
                    if count > 1 && idx < count {
                        for i in idx..(count - 1) {
                            ctrl.model.seq_stops[i] = ctrl.model.seq_stops[i + 1];
                        }
                        ctrl.model.seq_len -= 1;
                        if ctrl.model.seq_selected >= ctrl.model.seq_len as usize {
                            ctrl.model.seq_selected = (ctrl.model.seq_len as usize) - 1;
                        }
                        let custom = ctrl.model.current_sequence_pattern();
                        ctrl.send_command(Command::SetCustomPattern { custom });
                        ctrl.sync_ui();
                    }
                }
            }
            return;
        }
        if target.closest("[data-stop-add]").ok().flatten().is_some() {
            let count = ctrl.model.seq_len as usize;
            if count < MAX_CUSTOM_STOPS {
                let next_color = PALETTE_SWATCHES[(count + 3) % PALETTE_SWATCHES.len()];
                let dur = ctrl.model.seq_stops[count.saturating_sub(1)].duration_ds;
                ctrl.model.seq_stops[count] = CustomStop {
                    color: next_color,
                    duration_ds: dur,
                };
                ctrl.model.seq_len += 1;
                ctrl.model.seq_selected = count;
                let custom = ctrl.model.current_sequence_pattern();
                ctrl.send_command(Command::SetCustomPattern { custom });
                ctrl.sync_ui();
            }
            return;
        }
        if let Ok(Some(chip)) = target.closest("[data-stop-idx]") {
            if let Some(idx_s) = chip.get_attribute("data-stop-idx") {
                if let Ok(idx) = idx_s.parse::<usize>() {
                    if idx < ctrl.model.seq_len as usize {
                        ctrl.model.seq_selected = idx;
                        ctrl.sync_ui();
                    }
                }
            }
        }
    })?;

    // Sequence stop swatch palette & custom color picker
    on_event(app, &doc, "seq-palette-row", "click", |ctrl, ev| {
        let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
            return;
        };
        if let Some(idx_s) = target.get_attribute("data-seq-swatch") {
            if let Ok(idx) = idx_s.parse::<usize>() {
                if let Some(&color) = PALETTE_SWATCHES.get(idx) {
                    let sel = ctrl.model.seq_selected.min(MAX_CUSTOM_STOPS - 1);
                    ctrl.model.seq_stops[sel].color = color;
                    let custom = ctrl.model.current_sequence_pattern();
                    ctrl.send_command(Command::SetCustomPattern { custom });
                    ctrl.sync_ui();
                }
            }
        }
    })?;
    on_event(app, &doc, "seq-color-in", "input", |ctrl, ev| {
        if let Some(color) = input_hex_color(&ev) {
            let sel = ctrl.model.seq_selected.min(MAX_CUSTOM_STOPS - 1);
            ctrl.model.seq_stops[sel].color = color;
            let custom = ctrl.model.current_sequence_pattern();
            ctrl.send_command(Command::SetCustomPattern { custom });
            ctrl.sync_ui();
        }
    })?;

    // Sequence Transition pills (delegated)
    on_event(app, &doc, "seq-tr-row", "click", |ctrl, ev| {
        let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
            return;
        };
        if let Ok(Some(btn)) = target.closest("[data-tr]") {
            if let Some(slug) = btn.get_attribute("data-tr") {
                if let Some(tr) = TransitionMode::from_slug(&slug) {
                    ctrl.model.seq_transition = tr;
                    let custom = ctrl.model.current_sequence_pattern();
                    ctrl.send_command(Command::SetCustomPattern { custom });
                    ctrl.sync_ui();
                }
            }
        }
    })?;

    // Sequence Duration & Speed sliders
    on_event(app, &doc, "sl-seq-dur", "input", |ctrl, ev| {
        if let Some(ds) = input_u16(&ev) {
            let sel = ctrl.model.seq_selected.min(MAX_CUSTOM_STOPS - 1);
            ctrl.model.seq_stops[sel].duration_ds = ds.clamp(2, 100);
            let custom = ctrl.model.current_sequence_pattern();
            ctrl.send_command(Command::SetCustomPattern { custom });
            ctrl.sync_ui();
        }
    })?;
    on_event(app, &doc, "sl-seq-speed", "input", |ctrl, ev| {
        if let Some(v) = input_u8(&ev) {
            ctrl.model.seq_speed = v;
            let custom = ctrl.model.current_sequence_pattern();
            ctrl.send_command(Command::SetCustomPattern { custom });
            ctrl.sync_ui();
        }
    })?;

    // 3x3 Paint Grid tap & drag painting
    on_event(app, &doc, "paint-grid", "pointerdown", |ctrl, ev| {
        ctrl.paint_dragging = true;
        if let Ok(pev) = ev.dyn_into::<PointerEvent>() {
            paint_cell_at_point(ctrl, pev.client_x() as f64, pev.client_y() as f64, true);
        }
    })?;
    on_event(app, &doc, "paint-grid", "pointermove", |ctrl, ev| {
        if !ctrl.paint_dragging {
            return;
        }
        if let Ok(pev) = ev.dyn_into::<PointerEvent>() {
            paint_cell_at_point(ctrl, pev.client_x() as f64, pev.client_y() as f64, false);
        }
    })?;
    {
        let app_c = Rc::clone(app);
        let cb = Closure::<dyn FnMut(Event)>::new(move |_ev: Event| {
            app_c.borrow_mut().paint_dragging = false;
        });
        let win = app.borrow().window.clone();
        win.add_event_listener_with_callback("pointerup", cb.as_ref().unchecked_ref())?;
        win.add_event_listener_with_callback("pointercancel", cb.as_ref().unchecked_ref())?;
        app.borrow_mut()._closures.push(cb.into_js_value());
    }

    // Paint Fill-All & Clear buttons
    on_event(app, &doc, "btn-paint-fill", "click", |ctrl, _ev| {
        ctrl.model.paint_leds = [ctrl.model.paint_brush; LED_COUNT];
        let custom = ctrl.model.current_paint_pattern();
        ctrl.send_command(Command::SetCustomPattern { custom });
        ctrl.sync_ui();
    })?;
    on_event(app, &doc, "btn-paint-clear", "click", |ctrl, _ev| {
        ctrl.model.paint_leds = [Rgbw::BLACK; LED_COUNT];
        let custom = ctrl.model.current_paint_pattern();
        ctrl.send_command(Command::SetCustomPattern { custom });
        ctrl.sync_ui();
    })?;

    // Brush Palette (delegated) & Custom Color
    on_event(app, &doc, "brush-bar", "click", |ctrl, ev| {
        let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
            return;
        };
        if target.has_attribute("data-brush-eraser") {
            ctrl.model.paint_brush = Rgbw::BLACK;
            ctrl.sync_ui();
            return;
        }
        if let Some(idx_s) = target.get_attribute("data-brush-idx") {
            if let Ok(idx) = idx_s.parse::<usize>() {
                if let Some(&color) = PALETTE_SWATCHES.get(idx) {
                    ctrl.model.paint_brush = color;
                    ctrl.sync_ui();
                }
            }
        }
    })?;
    on_event(app, &doc, "brush-custom-in", "input", |ctrl, ev| {
        if let Some(color) = input_hex_color(&ev) {
            ctrl.model.paint_brush = color;
            ctrl.sync_ui();
        }
    })?;

    // Paint Motion pills (delegated) & speed
    on_event(app, &doc, "paint-motion-row", "click", |ctrl, ev| {
        let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
            return;
        };
        if let Ok(Some(btn)) = target.closest("[data-pm]") {
            if let Some(slug) = btn.get_attribute("data-pm") {
                if let Some(m) = PaintMotion::from_slug(&slug) {
                    ctrl.model.paint_motion = m;
                    let custom = ctrl.model.current_paint_pattern();
                    ctrl.send_command(Command::SetCustomPattern { custom });
                    ctrl.sync_ui();
                }
            }
        }
    })?;
    on_event(app, &doc, "sl-paint-speed", "input", |ctrl, ev| {
        if let Some(v) = input_u8(&ev) {
            ctrl.model.paint_speed = v;
            let custom = ctrl.model.current_paint_pattern();
            ctrl.send_command(Command::SetCustomPattern { custom });
            ctrl.sync_ui();
        }
    })?;

    // Tab 4: Sleep Timer chips (delegated)
    on_event(app, &doc, "timer-chips", "click", |ctrl, ev| {
        let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
            return;
        };
        if let Some(m_s) = target.get_attribute("data-timer") {
            if let Ok(mins) = m_s.parse::<u16>() {
                let mut sleep = ctrl.model.active_state().sleep;
                sleep.timer_mins = mins;
                ctrl.send_command(Command::SetSleepConfig { sleep });
                ctrl.sync_ui();
            }
        }
    })?;

    // Fade-out slider
    on_event(app, &doc, "sl-fade", "input", |ctrl, ev| {
        if let Some(secs) = input_u16(&ev) {
            let mut sleep = ctrl.model.active_state().sleep;
            sleep.fade_out_secs = secs.min(300);
            ctrl.send_command(Command::SetSleepConfig { sleep });
            ctrl.sync_ui();
        }
    })?;

    // Sleep Now / Wake action button
    on_event(app, &doc, "btn-sleep-now", "click", |ctrl, _ev| {
        if ctrl.model.active_telemetry().is_sleeping {
            ctrl.send_command(Command::Wake);
        } else {
            let fade = ctrl.model.active_state().sleep.fade_out_secs;
            ctrl.send_command(Command::SleepNow { fade_out_secs: fade });
        }
        ctrl.sync_ui();
    })?;

    // Daily Schedule toggle & time pickers
    on_event(app, &doc, "btn-sched-toggle", "click", |ctrl, _ev| {
        let mut sleep = ctrl.model.active_state().sleep;
        sleep.schedule.enabled = !sleep.schedule.enabled;
        ctrl.send_command(Command::SetSleepConfig { sleep });
        ctrl.sync_ui();
    })?;
    on_event(app, &doc, "in-sched-on", "change", |ctrl, ev| {
        if let Some(min) = input_time_minute(&ev) {
            let mut sleep = ctrl.model.active_state().sleep;
            sleep.schedule.on_minute = min;
            sleep.schedule.enabled = true;
            ctrl.send_command(Command::SetSleepConfig { sleep });
            ctrl.sync_ui();
        }
    })?;
    on_event(app, &doc, "in-sched-off", "change", |ctrl, ev| {
        if let Some(min) = input_time_minute(&ev) {
            let mut sleep = ctrl.model.active_state().sleep;
            sleep.schedule.off_minute = min;
            sleep.schedule.enabled = true;
            ctrl.send_command(Command::SetSleepConfig { sleep });
            ctrl.sync_ui();
        }
    })?;

    // Presets Save Mode toggle & 8 Preset slots (delegated)
    on_event(app, &doc, "btn-preset-save-mode", "click", |ctrl, _ev| {
        ctrl.model.preset_save_mode = !ctrl.model.preset_save_mode;
        ctrl.sync_ui();
    })?;
    on_event(app, &doc, "presets-row", "click", |ctrl, ev| {
        let shift = ev
            .dyn_ref::<MouseEvent>()
            .map(|m| m.shift_key())
            .unwrap_or(false);
        let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
            return;
        };
        if let Ok(Some(btn)) = target.closest("[data-preset]") {
            if let Some(s) = btn.get_attribute("data-preset") {
                if let Ok(slot) = s.parse::<u8>() {
                    if ctrl.model.preset_save_mode || shift {
                        ctrl.model.preset_save_mode = false;
                        ctrl.send_command(Command::SavePreset { slot });
                        ctrl.show_toast(&format!("Saved #{}", slot + 1));
                    } else {
                        ctrl.send_command(Command::RecallPreset { slot });
                    }
                    ctrl.sync_ui();
                }
            }
        }
    })?;

    // Device Row: Identify, Power cap, Sim USB Charge toggle, Rename
    on_event(app, &doc, "btn-identify", "click", |ctrl, _ev| {
        ctrl.send_command(Command::Identify);
        ctrl.show_toast("Identify");
        ctrl.sync_ui();
    })?;
    on_event(app, &doc, "sl-power-cap", "input", |ctrl, ev| {
        if let Some(ma) = input_u16(&ev) {
            ctrl.send_command(Command::SetPowerLimit {
                limit_ma: ma.clamp(50, 720),
            });
            ctrl.sync_ui();
        }
    })?;
    on_event(app, &doc, "btn-sim-charge", "click", |ctrl, _ev| {
        if let BulbBackend::LocalSim(ref mut sim) = ctrl.model.active_device_mut().backend {
            let next = !sim.charging;
            sim.set_charging(next);
            ctrl.show_toast(if next { "Charging" } else { "Unplugged" });
            ctrl.sync_ui();
        }
    })?;
    on_event(app, &doc, "btn-rename-save", "click", |ctrl, _ev| {
        commit_rename(ctrl);
    })?;
    on_event(app, &doc, "in-rename", "keydown", |ctrl, ev| {
        if let Ok(kev) = ev.dyn_into::<KeyboardEvent>() {
            if kev.key() == "Enter" {
                kev.prevent_default();
                commit_rename(ctrl);
            }
        }
    })?;

    Ok(())
}

fn commit_rename(ctrl: &mut AppController) {
    if let Ok(input) = get_el::<HtmlInputElement>(&ctrl.document, "in-rename") {
        let name = BulbName::from_str_trunc(&input.value());
        if !name.is_empty() {
            ctrl.send_command(Command::SetName { name });
            ctrl.show_toast("Renamed");
            ctrl.sync_ui();
        }
    }
}

fn pick_wheel_at(ctrl: &mut AppController, client_x: f64, client_y: f64) {
    let rect = ctrl.wheel_canvas.get_bounding_client_rect();
    let cx = rect.left() + rect.width() * 0.5;
    let cy = rect.top() + rect.height() * 0.5;
    let radius = (rect.width().min(rect.height()) * 0.5 - 6.0).max(1.0);
    let (hue, sat) = point_to_hue_sat(client_x - cx, client_y - cy, radius);
    ctrl.model.color_sub_mode = ColorSubMode::Color;
    ctrl.model.wheel_hue = hue;
    ctrl.model.wheel_sat = sat;
    // Pure H+S update only — keeps the user's independent White (W) mix untouched!
    let color = ctrl.model.current_color_mode_rgbw();
    ctrl.send_command(Command::SetSolidColor { color });
    // Fast direct redraw of wheel & H/S sliders so dragging feels instant and butter-smooth
    let dpr = ctrl.window.device_pixel_ratio().clamp(1.0, 3.0);
    ctrl.wheel_cache.render(&ctrl.wheel_canvas, hue, sat, dpr);
    set_range_value(&ctrl.document, "sl-hue", hue as i64);
    set_text(&ctrl.document, "val-hue", &format!("{hue}°"));
    let sat_pct = pct_from_u8(sat);
    set_range_value(&ctrl.document, "sl-sat", sat as i64);
    set_text(&ctrl.document, "val-sat", &format!("{sat_pct}%"));
    let (hr, hg, hb) = rgb_from_hs(hue, 255);
    if let Some(el) = ctrl.document.get_element_by_id("sl-sat") {
        if let Ok(he) = el.dyn_into::<HtmlElement>() {
            let _ = he.style().set_property(
                "background",
                &format!("linear-gradient(90deg, #e8edf5 0%, rgb({hr},{hg},{hb}) 100%)"),
            );
        }
    }
}

fn paint_cell_at_point(ctrl: &mut AppController, client_x: f64, client_y: f64, force_activate: bool) {
    let Some(el) = ctrl.document.element_from_point(client_x as f32, client_y as f32) else {
        return;
    };
    let Some(cell) = el.closest("[data-led-idx]").ok().flatten() else {
        return;
    };
    let Some(idx_s) = cell.get_attribute("data-led-idx") else {
        return;
    };
    if let Ok(idx) = idx_s.parse::<usize>() {
        let already_paint = matches!(
            ctrl.model.active_state().mode,
            LightMode::Custom {
                custom: bulb_core::CustomPattern::Paint3x3 { .. }
            }
        );
        if idx < LED_COUNT
            && (ctrl.model.paint_leds[idx] != ctrl.model.paint_brush
                || (force_activate && !already_paint))
        {
            ctrl.model.paint_leds[idx] = ctrl.model.paint_brush;
            let custom = ctrl.model.current_paint_pattern();
            ctrl.send_command(Command::SetCustomPattern { custom });
            ctrl.sync_ui();
        }
    }
}

fn current_or_default_pattern(ctrl: &AppController) -> (BuiltinPattern, bulb_core::PatternParams) {
    match ctrl.model.active_state().mode {
        LightMode::Builtin { pattern, params } if pattern != BuiltinPattern::Solid => {
            (pattern, params)
        }
        _ => (BuiltinPattern::Fire, BuiltinPattern::Fire.default_params()),
    }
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
            ctrl.show_toast(&format!("BLE: {name}"));
            ctrl.sync_ui();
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
            ctrl.show_toast("BLE disconnected");
            ctrl.sync_ui();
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
                    ctrl.sync_ui();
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
                    ctrl.show_toast("WS connected");
                    WsStatus::Connected
                }
                "connecting" => WsStatus::Connecting,
                "error" => {
                    ctrl.show_toast("WS unavailable");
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
                        ctrl.sync_ui();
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

/// Drive the 60fps `requestAnimationFrame` canvas render & virtual bulb simulation loop.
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

fn get_el<T: JsCast>(doc: &Document, id: &str) -> Result<T, JsValue> {
    doc.get_element_by_id(id)
        .ok_or_else(|| JsValue::from_str(&format!("missing #{id}")))?
        .dyn_into::<T>()
        .map_err(|_| JsValue::from_str(&format!("wrong element type for #{id}")))
}

fn toggle_class(el: &Element, cls: &str, on: bool) {
    let list = el.class_list();
    if on {
        let _ = list.add_1(cls);
    } else {
        let _ = list.remove_1(cls);
    }
}

fn set_text(doc: &Document, id: &str, text: &str) {
    if let Some(el) = doc.get_element_by_id(id) {
        el.set_text_content(Some(text));
    }
}

fn set_range_value(doc: &Document, id: &str, val: i64) {
    if let Some(el) = doc.get_element_by_id(id) {
        if let Ok(inp) = el.dyn_into::<HtmlInputElement>() {
            let s = val.to_string();
            if inp.value() != s {
                inp.set_value(&s);
            }
        }
    }
}

fn set_input_value(doc: &Document, id: &str, val: &str) {
    if let Some(el) = doc.get_element_by_id(id) {
        if let Ok(inp) = el.dyn_into::<HtmlInputElement>() {
            if inp.value() != val {
                inp.set_value(val);
            }
        }
    }
}

fn set_input_value_if_unfocused(doc: &Document, id: &str, val: &str) {
    if let Some(el) = doc.get_element_by_id(id) {
        let is_focused = doc
            .active_element()
            .map(|a| a.is_same_node(Some(&el)))
            .unwrap_or(false);
        if !is_focused {
            if let Ok(inp) = el.dyn_into::<HtmlInputElement>() {
                if inp.value() != val {
                    inp.set_value(val);
                }
            }
        }
    }
}

fn set_bg_color(doc: &Document, id: &str, css: &str) {
    if let Some(el) = doc.get_element_by_id(id) {
        if let Ok(he) = el.dyn_into::<HtmlElement>() {
            let _ = he.style().set_property("background", css);
        }
    }
}

fn set_slider_fill(doc: &Document, id: &str, pct: f64) {
    let clamped = pct.clamp(0.0, 100.0);
    if let Some(el) = doc.get_element_by_id(id) {
        if let Ok(he) = el.dyn_into::<HtmlElement>() {
            let bg = format!(
                "linear-gradient(90deg, rgba(255,255,255,0.88) 0%, rgba(255,255,255,0.88) {clamped:.1}%, rgba(255,255,255,0.16) {clamped:.1}%, rgba(255,255,255,0.16) 100%)"
            );
            let _ = he.style().set_property("background", &bg);
        }
    }
}

fn input_u8(ev: &Event) -> Option<u8> {
    ev.target()?
        .dyn_into::<HtmlInputElement>()
        .ok()?
        .value()
        .parse()
        .ok()
}

fn input_u16(ev: &Event) -> Option<u16> {
    ev.target()?
        .dyn_into::<HtmlInputElement>()
        .ok()?
        .value()
        .parse()
        .ok()
}

fn input_hex_color(ev: &Event) -> Option<Rgbw> {
    let val = ev.target()?.dyn_into::<HtmlInputElement>().ok()?.value();
    Rgbw::from_hex(&val)
}

fn input_time_minute(ev: &Event) -> Option<u16> {
    let val = ev.target()?.dyn_into::<HtmlInputElement>().ok()?.value();
    parse_hhmm(&val)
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
