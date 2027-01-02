//! Pure-Rust multi-bulb state model, GATT wire dispatch, WS envelope handling,
//! and shared `bulb_core::text_cmd` execution.

use std::collections::BTreeMap;

use bulb_core::{
    decode_command, decode_frame, decode_state, decode_telemetry,
    diagnostics::Diagnostics,
    encode_command,
    text_cmd::{
        bytes_to_hex, execute_text_on_sim, format_frame_grid, format_mode_brief, format_status,
        parse_text_command, TextAction, TextResult, HELP_TEXT,
    },
    BuiltinPattern, BulbName, BulbState, Command, CustomPattern, CustomStop, DeviceTelemetry,
    LightMode, PaintMotion, PatternEngine, PatternParams, PresetSlot, Rgbw, SleepConfig,
    TransitionMode, VirtualBulb, LED_COUNT, MAX_CUSTOM_STOPS, MAX_PACKET_LEN, PALETTE_SWATCHES,
    PRESET_COUNT,
};
use serde::{Deserialize, Serialize};

pub const DEFAULT_WS_URL: &str = "ws://127.0.0.1:9753/ws";

/// Built-in patterns in display order.
pub const ANIMATED_PATTERNS: [BuiltinPattern; 8] = [
    BuiltinPattern::Fire,
    BuiltinPattern::Candle,
    BuiltinPattern::Breathe,
    BuiltinPattern::Twinkle,
    BuiltinPattern::Rainbow,
    BuiltinPattern::Aurora,
    BuiltinPattern::Christmas,
    BuiltinPattern::Snowfall,
];

/// Transport backend backing a bulb entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    Sim,
    Ble,
    Ws,
}

impl TransportKind {
    pub const fn css_class(self) -> &'static str {
        match self {
            Self::Sim => "sim",
            Self::Ble => "ble",
            Self::Ws => "ws",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Sim => "Simulator",
            Self::Ble => "Bluetooth",
            Self::Ws => "Simulator hub",
        }
    }
}

/// The editor can be browsed without changing the mode running on the bulb.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTab {
    White,
    Color,
    Patterns,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildSubMode {
    Sequence,
    Paint3x3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerMode {
    Palette,
    Hsv,
    Rgbw,
    White,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorTarget {
    Solid,
    White,
    Primary,
    Accent,
    Step(usize),
    Brush,
}

/// Connection status of the optional `bulb sim-server` WebSocket bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsStatus {
    Disconnected,
    Connecting,
    Connected,
    Error,
}

/// Outbound transport packet produced by pure model mutations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutAction {
    BleGattWrite { device_id: String, bytes: Vec<u8> },
    WsGattWrite { device_id: String, hex: String },
    WsTextCmd { device_id: String, line: String },
}

/// Decoded public crash and recovery status for a Bluetooth bulb.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BulbDiagnostics {
    pub recovery: bool,
    pub token: Option<String>,
    pub record: Option<String>,
}

impl BulbDiagnostics {
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let diag = Diagnostics::decode(bytes)?;
        Some(Self {
            recovery: diag.recovery,
            token: diag.token(),
            record: diag.crash.as_ref().map(ToString::to_string),
        })
    }
}

/// One bulb managed by the web app (either an in-WASM `VirtualBulb`, a Web BLE device,
/// or a remote simulator exposed over `bulb sim-server` WebSocket).
#[derive(Debug, Clone)]
pub enum BulbBackend {
    LocalSim(VirtualBulb),
    Remote {
        transport: TransportKind,
        state: BulbState,
        telemetry: DeviceTelemetry,
        diagnostics: Option<BulbDiagnostics>,
        presets: [PresetSlot; PRESET_COUNT],
        identify_until_ms: f64,
        /// Last confirmed settings, then edits awaiting an echo.
        unconfirmed: Vec<Settings>,
        edited_ms: f64,
        remote_frame: Option<[Rgbw; LED_COUNT]>,
        remote_frame_ms: f64,
    },
}

#[derive(Debug, Clone)]
pub struct BulbDevice {
    /// Unique internal key (`local-1`, `ble:<id>`, `ws:<device_id>`).
    pub id: String,
    /// Raw transport identifier passed to Web BLE or `sim-server` (`sim-1`, BLE device id).
    pub remote_id: String,
    pub backend: BulbBackend,
}

impl BulbDevice {
    pub fn new_sim(id: &str, name: &str) -> Self {
        Self {
            id: id.to_string(),
            remote_id: id.to_string(),
            backend: BulbBackend::LocalSim(VirtualBulb::new(name)),
        }
    }

    pub fn new_remote(remote_id: &str, name: &str, transport: TransportKind) -> Self {
        let state = BulbState {
            name: BulbName::from_str_trunc(name),
            ..BulbState::default()
        };
        let key = format!("{}:{remote_id}", transport.css_class());
        Self {
            id: key,
            remote_id: remote_id.to_string(),
            backend: BulbBackend::Remote {
                transport,
                state,
                telemetry: DeviceTelemetry::default(),
                diagnostics: None,
                // GATT exposes only the active slot. Cache previews for saves we make.
                presets: [PresetSlot::default(); PRESET_COUNT],
                identify_until_ms: 0.0,
                unconfirmed: Vec::new(),
                edited_ms: 0.0,
                remote_frame: None,
                remote_frame_ms: 0.0,
            },
        }
    }

    pub fn transport(&self) -> TransportKind {
        match &self.backend {
            BulbBackend::LocalSim(_) => TransportKind::Sim,
            BulbBackend::Remote { transport, .. } => *transport,
        }
    }

    pub fn state(&self) -> BulbState {
        match &self.backend {
            BulbBackend::LocalSim(sim) => sim.state,
            BulbBackend::Remote { state, .. } => *state,
        }
    }

    pub fn telemetry(&self) -> DeviceTelemetry {
        match &self.backend {
            BulbBackend::LocalSim(sim) => sim.telemetry(),
            BulbBackend::Remote { telemetry, .. } => *telemetry,
        }
    }

    pub fn diagnostics(&self) -> Option<&BulbDiagnostics> {
        match &self.backend {
            BulbBackend::LocalSim(_) => None,
            BulbBackend::Remote { diagnostics, .. } => diagnostics.as_ref(),
        }
    }

    pub fn presets(&self) -> &[PresetSlot; PRESET_COUNT] {
        match &self.backend {
            BulbBackend::LocalSim(sim) => &sim.presets,
            BulbBackend::Remote { presets, .. } => presets,
        }
    }

    pub fn render_frame(&self, anim_ms: f64) -> [Rgbw; LED_COUNT] {
        // If the remote device streamed a fresh frame within 250ms, display it directly,
        // except for unknown modes where the preview stays consistently neutral gray.
        if let BulbBackend::Remote {
            state,
            remote_frame: Some(frame),
            remote_frame_ms,
            ..
        } = &self.backend
        {
            if state.mode != LightMode::Unknown && (anim_ms - *remote_frame_ms).abs() < 250.0 {
                return *frame;
            }
        }
        self.render_preview(anim_ms)
    }

    /// Render on the app's clock, which the sequence playhead follows.
    pub fn render_preview(&self, anim_ms: f64) -> [Rgbw; LED_COUNT] {
        match &self.backend {
            BulbBackend::LocalSim(sim) => sim.render_frame_at(sim.uptime_ms),
            BulbBackend::Remote {
                state,
                telemetry,
                identify_until_ms,
                ..
            } => {
                let identify = anim_ms < *identify_until_ms;
                let fade_scale = if telemetry.is_sleeping { 0 } else { 255 };
                PatternEngine::render_frame(state, anim_ms.max(0.0) as u64, identify, fade_scale)
            }
        }
    }

    /// The colors in `frame` before brightness, fades and the current limit. Those
    /// can leave too few PWM steps in a dim pixel to tell its color.
    pub fn undimmed(&self, frame: &[Rgbw; LED_COUNT], anim_ms: f64) -> [Rgbw; LED_COUNT] {
        if *frame == [Rgbw::BLACK; LED_COUNT] {
            return *frame;
        }
        let (state, time_ms, identify) = match &self.backend {
            BulbBackend::LocalSim(sim) => (sim.state, sim.uptime_ms, sim.identify_remaining_ms > 0),
            BulbBackend::Remote {
                state,
                identify_until_ms,
                ..
            } => (
                *state,
                anim_ms.max(0.0) as u64,
                anim_ms < *identify_until_ms,
            ),
        };
        let steady = matches!(
            state.mode,
            LightMode::Solid { .. }
                | LightMode::Custom {
                    custom: CustomPattern::Paint3x3 {
                        motion: PaintMotion::Static,
                        ..
                    }
                }
        );
        // A streamed animation runs on the bulb's clock, so only its own frame fits.
        if !steady && *frame != self.render_preview(anim_ms) {
            return *frame;
        }
        let full = BulbState {
            power: true,
            brightness: 255,
            power_limit_ma: u16::MAX,
            ..state
        };
        PatternEngine::render_frame(&full, time_ms, identify, 255)
    }

