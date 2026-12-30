//! Complete `no_std`-compatible virtual firmware state machine (`VirtualBulb`).
//!
//! Speaks the exact binary BLE GATT wire protocol so CLI, Web BLE, iOS, and automated tests
//! can exercise the entire stack before physical boards arrive — and so the ESP32-C3 firmware
//! can reuse the exact same state machine logic directly.

use crate::color::Rgbw;
use crate::hardware::{
    battery_current_ma, battery_mv_to_percent, estimate_runtime_mins, estimate_total_current_ma,
    LED_COUNT, MAX_POWER_LIMIT_MA, MIN_POWER_LIMIT_MA,
};
use crate::pattern::PatternEngine;
use crate::protocol::{
    decode_command, encode_frame, encode_state, encode_telemetry, Command, ProtocolError,
};
use crate::state::{
    default_presets, BulbName, BulbState, DeviceTelemetry, LightMode, PresetSlot, PRESET_COUNT,
};

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

/// Net charge current of the simulated charger (mA), and the voltage (uV) at which it stops.
const SIM_CHARGE_MA: u16 = 1_500;
const SIM_FULL_UV: u32 = 4_200_000;
/// Voltage change (uV) of the simulated battery over one full capacity.
const SIM_SPAN_UV: u32 = 1_200_000;

/// Simulated / firmware-equivalent Christmas Bulb runtime state.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct VirtualBulb {
    pub state: BulbState,
    pub presets: [PresetSlot; PRESET_COUNT],
    /// Battery voltage in microvolts for smooth drain/charge integration (e.g. 4_050_000 = 4.05V).
    pub battery_uv: u32,
    /// Fractional microvolt numerator remainder so small ticks (e.g. 16ms at 60fps) don't truncate to 0.
    #[cfg_attr(feature = "serde", serde(default))]
    battery_uv_rem: u64,
    pub charging: bool,
    pub uptime_ms: u64,
    pub sleep_remaining_ms: u64,
    pub fade_total_ms: u64,
    pub fade_remaining_ms: u64,
    pub identify_remaining_ms: u64,
    pub is_sleeping: bool,
    pub clock_synced: bool,
    pub local_minute_of_day: u16,
    clock_ms_acc: u64,
}

impl Default for VirtualBulb {
    fn default() -> Self {
        Self::new("Christmas Bulb")
    }
}

impl VirtualBulb {
    pub fn new(name: &str) -> Self {
        let state = BulbState {
            name: BulbName::from_str_trunc(name),
            ..BulbState::default()
        };
        Self {
            state,
            presets: default_presets(),
            battery_uv: 4_050_000,
            battery_uv_rem: 0,
            charging: false,
            uptime_ms: 0,
            sleep_remaining_ms: 0,
            fade_total_ms: 0,
            fade_remaining_ms: 0,
            identify_remaining_ms: 0,
            is_sleeping: false,
            clock_synced: false,
            local_minute_of_day: 0,
            clock_ms_acc: 0,
        }
    }

    /// Take on what another bulb reported, so an app can show what a command does before that bulb
    /// answers. A report doesn't say what its countdown is for. This takes it for the sleep timer.
    pub fn load_reports(
        &mut self,
        state: BulbState,
        telemetry: &DeviceTelemetry,
        presets: [PresetSlot; PRESET_COUNT],
    ) {
        self.state = state;
        self.presets = presets;
        self.sleep_remaining_ms = u64::from(telemetry.sleep_remaining_secs) * 1000;
        self.is_sleeping = telemetry.is_sleeping;
        self.clock_synced = telemetry.clock_synced;
        self.local_minute_of_day = telemetry.local_minute_of_day;
    }

    /// Copy what a command can change into a bulb's last telemetry. Battery readings stay as the
    /// bulb reported them.
    pub fn update_telemetry(&self, telemetry: &mut DeviceTelemetry) {
        let next = self.telemetry();
        telemetry.sleep_remaining_secs = next.sleep_remaining_secs;
        telemetry.is_sleeping = next.is_sleeping;
        telemetry.clock_synced = next.clock_synced;
        telemetry.local_minute_of_day = next.local_minute_of_day;
    }

    /// Decode and apply a raw BLE GATT Command characteristic write.
    pub fn handle_gatt_write(&mut self, bytes: &[u8]) -> Result<Command, ProtocolError> {
        let cmd = decode_command(bytes)?;
        self.apply_command(cmd);
        Ok(cmd)
    }