    /// Echoes arrive in order and can lag behind a drag or quick taps. Keep the
    /// newest edit until the bulb confirms it. Follow a change this app didn't send,
    /// or any state once an echo is long overdue because its write was lost.
    fn receive_state(&mut self, next: BulbState, now_ms: f64) {
        let BulbBackend::Remote {
            state,
            unconfirmed,
            edited_ms,
            ..
        } = &mut self.backend
        else {
            return;
        };
        let reported = settings(&next);
        let sent = unconfirmed.iter().position(|edit| *edit == reported);
        match sent.filter(|_| now_ms - *edited_ms < 2000.0) {
            Some(i) => {
                unconfirmed.drain(..i);
                // A drag can return to a value it just passed. Either way this is what's on screen.
                if unconfirmed.last() != Some(&reported) {
                    return;
                }
            }
            None => unconfirmed.clear(),
        }
        *state = next;
    }

    /// Show a command's effect before a remote bulb reports it. The bulb runs `VirtualBulb` too,
    /// so its rules for waking, limits and timers apply here without a second copy of them.
    pub fn apply_optimistic_remote_command(&mut self, cmd: Command, now_ms: f64) {
        if let BulbBackend::Remote {
            state,
            telemetry,
            presets,
            identify_until_ms,
            unconfirmed,
            edited_ms,
            ..
        } = &mut self.backend
        {
            let previous = settings(state);
            let mut bulb = VirtualBulb::default();
            bulb.load_reports(*state, telemetry, *presets);
            bulb.apply_command(cmd);
            *state = bulb.state;
            *presets = bulb.presets;
            bulb.update_telemetry(telemetry);
            if bulb.identify_remaining_ms > 0 {
                *identify_until_ms = now_ms + bulb.identify_remaining_ms as f64;
            }
            let recalled = match cmd {
                Command::RecallPreset { slot } => presets.get(slot as usize).map(|p| p.occupied),
                _ => None,
            };
            if recalled == Some(false) {
                // Only the bulb knows what this slot holds.
                unconfirmed.truncate(1);
            }
            let edited = settings(state);
            if edited != previous {
                if unconfirmed.is_empty() {
                    unconfirmed.push(previous);
                }
                unconfirmed.push(edited);
                *edited_ms = now_ms;
            }
        }
    }
}

/// What the sliders and color controls change. Power isn't one of them. The bulb can refuse to
/// turn on, and that would look like a late echo.
type Settings = (LightMode, u8, SleepConfig, u16);

fn settings(state: &BulbState) -> Settings {
    (
        state.mode,
        state.brightness,
        state.sleep,
        state.power_limit_ma,
    )
}

/// Complete client-side application model.
pub struct AppModel {
    pub devices: Vec<BulbDevice>,
    pub active_id: String,
    pub ble_supported: bool,
    pub ws_status: WsStatus,
    select_first_ws: bool,
    pub ws_url: String,
    pub active_tab: ActiveTab,
    pub build_sub_mode: BuildSubMode,
    pub show_pcb_overlay: bool,
    pub preset_save_mode: bool,
    pub solid: Rgbw,
    pub white: Rgbw,
    pub picker: PickerMode,
    pub pattern_target: Option<ColorTarget>,
    /// Persistent drafts for Build tab (Sequence & 3×3 Paint).
    pub seq_stops: [CustomStop; MAX_CUSTOM_STOPS],
    pub seq_len: u8,
    pub seq_transition: TransitionMode,
    pub seq_speed: u8,
    pub seq_selected: usize,
    pub paint_leds: [Rgbw; LED_COUNT],
    pub paint_motion: PaintMotion,
    pub paint_speed: u8,
    pub paint_brush: Rgbw,
    /// Console output buffer & history.
    pub console_lines: Vec<String>,
    pub console_dirty: bool,
    tick_remainder_ms: f64,
    pub last_gatt_hex: String,
    pub cmd_history: Vec<String>,
    pub history_cursor: Option<usize>,
    seen_crashes: BTreeMap<String, String>,
}

impl AppModel {
    pub fn new(ble_supported: bool) -> Self {
        let mut porch = BulbDevice::new_sim("local-1", "Porch Left");
        if let BulbBackend::LocalSim(ref mut sim) = porch.backend {
            sim.apply_command(Command::SetSolidColor {
                color: Rgbw::WARM_WHITE,
            });
            sim.apply_command(Command::SetBrightness { brightness: 215 });
            sim.set_battery_mv(4050);
        }

        let mut tree = BulbDevice::new_sim("local-2", "Tree Top");
        if let BulbBackend::LocalSim(ref mut sim) = tree.backend {
            sim.apply_command(Command::SetBuiltinPattern {
                pattern: BuiltinPattern::Fire,
                params: BuiltinPattern::Fire.default_params(),
            });
            sim.apply_command(Command::SetBrightness { brightness: 225 });
            sim.set_battery_mv(3960);
        }

        let CustomPattern::Sequence {
            stops: seq_stops,
            len: seq_len,
            transition: seq_transition,
            speed: seq_speed,
        } = CustomPattern::default()
        else {
            unreachable!()
        };

        // Starter holiday 3×3 pattern (warm gold center + red/green alternating ring)
        let mut paint_leds = [Rgbw::BLACK; LED_COUNT];
        for (i, slot) in paint_leds.iter_mut().enumerate() {
            *slot = if i == 4 {
                PALETTE_SWATCHES[5]
            } else if i % 2 == 0 {
                PALETTE_SWATCHES[3]
            } else {
                PALETTE_SWATCHES[6]
            };
        }

        let mut model = Self {
            devices: vec![porch, tree],
            active_id: "local-1".to_string(),
            ble_supported,
            ws_status: WsStatus::Disconnected,
            select_first_ws: false,
            ws_url: DEFAULT_WS_URL.to_string(),
            active_tab: ActiveTab::White,
            build_sub_mode: BuildSubMode::Sequence,
            show_pcb_overlay: false,
            preset_save_mode: false,
            solid: PALETTE_SWATCHES[4],
            white: Rgbw::WARM_WHITE,
            picker: PickerMode::Palette,
            pattern_target: None,
            seq_stops,
            seq_len,
            seq_transition,
            seq_speed,
            seq_selected: 0,
            paint_leds,
            paint_motion: PaintMotion::Shimmer,
            paint_speed: 128,
            paint_brush: PALETTE_SWATCHES[3],
            console_dirty: true,
            tick_remainder_ms: 0.0,
            console_lines: Vec::new(),
            last_gatt_hex: String::new(),
            cmd_history: Vec::new(),
            history_cursor: None,
            seen_crashes: BTreeMap::new(),
        };
        model.open_active_mode();
        model
    }

    pub fn active_device(&self) -> &BulbDevice {
        self.devices
            .iter()
            .find(|d| d.id == self.active_id)
            .unwrap_or(&self.devices[0])
    }

    pub fn active_device_mut(&mut self) -> &mut BulbDevice {
        let active = self.active_id.clone();
        if let Some(pos) = self.devices.iter().position(|d| d.id == active) {
            &mut self.devices[pos]
        } else {
            &mut self.devices[0]
        }
    }

    pub fn active_state(&self) -> BulbState {
        self.active_device().state()
    }

    pub fn active_telemetry(&self) -> DeviceTelemetry {
        self.active_device().telemetry()
    }

    pub fn active_diagnostics(&self) -> Option<&BulbDiagnostics> {
        let dev = self.active_device();
        if dev.transport() != TransportKind::Ble {
            return None;
        }
        dev.diagnostics()
    }

    pub fn ble_diagnostics(&self, remote_id: &str) -> Option<&BulbDiagnostics> {
        let key = format!("ble:{remote_id}");
        self.devices
            .iter()
            .find(|d| d.id == key && d.transport() == TransportKind::Ble)
            .and_then(BulbDevice::diagnostics)
    }

    pub fn seed_seen_crash(&mut self, remote_id: &str, token: String) {
        self.seen_crashes.insert(remote_id.to_string(), token);
    }

    pub fn has_new_crash(&self) -> bool {
        let dev = self.active_device();
        if dev.transport() != TransportKind::Ble {
            return false;
        }
        let Some(token) = dev.diagnostics().and_then(|d| d.token.as_deref()) else {
            return false;
        };
        self.seen_crashes.get(&dev.remote_id).map(String::as_str) != Some(token)
    }

    /// Mark the active Bluetooth bulb's current crash report as viewed.
    /// Returns `(remote_id, token)` when this transitions from unviewed to viewed.
    pub fn acknowledge_active_crash(&mut self) -> Option<(String, String)> {
        let dev = self.active_device();
        if dev.transport() != TransportKind::Ble {
            return None;
        }
        let token = dev.diagnostics()?.token.clone()?;
        let remote_id = dev.remote_id.clone();
        if self.seen_crashes.get(&remote_id).map(String::as_str) == Some(token.as_str()) {
            return None;
        }
        self.seen_crashes.insert(remote_id.clone(), token.clone());
        Some((remote_id, token))
    }

    pub fn select_device(&mut self, id: &str) -> bool {
        if self.devices.iter().any(|d| d.id == id) {
            self.select_first_ws = false;
            self.active_id = id.to_string();
            self.open_active_mode();
            true
        } else {
            false
        }
    }

    /// Tick all in-WASM `VirtualBulb` simulators forward by `delta_ms`.
    pub fn tick(&mut self, delta_ms: f64) {
        // Carry fractional milliseconds across frames, including gaps when the tab is hidden.
        let elapsed = delta_ms.max(0.0) + self.tick_remainder_ms;
        let dt_u64 = elapsed.round() as u64;
        self.tick_remainder_ms = elapsed - dt_u64 as f64;
        if dt_u64 > 0 {
            for dev in &mut self.devices {
                if let BulbBackend::LocalSim(ref mut sim) = dev.backend {
                    sim.tick(dt_u64);
                }
            }
        }
    }

    /// The same picker edits the exact RGBW bytes of each target. Browsing
    /// targets and input modes never sends a command or quantizes a color.
    pub fn picker_target(&self) -> Option<(ColorTarget, Rgbw)> {
        use ColorTarget::*;
        Some(match self.active_tab {
            ActiveTab::White => (White, self.white),
            ActiveTab::Color => (Solid, self.solid),
            ActiveTab::Patterns => {
                let LightMode::Builtin { pattern, params } = self.active_state().mode else {
                    return None;
                };
                if matches!(pattern, BuiltinPattern::Rainbow | BuiltinPattern::Solid) {
                    return None;
                }
                match self.pattern_target? {
                    Primary => (Primary, params.primary),
                    Accent => (Accent, params.secondary),
                    _ => return None,
                }
            }
            ActiveTab::Custom if self.build_sub_mode == BuildSubMode::Sequence => (
                Step(self.seq_selected),
                self.seq_stops[self.seq_selected].color,
            ),
            ActiveTab::Custom => (Brush, self.paint_brush),
        })
    }

    pub fn edit_color(&mut self, color: Rgbw) -> Option<Command> {
        use ColorTarget::*;
        let (target, _) = self.picker_target()?;
        Some(match target {
            Solid | White => {
                if target == Solid {
                    self.solid = color;
                }
                if target == White || white_temperature(color).is_some() {
                    self.white = color;
                }
                Command::SetSolidColor { color }
            }
            Step(i) => {
                self.seq_stops[i].color = color;
                Command::SetCustomPattern {
                    custom: self.current_sequence_pattern(),
                }
            }
            Brush => {
                self.paint_brush = color;
                return None;
            }
            Primary | Accent => {
                let LightMode::Builtin {
                    pattern,
                    mut params,
                } = self.active_state().mode
                else {
                    return None;
                };
                if target == Primary {
                    params.primary = color;
                } else {
                    params.secondary = color;
                }
                Command::SetBuiltinPattern { pattern, params }
            }
        })
    }

    pub fn playing_custom(&self) -> bool {
        let state = self.active_state();
        state.power
            && !self.active_telemetry().is_sleeping
            && matches!(
                (state.mode, self.build_sub_mode),
                (
                    LightMode::Custom {
                        custom: CustomPattern::Sequence { .. }
                    },
                    BuildSubMode::Sequence
                ) | (
                    LightMode::Custom {
                        custom: CustomPattern::Paint3x3 { .. }
                    },
                    BuildSubMode::Paint3x3
                )
            )
    }

    /// Base beat on the preview clock. Ripple and Sparkle offset individual LEDs.
    pub fn preview_step(&self, now_ms: f64) -> Option<usize> {
        if self.active_tab != ActiveTab::Custom || self.build_sub_mode != BuildSubMode::Sequence {
            return None;
        }
        if !self.playing_custom() {
            return None;
        }
        let time_ms = match &self.active_device().backend {
            BulbBackend::LocalSim(sim) => sim.uptime_ms,
            BulbBackend::Remote { .. } => now_ms as u64,
        };
        let mut durations = self.seq_stops[..usize::from(self.seq_len)]
            .iter()
            .map(|s| u64::from(s.duration_ds.max(1)) * 100);
        let mut pos = bulb_core::pattern::scaled_time(time_ms, self.seq_speed)
            % durations.clone().sum::<u64>();
        durations.position(|d| {
            if pos < d {
                return true;
            }
            pos -= d;
            false
        })
    }

    pub fn insert_step(&mut self, duplicate: bool) {
        let len = self.seq_len as usize;
        if len >= MAX_CUSTOM_STOPS {
            return;
        }
        let mut stop = self.seq_stops[self.seq_selected];
        let next = if duplicate {
            self.seq_selected + 1
        } else {
            len
        };
        if !duplicate {
            stop.color = PALETTE_SWATCHES[12 + len % 6];
        }
        self.seq_stops.copy_within(next..len, next + 1);
        self.seq_stops[next] = stop;
        self.seq_selected = next;
        self.seq_len += 1;
    }

    pub fn move_step(&mut self, offset: isize) {
        let next = self.seq_selected.saturating_add_signed(offset);
        if next < usize::from(self.seq_len) {
            self.seq_stops.swap(self.seq_selected, next);
            self.seq_selected = next;
        }
    }

    pub fn remove_step(&mut self) {
        let len = usize::from(self.seq_len);
        if len > 1 {
            let i = self.seq_selected;
            self.seq_stops.copy_within(i + 1..len, i);
            self.seq_len -= 1;
            self.seq_selected = i.min(len - 2);
        }
    }

    /// Restore the matching editor on device selection or preset recall.
    pub fn open_active_mode(&mut self) {
        self.pattern_target = None;
        self.sync_drafts_from_active();
        self.active_tab = match self.active_state().mode {
            LightMode::Solid { color } if white_temperature(color).is_some() => ActiveTab::White,
            LightMode::Solid { .. } => ActiveTab::Color,
            LightMode::Builtin { .. } | LightMode::Unknown => ActiveTab::Patterns,
            LightMode::Custom { custom } => {
                self.build_sub_mode = match custom {
                    CustomPattern::Sequence { .. } => BuildSubMode::Sequence,
                    CustomPattern::Paint3x3 { .. } => BuildSubMode::Paint3x3,
                };
                ActiveTab::Custom
            }
        };
    }

    fn sync_drafts_from_active(&mut self) {
        match self.active_state().mode {
            LightMode::Solid { color } if white_temperature(color).is_some() => self.white = color,
            LightMode::Solid { color } => self.solid = color,
            LightMode::Custom { custom } => match custom {
                CustomPattern::Sequence {
                    stops,
                    len,
                    transition,
                    speed,
                } => {
                    self.seq_stops = stops;
                    self.seq_len = len.clamp(1, MAX_CUSTOM_STOPS as u8);
                    self.seq_transition = transition;
                    self.seq_speed = speed;
                    if self.seq_selected >= self.seq_len as usize {
                        self.seq_selected = (self.seq_len as usize).saturating_sub(1);
                    }
                }
                CustomPattern::Paint3x3 {
                    leds,
                    motion,
                    speed,
                } => {
                    self.paint_leds = leds;
                    self.paint_motion = motion;
                    self.paint_speed = speed;
                }
            },
            LightMode::Builtin { .. } | LightMode::Unknown => {}
        }
    }

    /// The bulb only reports changes. Ask again when an edit's echo never came.
    pub fn request_overdue_state(&mut self, now_ms: f64) -> Option<OutAction> {
        match &self.active_device().backend {
            BulbBackend::Remote {
                unconfirmed,
                edited_ms,
                ..
            } if unconfirmed.first() != unconfirmed.last() && now_ms - edited_ms >= 2000.0 => {}
            _ => return None,
        }
        self.dispatch_command(Command::RequestState, now_ms).ok()?.1
    }