    /// Apply a decoded `Command` to the bulb state machine.
    pub fn apply_command(&mut self, cmd: Command) {
        match cmd {
            Command::SetPower { on } => {
                self.state.power = on;
                self.fade_remaining_ms = 0;
                self.fade_total_ms = 0;
                if on {
                    self.is_sleeping = false;
                    self.arm_timer_if_configured();
                } else {
                    self.sleep_remaining_ms = 0;
                }
            }
            Command::SetBrightness { brightness } => {
                self.state.brightness = brightness;
                if brightness > 0 && self.is_sleeping {
                    self.wake_into_active();
                }
            }
            Command::SetSolidColor { color } => {
                self.state.mode = LightMode::Solid { color };
                self.state.active_preset = None;
                self.wake_into_active();
            }
            Command::SetBuiltinPattern { pattern, params } => {
                self.state.mode = LightMode::Builtin { pattern, params };
                self.state.active_preset = None;
                self.wake_into_active();
            }
            Command::SetCustomPattern { custom } => {
                self.state.mode = LightMode::Custom { custom };
                self.state.active_preset = None;
                self.wake_into_active();
            }
            Command::SetSleepConfig { mut sleep } => {
                sleep.timer_mins = sleep.timer_mins.min(1440);
                sleep.fade_out_secs = sleep.fade_out_secs.min(600);
                sleep.schedule.on_minute %= 1440;
                sleep.schedule.off_minute %= 1440;
                self.state.sleep = sleep;
                if self.state.power && !self.is_sleeping && self.fade_remaining_ms == 0 {
                    self.arm_timer_if_configured();
                } else if sleep.timer_mins == 0 {
                    self.sleep_remaining_ms = 0;
                }
            }
            Command::SleepNow { fade_out_secs } => {
                self.begin_sleep(fade_out_secs.min(600));
            }
            Command::Wake => {
                self.wake_into_active();
            }
            Command::SyncClock {
                local_minute_of_day,
                unix_secs,
            } => {
                self.local_minute_of_day = local_minute_of_day % 1440;
                self.clock_ms_acc = (unix_secs % 60) * 1000;
                self.clock_synced = true;
            }
            Command::SetName { name } => {
                if !name.is_empty() {
                    self.state.name = name;
                }
            }
            Command::SavePreset { slot } => {
                if (slot as usize) < PRESET_COUNT {
                    self.presets[slot as usize] = PresetSlot {
                        occupied: true,
                        mode: self.state.mode,
                        brightness: self.state.brightness,
                    };
                    self.state.active_preset = Some(slot);
                }
            }
            Command::RecallPreset { slot } => {
                if (slot as usize) < PRESET_COUNT {
                    let p = self.presets[slot as usize];
                    if p.occupied {
                        self.state.mode = p.mode;
                        self.state.brightness = p.brightness;
                        self.state.active_preset = Some(slot);
                        self.wake_into_active();
                    }
                }
            }
            Command::Identify => {
                if !self.is_sleeping {
                    self.identify_remaining_ms = 1_680; // 6 crisp pulses
                }
            }
            Command::SetPowerLimit { limit_ma } => {
                self.state.power_limit_ma = limit_ma.clamp(MIN_POWER_LIMIT_MA, MAX_POWER_LIMIT_MA);
            }
            Command::SetBatteryCapacity { capacity_mah } => {
                self.state.battery_capacity_mah = capacity_mah.clamp(500, 30_000);
            }
            Command::RequestState => {}
        }
    }

    /// Simulate pressing physical button `SW1` (IO9): wakes from sleep or toggles power.
    pub fn press_button(&mut self) {
        if self.is_sleeping && self.state.sleep.wake_on_button {
            self.wake_into_active();
        } else if !self.is_sleeping {
            let next = !self.state.power;
            self.apply_command(Command::SetPower { on: next });
        }
    }

    /// Override battery voltage (mV) for deterministic simulation and low-battery tests.
    pub fn set_battery_mv(&mut self, mv: u16) {
        self.battery_uv = (mv.clamp(2400, 4250) as u32) * 1000;
        self.battery_uv_rem = 0;
    }

    /// Toggle simulated USB-C BQ25302 charging state.
    pub fn set_charging(&mut self, charging: bool) {
        if self.charging != charging {
            self.battery_uv_rem = 0;
        }
        self.charging = charging;
    }

    /// Current fade scalar (`255` = normal, `0..255` during sleep fade-out, `0` when sleeping).
    pub fn current_fade_scale(&self) -> u8 {
        if self.is_sleeping {
            return 0;
        }
        if self.fade_remaining_ms > 0 && self.fade_total_ms > 0 {
            ((self.fade_remaining_ms.saturating_mul(255)) / self.fade_total_ms).min(255) as u8
        } else {
            255
        }
    }

    /// Render the current 9-LED frame at `self.uptime_ms`.
    pub fn render_frame(&self) -> [Rgbw; LED_COUNT] {
        self.render_frame_at(self.uptime_ms)
    }

    /// Render the 9-LED frame at a specific timestamp `time_ms` (useful for 60fps UI preview).
    pub fn render_frame_at(&self, time_ms: u64) -> [Rgbw; LED_COUNT] {
        PatternEngine::render_frame(
            &self.state,
            time_ms,
            self.identify_remaining_ms > 0,
            self.current_fade_scale(),
        )
    }