    /// Encode `cmd` into binary GATT bytes, apply to the active bulb (directly via GATT for local sim,
    /// or optimistically + returning an `OutAction` for BLE/WS remotes).
    pub fn dispatch_command(
        &mut self,
        cmd: Command,
        now_ms: f64,
    ) -> Result<(String, Option<OutAction>), String> {
        let mut buf = [0u8; MAX_PACKET_LEN];
        let n = encode_command(&cmd, &mut buf).map_err(|e| format!("encode error: {e}"))?;
        let packet = buf[..n].to_vec();
        // Continue with what the bulb will decode. Unused sequence stops aren't transmitted.
        let cmd = decode_command(&packet).map_err(|e| format!("decode error: {e}"))?;
        let hex = bytes_to_hex(&packet);
        self.last_gatt_hex = hex.clone();

        let dev = self.active_device_mut();
        let remote_id = dev.remote_id.clone();
        let out = match &mut dev.backend {
            BulbBackend::LocalSim(sim) => {
                sim.handle_gatt_write(&packet)
                    .map_err(|e| format!("gatt error: {e}"))?;
                None
            }
            BulbBackend::Remote { transport, .. } => {
                let t = *transport;
                dev.apply_optimistic_remote_command(cmd, now_ms);
                match t {
                    TransportKind::Ble => Some(OutAction::BleGattWrite {
                        device_id: remote_id,
                        bytes: packet,
                    }),
                    TransportKind::Ws => Some(OutAction::WsGattWrite {
                        device_id: remote_id,
                        hex: hex.clone(),
                    }),
                    TransportKind::Sim => None,
                }
            }
        };

        if matches!(cmd, Command::RecallPreset { .. }) {
            self.open_active_mode();
        }
        Ok((hex, out))
    }

    /// Build the active `CustomPattern::Sequence` from drafts.
    pub fn current_sequence_pattern(&self) -> CustomPattern {
        CustomPattern::Sequence {
            stops: self.seq_stops,
            len: self.seq_len.clamp(1, MAX_CUSTOM_STOPS as u8),
            transition: self.seq_transition,
            speed: self.seq_speed,
        }
    }

    /// Build the active `CustomPattern::Paint3x3` from drafts.
    pub fn current_paint_pattern(&self) -> CustomPattern {
        CustomPattern::Paint3x3 {
            leds: self.paint_leds,
            motion: self.paint_motion,
            speed: self.paint_speed,
        }
    }

    /// Select a BLE bulb. Only a new connection needs a clock sync and initial snapshots.
    pub fn on_ble_connected(&mut self, remote_id: &str, name: &str) -> bool {
        let key = format!("ble:{remote_id}");
        // The picker may repeat a cached advertising name after a rename.
        if self.active_id == key {
            self.select_first_ws = false;
            return false;
        }
        if self.select_device(&key) {
            return false;
        }
        self.devices
            .push(BulbDevice::new_remote(remote_id, name, TransportKind::Ble));
        self.select_device(&key);
        true
    }

    /// Remove a disconnected BLE bulb and fall back safely if it was selected.
    pub fn on_ble_disconnected(&mut self, remote_id: &str) {
        self.devices
            .retain(|d| !(d.remote_id == remote_id && d.transport() == TransportKind::Ble));
        if !self.devices.iter().any(|d| d.id == self.active_id) {
            self.active_id = self.devices[0].id.clone();
            self.open_active_mode();
        }
    }

    /// Apply raw GATT notification bytes (`state` | `telemetry` | `frame`) for any BLE/WS bulb.
    pub fn on_gatt_notify(
        &mut self,
        transport: TransportKind,
        remote_id: &str,
        char_kind: &str,
        bytes: &[u8],
        now_ms: f64,
    ) -> Result<bool, String> {
        let key = format!("{}:{remote_id}", transport.css_class());
        let Some(dev) = self.devices.iter_mut().find(|d| d.id == key) else {
            return Ok(false);
        };
        if matches!(char_kind, "state" | "reread")
            && matches!(dev.backend, BulbBackend::Remote { .. })
        {
            let next = decode_state(bytes).map_err(|e| format!("state decode: {e}"))?;
            let previous = dev.state().mode;
            // The bridge reads the state again after losing a write. No echo is on its way then.
            // Presets aren't in the state packet, so drop any optimistic preset saves too.
            if let (
                "reread",
                BulbBackend::Remote {
                    unconfirmed,
                    presets,
                    ..
                },
            ) = (char_kind, &mut dev.backend)
            {
                unconfirmed.clear();
                *presets = [PresetSlot::default(); PRESET_COUNT];
            }
            dev.receive_state(next, now_ms);
            if dev.state().mode != previous && self.active_id == key {
                self.open_active_mode();
            }
            return Ok(true);
        }
        if let BulbBackend::Remote {
            telemetry,
            diagnostics,
            remote_frame,
            remote_frame_ms,
            ..
        } = &mut dev.backend
        {
            match char_kind {
                "telemetry" => {
                    *telemetry =
                        decode_telemetry(bytes).map_err(|e| format!("telemetry decode: {e}"))?;
                    return Ok(true);
                }
                "frame" => {
                    *remote_frame =
                        Some(decode_frame(bytes).map_err(|e| format!("frame decode: {e}"))?);
                    *remote_frame_ms = now_ms;
                    return Ok(true);
                }
                "diagnostics" => {
                    if transport != TransportKind::Ble {
                        return Ok(false);
                    }
                    let decoded = BulbDiagnostics::decode(bytes);
                    let clear_seen = decoded.as_ref().is_some_and(|d| d.record.is_none());
                    *diagnostics = decoded;
                    if clear_seen {
                        self.seen_crashes.remove(remote_id);
                    }
                    return Ok(true);
                }
                _ => return Ok(false),
            }
        }
        Ok(false)
    }

    /// Handle WebSocket status transition.
    pub fn on_ws_status(&mut self, status: WsStatus) {
        // A choice made while connecting takes precedence over the first hub listing.
        if matches!(self.ws_status, WsStatus::Disconnected | WsStatus::Error) {
            self.select_first_ws = matches!(status, WsStatus::Connecting | WsStatus::Connected);
        }
        self.ws_status = status;
        if matches!(status, WsStatus::Disconnected | WsStatus::Error) {
            self.devices.retain(|d| d.transport() != TransportKind::Ws);
            if !self.devices.iter().any(|d| d.id == self.active_id) {
                self.active_id = self.devices[0].id.clone();
                self.open_active_mode();
            }
        }
    }

    /// Handle incoming WS `{"type":"devices","devices":[...]}` JSON envelope.
    pub fn on_ws_devices_json(&mut self, json: &str, now_ms: f64) -> Result<usize, String> {
        let env: WsDevicesEnvelope =
            serde_json::from_str(json).map_err(|e| format!("ws devices json: {e}"))?;
        let previous_id = self.active_id.clone();
        let previous_mode = self.active_state().mode;
        let mut incoming_keys = Vec::with_capacity(env.devices.len());

        for info in env.devices {
            let remote_id = info.effective_id();
            if remote_id.is_empty() {
                continue;
            }
            let key = format!("ws:{remote_id}");
            incoming_keys.push(key.clone());

            let decoded_state = info.state.or_else(|| {
                info.state_hex
                    .as_deref()
                    .and_then(hex_to_bytes)
                    .and_then(|b| decode_state(&b).ok())
            });
            let decoded_telemetry = info.telemetry.or_else(|| {
                info.telemetry_hex
                    .as_deref()
                    .and_then(hex_to_bytes)
                    .and_then(|b| decode_telemetry(&b).ok())
            });

            if let Some(existing) = self.devices.iter_mut().find(|d| d.id == key) {
                if let Some(s) = decoded_state {
                    existing.receive_state(s, now_ms);
                }
                if let BulbBackend::Remote {
                    state, telemetry, ..
                } = &mut existing.backend
                {
                    if let Some(n) = info.name.filter(|_| decoded_state.is_none()) {
                        state.name = BulbName::from_str_trunc(&n);
                    }
                    if let Some(t) = decoded_telemetry {
                        *telemetry = t;
                    }
                }
            } else {
                let label = info
                    .name
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&remote_id);
                let mut dev = BulbDevice::new_remote(&remote_id, label, TransportKind::Ws);
                if let BulbBackend::Remote {
                    state, telemetry, ..
                } = &mut dev.backend
                {
                    if let Some(s) = decoded_state {
                        *state = s;
                    }
                    if let Some(t) = decoded_telemetry {
                        *telemetry = t;
                    }
                }
                self.devices.push(dev);
            }
        }

        // Remove stale WS bulbs no longer listed by server
        self.devices.retain(|d| {
            d.transport() != TransportKind::Ws || incoming_keys.iter().any(|k| k == &d.id)
        });