    /// Minutes until the simulated charger is done.
    fn full_in_mins(&self) -> u16 {
        let left_uv = u64::from(SIM_FULL_UV.saturating_sub(self.battery_uv));
        let left_mah = left_uv * u64::from(self.state.battery_capacity_mah.max(500));
        (left_mah * 60).div_ceil(u64::from(SIM_SPAN_UV) * u64::from(SIM_CHARGE_MA)) as u16
    }

    /// Compute live `DeviceTelemetry` snapshot.
    pub fn telemetry(&self) -> DeviceTelemetry {
        let mut telemetry = self.telemetry_without_battery_estimates();
        if !self.is_sleeping {
            let led_ma = PatternEngine::average_led_current_ma(&self.state);
            telemetry.estimated_runtime_mins = estimate_runtime_mins(
                telemetry.battery_pct,
                self.state.battery_capacity_mah,
                battery_current_ma(led_ma),
            );
        }
        if self.charging {
            let full_in_mins = self.full_in_mins();
            telemetry.charge_ma = Some(if full_in_mins == 0 { 0 } else { SIM_CHARGE_MA });
            telemetry.full_in_mins = Some(full_in_mins);
        }
        telemetry
    }

    /// Telemetry for firmware, which fills in the estimates from a real battery instead.
    pub fn telemetry_without_battery_estimates(&self) -> DeviceTelemetry {
        let frame = self.render_frame();
        let battery_mv = (self.battery_uv / 1000) as u16;
        let battery_pct = battery_mv_to_percent(battery_mv);
        let estimated_ma = if self.is_sleeping {
            0
        } else {
            estimate_total_current_ma(&frame, self.state.power)
        };
        let sleep_rem_ms = self
            .sleep_remaining_ms
            .saturating_add(self.fade_remaining_ms);
        DeviceTelemetry {
            battery_mv,
            battery_pct,
            charging: self.charging,
            estimated_ma,
            estimated_runtime_mins: u16::MAX,
            standby_runtime: false,
            uptime_secs: (self.uptime_ms / 1000) as u32,
            sleep_remaining_secs: sleep_rem_ms.div_ceil(1000) as u32,
            is_sleeping: self.is_sleeping,
            clock_synced: self.clock_synced,
            local_minute_of_day: self.local_minute_of_day,
            fw_major: 0,
            fw_minor: 1,
            fw_patch: 0,
            hw_rev: 1,
            charge_ma: None,
            full_in_mins: None,
        }
    }

    /// Encode current state into BLE State characteristic bytes.
    pub fn read_state_gatt(&self, out: &mut [u8]) -> Result<usize, ProtocolError> {
        encode_state(&self.state, out)
    }

    /// Encode current telemetry into BLE Telemetry characteristic bytes.
    pub fn read_telemetry_gatt(&self, out: &mut [u8]) -> Result<usize, ProtocolError> {
        encode_telemetry(&self.telemetry(), out)
    }

    /// Encode current 9-LED frame into BLE Frame characteristic bytes (36 bytes).
    pub fn read_frame_gatt(&self, out: &mut [u8]) -> Result<usize, ProtocolError> {
        encode_frame(&self.render_frame(), out)
    }

    /// Advance the virtual bulb clock, sleep timer, fade-out, daily schedule, and battery model.
    pub fn tick(&mut self, delta_ms: u64) {
        if delta_ms == 0 {
            return;
        }
        let mut remaining_ms = delta_ms;
        // Advance wall clock if synced, evaluating every crossed minute so large ticks don't skip schedules
        if self.clock_synced {
            self.clock_ms_acc = self.clock_ms_acc.saturating_add(delta_ms);
            let mins_elapsed = self.clock_ms_acc / 60_000;
            if mins_elapsed > 0 {
                self.clock_ms_acc %= 60_000;
                // Skip full earlier days before stepping the final <=24h window so final schedule state is exact
                let steps = mins_elapsed.min(1440);
                if mins_elapsed > steps {
                    let skip_mins = ((mins_elapsed - steps) % 1440) as u16;
                    self.local_minute_of_day = (self.local_minute_of_day + skip_mins) % 1440;
                }
                for minutes_left in (0..steps).rev() {
                    self.local_minute_of_day = (self.local_minute_of_day + 1) % 1440;
                    let schedule = self.state.sleep.schedule;
                    if schedule.enabled
                        && (self.local_minute_of_day == schedule.on_minute
                            || self.local_minute_of_day == schedule.off_minute)
                    {
                        // Only time after this boundary applies to a newly armed timer or fade.
                        let after_ms = minutes_left * 60_000 + self.clock_ms_acc;
                        self.advance_interval(remaining_ms - after_ms);
                        remaining_ms = after_ms;
                        self.evaluate_schedule();
                    }
                }
            }
        }

        self.advance_interval(remaining_ms);
    }

    fn advance_interval(&mut self, delta_ms: u64) {
        self.uptime_ms = self.uptime_ms.saturating_add(delta_ms);

        // Identify flash timer
        self.identify_remaining_ms = self.identify_remaining_ms.saturating_sub(delta_ms);

        // Handle active fade-out into deep sleep
        if self.fade_remaining_ms > 0 {
            if delta_ms >= self.fade_remaining_ms {
                self.fade_remaining_ms = 0;
                self.fade_total_ms = 0;
                self.enter_deep_sleep();
            } else {
                self.fade_remaining_ms -= delta_ms;
            }
        } else if self.sleep_remaining_ms > 0 {
            // Handle countdown timer
            if delta_ms >= self.sleep_remaining_ms {
                let overflow = delta_ms - self.sleep_remaining_ms;
                self.sleep_remaining_ms = 0;
                self.begin_sleep(self.state.sleep.fade_out_secs);
                if overflow > 0 && self.fade_remaining_ms > 0 {
                    if overflow >= self.fade_remaining_ms {
                        self.fade_remaining_ms = 0;
                        self.fade_total_ms = 0;
                        self.enter_deep_sleep();
                    } else {
                        self.fade_remaining_ms -= overflow;
                    }
                }
            } else {
                self.sleep_remaining_ms -= delta_ms;
            }
        }

        // Realistic battery voltage integration (u128 + remainder prevents 60fps truncation & large-tick wrap)
        if self.charging {
            let cap = self.state.battery_capacity_mah.max(500) as u128;
            let den = cap * 3_600_000;
            let num = SIM_CHARGE_MA as u128 * (delta_ms as u128) * SIM_SPAN_UV as u128
                + (self.battery_uv_rem as u128);
            let delta_uv = (num / den).min(u32::MAX as u128) as u32;
            self.battery_uv_rem = (num % den) as u64;
            // A battery set above the charge limit stays there instead of dropping to it.
            let full_uv = self.battery_uv.max(SIM_FULL_UV);
            self.battery_uv = self.battery_uv.saturating_add(delta_uv).min(full_uv);
        } else if !self.is_sleeping {
            let draw_ma = estimate_total_current_ma(&self.render_frame(), self.state.power) as u128;
            let cap = self.state.battery_capacity_mah.max(500) as u128;
            let den = cap * 3_600_000;
            let num =
                draw_ma * (delta_ms as u128) * SIM_SPAN_UV as u128 + (self.battery_uv_rem as u128);
            let delta_uv = (num / den).min(u32::MAX as u128) as u32;
            self.battery_uv_rem = (num % den) as u64;
            // Likewise, one set below the discharge floor stays there instead of recovering.
            let empty_uv = self.battery_uv.min(2_400_000);
            self.battery_uv = self.battery_uv.saturating_sub(delta_uv).max(empty_uv);

            // Low-battery protection soft sleep cutoff
            let low_mv = self.state.sleep.low_battery_mv;
            if low_mv > 0 && (self.battery_uv / 1000) as u16 <= low_mv {
                self.enter_deep_sleep();
            }
        }
    }

    fn wake_into_active(&mut self) {
        self.is_sleeping = false;
        self.state.power = true;
        self.fade_remaining_ms = 0;
        self.fade_total_ms = 0;
        self.arm_timer_if_configured();
    }

    fn arm_timer_if_configured(&mut self) {
        if self.state.sleep.timer_mins > 0 {
            self.sleep_remaining_ms = (self.state.sleep.timer_mins as u64) * 60_000;
        } else {
            self.sleep_remaining_ms = 0;
        }
    }

    fn begin_sleep(&mut self, fade_out_secs: u16) {
        self.sleep_remaining_ms = 0;
        if fade_out_secs == 0 || !self.state.power || self.is_sleeping {
            self.enter_deep_sleep();
        } else {
            let ms = (fade_out_secs as u64) * 1000;
            self.fade_total_ms = ms;
            self.fade_remaining_ms = ms;
        }
    }

    fn enter_deep_sleep(&mut self) {
        self.identify_remaining_ms = 0;
        self.is_sleeping = true;
        self.state.power = false;
        self.sleep_remaining_ms = 0;
        self.fade_remaining_ms = 0;
        self.fade_total_ms = 0;
    }

    /// Called once per crossed minute, so each boundary applies once a day.
    fn evaluate_schedule(&mut self) {
        let sched = self.state.sleep.schedule;
        let now = self.local_minute_of_day;
        if now == sched.on_minute {
            self.wake_into_active();
        } else if now == sched.off_minute {
            self.begin_sleep(self.state.sleep.fade_out_secs);
        }
    }
}