        if self.select_first_ws {
            if let Some(first_key) = incoming_keys.first() {
                self.select_first_ws = false;
                self.active_id = first_key.clone();
            }
        } else if !self.devices.iter().any(|d| d.id == self.active_id) {
            self.active_id = self.devices[0].id.clone();
        }

        if self.active_id != previous_id || self.active_state().mode != previous_mode {
            self.open_active_mode();
        }
        Ok(incoming_keys.len())
    }

    /// Handle incoming WS `text_result` or `error` envelope from `bulb sim-server`.
    pub fn on_ws_text_result_json(&mut self, json: &str, now_ms: f64) {
        if let Ok(env) = serde_json::from_str::<WsTextResultEnvelope>(json) {
            if let Some(result) = env.result {
                if let Some(remote_id) = env.device_id {
                    let key = format!("ws:{remote_id}");
                    let previous_mode = self.active_state().mode;
                    if let Some(dev) = self.devices.iter_mut().find(|d| d.id == key) {
                        dev.receive_state(result.state, now_ms);
                        if let BulbBackend::Remote { telemetry, .. } = &mut dev.backend {
                            *telemetry = result.telemetry;
                        }
                    }
                    if self.active_id != key {
                        return;
                    }
                    if previous_mode != self.active_state().mode {
                        self.open_active_mode();
                    }
                }
                if let Some(hex) = result.gatt_hex {
                    self.last_gatt_hex = hex;
                }
                self.push_console_log("", &result.message);
                return;
            }
            if let Some(msg) = env.message.or(env.error) {
                self.push_console_log("", &msg);
                return;
            }
        }
        self.push_console_log("", json);
    }

    /// Execute a `bulb_core::text_cmd` line against the active bulb (local sim, BLE, or WS).
    pub fn execute_text_cmd(
        &mut self,
        line: &str,
        now_ms: f64,
    ) -> Result<(TextResult, Option<OutAction>), String> {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            if self.cmd_history.last().map(String::as_str) != Some(trimmed) {
                self.cmd_history.push(trimmed.to_string());
                if self.cmd_history.len() > 64 {
                    self.cmd_history.remove(0);
                }
            }
            self.history_cursor = None;
        }

        let transport = self.active_device().transport();
        if transport == TransportKind::Sim {
            let previous_mode = self.active_state().mode;
            let res = {
                let dev = self.active_device_mut();
                match &mut dev.backend {
                    BulbBackend::LocalSim(sim) => execute_text_on_sim(sim, trimmed)?,
                    BulbBackend::Remote { .. } => unreachable!(),
                }
            };
            if let Some(ref hex) = res.gatt_hex {
                self.last_gatt_hex = hex.clone();
            }
            if self.active_state().mode != previous_mode {
                self.open_active_mode();
            }
            self.push_console_log(trimmed, &res.message);
            return Ok((res, None));
        }

        // BLE or WS remote device
        let state = self.active_state();
        let telemetry = self.active_telemetry();
        let frame = self.active_device().render_frame(now_ms);
        let action = parse_text_command(trimmed, &state)?;

        let mut gatt_hex = None;
        let mut out_action = None;
        let message = match action {
            TextAction::Help => HELP_TEXT.to_string(),
            TextAction::Status => format_status(&state, &telemetry),
            TextAction::Frame => format_frame_grid(&frame),
            TextAction::Patterns => {
                let list: Vec<&str> = BuiltinPattern::ALL.iter().map(|p| p.slug()).collect();
                format!("patterns: {}", list.join(", "))
            }
            TextAction::Presets if transport == TransportKind::Ble => {
                let mut lines = Vec::new();
                for (i, slot) in self.active_device().presets().iter().enumerate() {
                    if slot.occupied {
                        lines.push(format!(
                            "  [{}] {} (bri={})",
                            i + 1,
                            format_mode_brief(&slot.mode),
                            slot.brightness
                        ));
                    } else {
                        lines.push(format!("  [{}] <on bulb>", i + 1));
                    }
                }
                format!("presets:\n{}", lines.join("\n"))
            }
            TextAction::TogglePower => {
                let cmd = Command::SetPower { on: !state.power };
                let (hex, out) = self.dispatch_command(cmd, now_ms)?;
                gatt_hex = Some(hex);
                out_action = out;
                format!(
                    "power -> {}",
                    if self.active_state().power {
                        "ON"
                    } else {
                        "OFF"
                    }
                )
            }
            TextAction::Command(cmd) => {
                let (hex, out) = self.dispatch_command(cmd, now_ms)?;
                if matches!(
                    cmd,
                    Command::SetSolidColor { .. }
                        | Command::SetBuiltinPattern { .. }
                        | Command::SetCustomPattern { .. }
                ) {
                    self.open_active_mode();
                }
                gatt_hex = Some(hex);
                out_action = out;
                format_status(&self.active_state(), &self.active_telemetry())
            }
            TextAction::BleInspect(cmd) => {
                let mut buf = [0u8; MAX_PACKET_LEN];
                let n = encode_command(&cmd, &mut buf).map_err(|e| format!("encode error: {e}"))?;
                let hex = bytes_to_hex(&buf[..n]);
                self.last_gatt_hex = hex.clone();
                gatt_hex = Some(hex.clone());
                format!("gatt ({n} bytes): {hex}")
            }
            // A hub can look up its bulb's presets. Over Bluetooth, bulbs don't report them.
            TextAction::Presets
            | TextAction::SimTickMs(_)
            | TextAction::SimBatteryMv(_)
            | TextAction::SimCharging(_)
            | TextAction::SimButton => {
                if transport == TransportKind::Ws {
                    let device_id = self.active_device().remote_id.clone();
                    out_action = Some(OutAction::WsTextCmd {
                        device_id,
                        line: trimmed.to_string(),
                    });
                    format!("sent to sim-server: {trimmed}")
                } else {
                    return Err("sim commands only apply to local or WS virtual bulbs".to_string());
                }
            }
        };

        let res = TextResult {
            ok: true,
            message: message.clone(),
            gatt_hex,
            state: self.active_state(),
            telemetry: self.active_telemetry(),
            frame: self.active_device().render_frame(now_ms),
        };
        self.push_console_log(trimmed, &message);
        Ok((res, out_action))
    }

    pub fn push_console_log(&mut self, input: &str, response: &str) {
        self.console_dirty = true;
        if !input.is_empty() {
            self.console_lines.push(format!("> {input}"));
        }
        for line in response.lines() {
            self.console_lines.push(line.to_string());
        }
        if self.console_lines.len() > 80 {
            let drain = self.console_lines.len() - 80;
            self.console_lines.drain(..drain);
        }
    }

    /// Helper to get current pattern parameters (from active mode if matching, else defaults).
    pub fn active_pattern_params(&self, pat: BuiltinPattern) -> PatternParams {
        match self.active_state().mode {
            LightMode::Builtin { pattern, params } if pattern == pat => params,
            _ => pat.default_params(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct WsDevicesEnvelope {
    devices: Vec<WsDeviceInfo>,
}

#[derive(Debug, Deserialize)]
struct WsDeviceInfo {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    device_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    state: Option<BulbState>,
    #[serde(default)]
    telemetry: Option<DeviceTelemetry>,
    #[serde(default)]
    state_hex: Option<String>,
    #[serde(default)]
    telemetry_hex: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WsTextResultEnvelope {
    #[serde(default)]
    device_id: Option<String>,
    #[serde(default)]
    result: Option<TextResult>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

impl WsDeviceInfo {
    fn effective_id(&self) -> String {
        self.id
            .clone()
            .or_else(|| self.device_id.clone())
            .unwrap_or_default()
    }
}

/// Decode a lowercase/uppercase hex string into raw bytes.
pub fn hex_to_bytes(hex: &str) -> Option<Vec<u8>> {
    let clean = hex.trim().strip_prefix("0x").unwrap_or(hex.trim());
    if (clean.len() & 1) != 0 {
        return None;
    }
    let bytes = clean.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let mut i = 0;
    while i < bytes.len() {
        let hi = hex_nibble(bytes[i])?;
        let lo = hex_nibble(bytes[i + 1])?;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Kelvin isn't transmitted. Match the RGB tint produced by the temperature slider,
/// allowing the independent white channel to be adjusted separately.
pub fn white_temperature(color: Rgbw) -> Option<u16> {
    if color == Rgbw::BLACK {
        return None;
    }
    let same_tint = |c: Rgbw| (color.r, color.g, color.b) == (c.r, c.g, c.b);
    if same_tint(Rgbw::WARM_WHITE) {
        return Some(2800);
    }
    if same_tint(Rgbw::COOL_WHITE) {
        return Some(6500);
    }
    if let Some(index) = PALETTE_SWATCHES[..3].iter().position(|&c| same_tint(c)) {
        return Some([2400, 3000, 6000][index]);
    }
    (1800..=6500)
        .step_by(50)
        .find(|&k| same_tint(Rgbw::from_kelvin(k)))
}

pub fn rgbw_to_css(c: Rgbw) -> String {
    let (r, g, b) = c.picker_preview();
    format!("rgb({r}, {g}, {b})")
}

pub fn rgbw_hex(c: Rgbw) -> String {
    format!("#{:02X}{:02X}{:02X}{:02X}", c.r, c.g, c.b, c.w)
}

/// Preview CSS color/gradient for a preset slot dot.
pub fn preset_preview_css(slot: &PresetSlot) -> String {
    if !slot.occupied {
        return "transparent".to_string();
    }
    match slot.mode {
        LightMode::Solid { color } => rgbw_to_css(color),
        LightMode::Builtin { pattern, params } => match pattern {
            BuiltinPattern::Rainbow => {
                "conic-gradient(#ff3b30, #ffd60a, #34c759, #0a84ff, #bf5af2, #ff3b30)".to_string()
            }
            BuiltinPattern::Christmas => {
                format!(
                    "linear-gradient(135deg, {} 48%, {} 52%)",
                    rgbw_to_css(params.primary),
                    rgbw_to_css(params.secondary)
                )
            }
            _ => format!(
                "linear-gradient(135deg, {}, {})",
                rgbw_to_css(params.primary),
                rgbw_to_css(params.secondary)
            ),
        },
        LightMode::Custom { custom } => match custom {
            CustomPattern::Sequence { stops, len, .. } => {
                let c0 = rgbw_to_css(stops[0].color);
                let c1 = if len > 1 {
                    rgbw_to_css(stops[1].color)
                } else {
                    c0.clone()
                };
                format!("linear-gradient(135deg, {c0}, {c1})")
            }
            CustomPattern::Paint3x3 { leds, .. } => format!(
                "linear-gradient(135deg, {}, {})",
                rgbw_to_css(leds[4]),
                rgbw_to_css(leds[8])
            ),
        },
        LightMode::Unknown => "#808080".to_string(),
    }
}

/// Short 1-word label for pattern tiles.
pub const fn pattern_label(pattern: BuiltinPattern) -> &'static str {
    match pattern {
        BuiltinPattern::Solid => "Solid",
        BuiltinPattern::Fire => "Fire",
        BuiltinPattern::Candle => "Candle",
        BuiltinPattern::Breathe => "Breathe",
        BuiltinPattern::Twinkle => "Twinkle",
        BuiltinPattern::Rainbow => "Rainbow",
        BuiltinPattern::Aurora => "Aurora",
        BuiltinPattern::Christmas => "Holiday",
        BuiltinPattern::Snowfall => "Snow",
    }
}

pub fn format_hhmm(minute_of_day: u16) -> String {
    let m = minute_of_day % 1440;
    format!("{:02}:{:02}", m / 60, m % 60)
}

pub fn parse_hhmm(s: &str) -> Option<u16> {
    let (hs, ms) = s.trim().split_once(':')?;
    let h: u16 = hs.parse().ok()?;
    let m: u16 = ms.parse().ok()?;
    if h < 24 && m < 60 {
        Some(h * 60 + m)
    } else {
        None
    }
}

pub fn format_countdown(secs: u32) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

pub fn pct_from_u8(v: u8) -> u8 {
    ((v as u16 * 100 + 127) / 255) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use bulb_core::{encode_state, encode_telemetry};

    #[test]
    fn timer_tracks_fractional_frames_and_suspended_tabs() {
        let mut model = AppModel::new(false);
        model.execute_text_cmd("sleep timer 1 fade=0", 0.0).unwrap();
        for _ in 0..3600 {
            model.tick(1000.0 / 60.0);
        }
        assert!(model.active_telemetry().is_sleeping);
        assert_eq!(model.active_telemetry().uptime_secs, 60);
        model.tick(30_000.0);
        assert_eq!(model.active_telemetry().uptime_secs, 90);
    }

    #[test]
    fn capped_console_still_signals_new_output() {
        let mut model = AppModel::new(false);
        for _ in 0..80 {
            model.push_console_log("", "old");
        }
        model.console_dirty = false;
        model.push_console_log("status", "new");
        assert!(model.console_dirty);
        assert_eq!(model.console_lines.len(), 80);
        assert_eq!(model.console_lines.last().unwrap(), "new");
    }

    #[test]
    fn preset_restores_the_white_editor_and_preserves_the_boards_rgb_tint() {
        let mut model = AppModel::new(false);
        let color = Rgbw {
            w: 37,
            ..model.white
        };
        assert_eq!(
            color,
            Rgbw {
                w: 37,
                ..Rgbw::WARM_WHITE
            }
        );
        for command in [
            Command::SetSolidColor { color },
            Command::SavePreset { slot: 7 },
            Command::SetSolidColor {
                color: Rgbw::rgb(12, 80, 49),
            },
        ] {
            model.dispatch_command(command, 0.0).unwrap();
        }
        model.select_device("local-2");
        assert_eq!(model.active_tab, ActiveTab::Patterns);
        model.select_device("local-1");
        assert_eq!(model.active_tab, ActiveTab::Color);
        assert_eq!(model.solid, Rgbw::rgb(12, 80, 49));
        model
            .dispatch_command(Command::RecallPreset { slot: 7 }, 0.0)
            .unwrap();
        assert_eq!(model.active_tab, ActiveTab::White);
        assert_eq!(model.white, color);
    }

    #[test]
    fn default_model_has_two_virtual_bulbs() {
        let m = AppModel::new(true);
        assert_eq!(m.devices.len(), 2);
        assert_eq!(m.devices[0].state().name.as_str(), "Porch Left");
        assert_eq!(m.devices[1].state().name.as_str(), "Tree Top");
        assert_eq!(m.active_id, "local-1");
    }

    #[test]
    fn dispatch_command_routes_through_real_gatt_wire_protocol() {
        let mut m = AppModel::new(true);
        let (hex, out) = m
            .dispatch_command(
                Command::SetBuiltinPattern {
                    pattern: BuiltinPattern::Aurora,
                    params: BuiltinPattern::Aurora.default_params(),
                },
                0.0,
            )
            .unwrap();
        assert!(out.is_none()); // LocalSim handled directly
        assert!(!hex.is_empty());
        assert!(matches!(
            m.active_state().mode,
            LightMode::Builtin {
                pattern: BuiltinPattern::Aurora,
                ..
            }
        ));
    }

    #[test]
    fn text_command_executes_and_ticks_sim() {
        let mut m = AppModel::new(false);
        let (res, out) = m.execute_text_cmd("sleep timer 1m fade=10", 0.0).unwrap();
        assert!(res.ok);
        assert!(out.is_none());
        assert_eq!(res.state.sleep.timer_mins, 1);
        assert_eq!(res.telemetry.sleep_remaining_secs, 60);

        let (res2, _) = m.execute_text_cmd("sim tick 72s", 0.0).unwrap();
        assert!(res2.telemetry.is_sleeping);
        assert!(!res2.state.power);

        let (res3, _) = m.execute_text_cmd("wake", 0.0).unwrap();
        assert!(!res3.telemetry.is_sleeping);
        assert!(res3.state.power);
    }

    #[test]
    fn ws_devices_and_gatt_notifications_decode_cleanly() {
        let mut m = AppModel::new(false);
        let listing = r#"{"type":"devices","devices":[{"id":"sim-1","name":"Eaves West"}]}"#;
        m.on_ws_status(WsStatus::Connected);
        let count = m.on_ws_devices_json(listing, 0.0).unwrap();
        assert_eq!(count, 1);
        assert_eq!(m.active_id, "ws:sim-1");
        assert_eq!(m.active_device().transport(), TransportKind::Ws);
        assert!(m
            .active_device()
            .presets()
            .iter()
            .all(|slot| !slot.occupied));

        // Switching back to local-1 is NOT clobbered by subsequent periodic WS devices broadcasts
        assert!(m.select_device("local-1"));
        m.on_ws_devices_json(listing, 0.0).unwrap();
        assert_eq!(m.active_id, "local-1");
        assert!(m.select_device("ws:sim-1"));

        // Dispatch command over WS produces WsGattWrite using raw remote_id "sim-1"
        let (hex, out) = m
            .dispatch_command(Command::SetBrightness { brightness: 120 }, 100.0)
            .unwrap();
        assert_eq!(
            out,
            Some(OutAction::WsGattWrite {
                device_id: "sim-1".to_string(),
                hex,
            })
        );

        // Simulate incoming gatt_notify for state & telemetry
        let mut sim = VirtualBulb::new("Eaves West");
        sim.apply_command(Command::SetSolidColor {
            color: Rgbw::new(10, 200, 30, 5),
        });
        let mut buf = [0u8; MAX_PACKET_LEN];
        let sn = sim.read_state_gatt(&mut buf).unwrap();
        assert!(m
            .on_gatt_notify(TransportKind::Ws, "sim-1", "state", &buf[..sn], 200.0)
            .unwrap());
        assert_eq!(m.active_state().mode, sim.state.mode);
        assert_eq!(m.active_tab, ActiveTab::Color);

        // Repeated snapshots should leave the editor the user is browsing open.
        m.active_tab = ActiveTab::Custom;
        m.on_gatt_notify(TransportKind::Ws, "sim-1", "state", &buf[..sn], 220.0)
            .unwrap();
        assert_eq!(m.active_tab, ActiveTab::Custom);

        let tn = encode_telemetry(&sim.telemetry(), &mut buf).unwrap();
        assert!(m
            .on_gatt_notify(TransportKind::Ws, "sim-1", "telemetry", &buf[..tn], 200.0)
            .unwrap());
        assert_eq!(m.active_telemetry().battery_mv, sim.telemetry().battery_mv);

        // Verify state encode roundtrip via hex_to_bytes
        let sn2 = encode_state(&sim.state, &mut buf).unwrap();
        let hex_state = bytes_to_hex(&buf[..sn2]);
        assert_eq!(hex_to_bytes(&hex_state).unwrap(), buf[..sn2]);

        // Disconnecting WS removes ws:sim-1 and falls back to local-1
        m.on_ws_status(WsStatus::Disconnected);
        assert_eq!(m.active_id, "local-1");
        assert_eq!(m.devices.len(), 2);

        // A slow reconnect must not redirect the next command to another bulb.
        m.on_ws_status(WsStatus::Connecting);
        assert!(m.select_device("local-2"));
        m.on_ws_status(WsStatus::Connected);
        m.on_ws_devices_json(listing, 0.0).unwrap();
        assert_eq!(m.active_id, "local-2");
    }

    #[test]
    fn ble_connect_and_disconnect_lifecycle() {
        let mut m = AppModel::new(true);
        assert!(m.on_ble_connected("ble-abc", "Mantle Bulb"));
        m.on_ws_status(WsStatus::Connecting);
        assert!(!m.on_ble_connected("ble-abc", "Cached name"));
        m.on_ws_status(WsStatus::Connected);
        m.on_ws_devices_json(
            r#"{"type":"devices","devices":[{"id":"sim-1","name":"Porch Left"}]}"#,
            0.0,
        )
        .unwrap();
        assert_eq!(m.active_device().state().name.as_str(), "Mantle Bulb");
        assert_eq!(m.active_id, "ble:ble-abc");
        assert_eq!(m.active_device().transport(), TransportKind::Ble);

        let (_, out) = m.dispatch_command(Command::Identify, 1000.0).unwrap();
        assert!(matches!(
            out,
            Some(OutAction::BleGattWrite { ref device_id, .. }) if device_id == "ble-abc"
        ));

        m.on_ble_disconnected("ble-abc");
        assert_eq!(m.active_id, "local-1");
    }

    #[test]
    fn ws_text_result_updates_remote_state_and_console() {
        let mut m = AppModel::new(false);
        m.on_ws_status(WsStatus::Connected);
        m.on_ws_devices_json(
            r#"{"type":"devices","devices":[{"id":"sim-1","name":"Porch Left"}]}"#,
            0.0,
        )
        .unwrap();

        let mut sim = VirtualBulb::new("Porch Left");
        let res = execute_text_on_sim(&mut sim, "pattern snowfall speed=160").unwrap();
        let envelope = serde_json::json!({
            "type": "text_result",
            "device_id": "sim-1",
            "result": res,
        })
        .to_string();

        m.on_ws_text_result_json(&envelope, 0.0);
        assert!(matches!(
            m.active_state().mode,
            LightMode::Builtin {
                pattern: BuiltinPattern::Snowfall,
                ..
            }
        ));
        assert!(!m.last_gatt_hex.is_empty());
        assert!(m.console_lines.iter().any(|l| l.contains("snowfall")));

        m.on_ws_text_result_json(r#"{"type":"error","message":"bad cmd"}"#, 0.0);
        assert_eq!(m.console_lines.last().map(String::as_str), Some("bad cmd"));
    }

    #[test]
    fn color_picker_keeps_its_target_on_white_and_preserves_exact_channels() {
        let mut model = AppModel::new(false);
        model.on_ble_connected("bulb", "Bulb");
        model.active_tab = ActiveTab::Color;
        for color in PALETTE_SWATCHES[..3]
            .iter()
            .copied()
            .chain([Rgbw::new(140, 170, 255, 42)])
        {
            let cmd = model.edit_color(color).unwrap();
            model.dispatch_command(cmd, 0.0).unwrap();
            let mut buf = [0; MAX_PACKET_LEN];
            let n = encode_state(&model.active_state(), &mut buf).unwrap();
            model
                .on_gatt_notify(TransportKind::Ble, "bulb", "state", &buf[..n], 1.0)
                .unwrap();
            assert_eq!(model.active_tab, ActiveTab::Color);
            assert_eq!(model.picker_target(), Some((ColorTarget::Solid, color)));
            assert_eq!(model.white, color);
        }
        model.active_tab = ActiveTab::Custom;
        model.build_sub_mode = BuildSubMode::Paint3x3;
        assert!(model.edit_color(Rgbw::BLACK).is_none());
        assert_eq!(model.paint_brush, Rgbw::BLACK);
    }

    #[test]
    fn late_echoes_keep_the_newest_edit_until_the_bulb_confirms_it() {
        let mut m = AppModel::new(false);
        m.on_ble_connected("bulb", "Bulb");
        let snapshot = |m: &AppModel| {
            let mut buf = [0; MAX_PACKET_LEN];
            let n = encode_state(&m.active_state(), &mut buf).unwrap();
            buf[..n].to_vec()
        };
        let notify = |m: &mut AppModel, state: &[u8], now| {
            m.on_gatt_notify(TransportKind::Ble, "bulb", "state", state, now)
                .unwrap();
            m.picker_target()
        };
        let edit = |m: &mut AppModel, w| {
            let cmd = m.edit_color(Rgbw::new(0, 0, 0, w)).unwrap();
            m.dispatch_command(cmd, 0.0).unwrap();
            snapshot(m)
        };
        let pattern = BuiltinPattern::Fire;
        let params = pattern.default_params();
        for target in [ColorTarget::Solid, ColorTarget::Accent] {
            m.active_tab = ActiveTab::Color;
            if target == ColorTarget::Accent {
                m.dispatch_command(Command::SetBuiltinPattern { pattern, params }, 0.0)
                    .unwrap();
                m.active_tab = ActiveTab::Patterns;
                m.pattern_target = Some(target);
            }
            for echo in [200, 100].map(|w| edit(&mut m, w)) {
                let newest = Rgbw::new(0, 0, 0, 100);
                // The second edit is already on screen when the first echo lands.
                assert_eq!(notify(&mut m, &echo, 1.0), Some((target, newest)));
            }
        }

        // A recalled preset outranks the echo of an edit sent before it.
        m.dispatch_command(Command::SavePreset { slot: 0 }, 0.0)
            .unwrap();
        let saved = m.active_state().mode;
        let brightness = 40;
        m.dispatch_command(Command::SetBrightness { brightness }, 0.0)
            .unwrap();
        let before_recall = edit(&mut m, 50);
        m.dispatch_command(Command::RecallPreset { slot: 0 }, 0.0)
            .unwrap();
        let recalled = m.active_state();
        assert_ne!(recalled.brightness, brightness);
        notify(&mut m, &before_recall, 1.0);
        assert_eq!(m.active_state(), recalled);
        // So does a recall of the mode that was just sent.
        let echo = snapshot(&m);
        notify(&mut m, &echo, 1.0);
        m.pattern_target = Some(ColorTarget::Accent);
        let first = edit(&mut m, 50);
        m.dispatch_command(Command::SetBrightness { brightness }, 0.0)
            .unwrap();
        let second = edit(&mut m, 100);
        m.dispatch_command(Command::RecallPreset { slot: 0 }, 0.0)
            .unwrap();
        for echo in [first, second] {
            notify(&mut m, &echo, 1.0);
            assert_eq!(m.active_state(), recalled);
        }

        // Dragging the brightness works the same way.
        let echoes = [200, 30].map(|brightness| {
            m.dispatch_command(Command::SetBrightness { brightness }, 0.0)
                .unwrap();
            snapshot(&m)
        });
        for echo in echoes {
            notify(&mut m, &echo, 1.0);
            assert_eq!(m.active_state().brightness, 30);
        }

        // The bulb's button still works right after a drag that crossed its own path.
        let echoes = [60, 100, 60].map(|brightness| {
            m.dispatch_command(Command::SetBrightness { brightness }, 0.0)
                .unwrap();
            snapshot(&m)
        });
        notify(&mut m, &echoes[2], 1.0);
        let mut pressed = m.active_state();
        pressed.power = false;
        let mut buf = [0; MAX_PACKET_LEN];
        let n = encode_state(&pressed, &mut buf).unwrap();
        notify(&mut m, &buf[..n], 2.0);
        assert_eq!(m.active_state(), pressed);

        // Once the bridge knows that a write was lost, the bulb's state counts right away
        // and any optimistically cached presets are dropped too.
        m.dispatch_command(Command::SavePreset { slot: 0 }, 3.0)
            .unwrap();
        assert!(m.active_device().presets()[0].occupied);
        m.dispatch_command(Command::SetBrightness { brightness: 90 }, 3.0)
            .unwrap();
        m.on_gatt_notify(TransportKind::Ble, "bulb", "reread", &buf[..n], 4.0)
            .unwrap();
        assert_eq!(m.active_state(), pressed);
        assert!(!m.active_device().presets()[0].occupied);
        assert!(m.request_overdue_state(3000.0).is_none());

        // A lost write can't hide the bulb's real state for long. The first state
        // is held back, so the app has to ask for another.
        let confirmed = snapshot(&m);
        notify(&mut m, &confirmed, 1.0);
        m.pattern_target = Some(ColorTarget::Accent);
        edit(&mut m, 25);
        notify(&mut m, &confirmed, 1000.0);
        assert!(m.request_overdue_state(1000.0).is_none());
        assert!(m.request_overdue_state(3000.0).is_some());
        notify(&mut m, &confirmed, 3001.0);
        assert_eq!(m.active_state().mode, saved);

        // An edit that was taken back leaves nothing to ask about.
        for brightness in [1, m.active_state().brightness] {
            m.dispatch_command(Command::SetBrightness { brightness }, 4000.0)
                .unwrap();
        }
        assert!(m.request_overdue_state(7000.0).is_none());
    }

    #[test]
    fn sequence_edits_preserve_durations_and_playhead_follows_the_renderer() {
        let mut m = AppModel::new(false);
        m.active_tab = ActiveTab::Custom;
        m.seq_transition = TransitionMode::Snap;
        m.seq_stops[0].duration_ds = 3;
        m.edit_color(PALETTE_SWATCHES[15]);
        let first = m.seq_stops[0];
        m.insert_step(true);
        m.move_step(1);
        assert_eq!(m.seq_selected, 2);
        assert_eq!(m.seq_stops[2], first);
        m.remove_step();
        for _ in 0..10 {
            m.insert_step(true);
        }
        assert_eq!(m.seq_len, 8);
        m.dispatch_command(
            Command::SetCustomPattern {
                custom: m.current_sequence_pattern(),
            },
            0.0,
        )
        .unwrap();
        assert_eq!(m.preview_step(0.0), Some(0));
        m.tick(300.0);
        assert_eq!(m.preview_step(0.0), Some(1));
        let LightMode::Custom { custom } = m.active_state().mode else {
            panic!()
        };
        assert_eq!(custom, m.current_sequence_pattern());
        for _ in 0..10 {
            m.remove_step();
        }
        assert_eq!((m.seq_len, m.seq_selected, m.seq_stops[0]), (1, 0, first));
    }

    #[test]
    fn formatting_helpers() {
        assert_eq!(format_hhmm(17 * 60), "17:00");
        assert_eq!(parse_hhmm("23:15"), Some(23 * 60 + 15));
        assert_eq!(parse_hhmm("25:00"), None);
        assert_eq!(format_countdown(95), "01:35");
        assert_eq!(format_countdown(3661), "1:01:01");
    }

    #[test]
    fn ble_diagnostics_acknowledgement_clearing_and_device_isolation() {
        let mut packet = vec![1, 0, 1, 3, 1];
        packet.resize(53, 0);

        let mut m = AppModel::new(true);
        assert!(m.active_diagnostics().is_none());
        assert!(!m.has_new_crash());

        m.on_ble_connected("bulb-1", "Mantel");
        assert!(m.active_diagnostics().is_none());
        assert!(!m.has_new_crash());

        assert!(m
            .on_gatt_notify(TransportKind::Ble, "bulb-1", "diagnostics", &packet, 0.0)
            .unwrap());
        let diag = m.active_diagnostics().unwrap().clone();
        assert!(!diag.recovery);
        let token = diag.token.clone().unwrap();
        assert!(diag
            .record
            .as_deref()
            .unwrap()
            .contains("CRASH text withheld"));
        assert!(m.has_new_crash());

        // Switching to simulator does not leak BLE diagnostics.
        assert!(m.select_device("local-1"));
        assert!(m.active_diagnostics().is_none());
        assert!(!m.has_new_crash());
        assert!(m.acknowledge_active_crash().is_none());

        // Acknowledge on bulb-1 only when viewed.
        assert!(m.select_device("ble:bulb-1"));
        assert_eq!(
            m.acknowledge_active_crash(),
            Some(("bulb-1".to_string(), token.clone()))
        );
        assert!(!m.has_new_crash());
        assert!(m.acknowledge_active_crash().is_none());

        // Toggling only recovery bit and adding trailing bytes keeps the same crash acknowledged.
        let mut with_recovery = packet.clone();
        with_recovery[1] = 1;
        with_recovery.extend_from_slice(&[0xfe, 0x02]);
        assert!(m
            .on_gatt_notify(
                TransportKind::Ble,
                "bulb-1",
                "diagnostics",
                &with_recovery,
                1.0
            )
            .unwrap());
        assert!(m.active_diagnostics().unwrap().recovery);
        assert!(!m.has_new_crash());

        // A second bulb with the same name still treats the identical crash packet as new.
        m.on_ble_connected("bulb-2", "Mantel");
        assert!(m
            .on_gatt_notify(TransportKind::Ble, "bulb-2", "diagnostics", &packet, 2.0)
            .unwrap());
        assert!(m.has_new_crash());

        // Malformed or unsupported packets clear live diagnostics without clearing the seen token.
        assert!(m.select_device("ble:bulb-1"));
        for bad in [vec![2, 0, 0], packet[..packet.len() - 1].to_vec(), vec![]] {
            assert!(m
                .on_gatt_notify(TransportKind::Ble, "bulb-1", "diagnostics", &bad, 3.0)
                .unwrap());
            assert!(m.active_diagnostics().is_none());
            assert!(!m.has_new_crash());
        }
        assert!(m
            .on_gatt_notify(TransportKind::Ble, "bulb-1", "diagnostics", &packet, 4.0)
            .unwrap());
        assert!(!m.has_new_crash());

        // A successful no-record read clears the acknowledged token, so a future matching event is new.
        assert!(m
            .on_gatt_notify(TransportKind::Ble, "bulb-1", "diagnostics", &[1, 1, 0], 5.0)
            .unwrap());
        assert_eq!(
            m.active_diagnostics(),
            Some(&BulbDiagnostics {
                recovery: true,
                token: None,
                record: None,
            })
        );
        assert!(!m.has_new_crash());
        assert!(m
            .on_gatt_notify(TransportKind::Ble, "bulb-1", "diagnostics", &packet, 6.0)
            .unwrap());
        assert!(m.has_new_crash());

        // Changing only the event ID marks a new crash after acknowledgement.
        assert!(m.acknowledge_active_crash().is_some());
        assert!(!m.has_new_crash());
        let mut next_event = packet.clone();
        next_event[4] = 2;
        assert!(m
            .on_gatt_notify(
                TransportKind::Ble,
                "bulb-1",
                "diagnostics",
                &next_event,
                7.0
            )
            .unwrap());
        assert!(m.has_new_crash());

        // Disconnecting removes the device and its diagnostics.
        m.on_ble_disconnected("bulb-1");
        assert!(m.ble_diagnostics("bulb-1").is_none());
        // Reconnecting with a seeded storage token remembers the viewed state.
        let next_token = BulbDiagnostics::decode(&next_event).unwrap().token.unwrap();
        m.seed_seen_crash("bulb-1", next_token);
        m.on_ble_connected("bulb-1", "Mantel");
        assert!(m
            .on_gatt_notify(
                TransportKind::Ble,
                "bulb-1",
                "diagnostics",
                &next_event,
                8.0
            )
            .unwrap());
        assert!(!m.has_new_crash());
    }
}
