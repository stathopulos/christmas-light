//! The state machine of a bulb: what commands, timers, the schedule and the clock do to the light.
//!
//! The firmware runs this same code. On its own, with a simulated battery, it stands in for a bulb
//! in the apps, the CLI and tests.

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

const MS_PER_MINUTE: u64 = 60_000;
const MINUTES_PER_DAY: u16 = 24 * 60;
/// The longest jump of the clock that still counts as a correction. A bulb's own clock drifts by
/// less than this between two visits from an app, and a new time zone is further away.
const MAX_CLOCK_CORRECTION_MS: u64 = 10 * MS_PER_MINUTE;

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
    /// Milliseconds since the start of that minute.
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
                let minute = local_minute_of_day % MINUTES_PER_DAY;
                let ms = (unix_secs % 60) * 1000;
                self.catch_up_with_clock(u64::from(minute) * MS_PER_MINUTE + ms);
                self.local_minute_of_day = minute;
                self.clock_ms_acc = ms;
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
            estimate_total_current_ma(&frame)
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

    /// Local time in milliseconds since midnight, if the bulb knows it.
    pub fn clock_ms_of_day(&self) -> Option<u32> {
        self.clock_synced.then(|| {
            u32::from(self.local_minute_of_day) * MS_PER_MINUTE as u32 + self.clock_ms_acc as u32
        })
    }

    /// Milliseconds since the last full minute.
    pub fn sub_minute_ms(&self) -> u16 {
        self.clock_ms_acc as u16
    }

    /// Let time pass for the clock, the daily schedule, timers and the simulated battery.
    pub fn tick(&mut self, delta_ms: u64) {
        self.pass(delta_ms, true);
    }

    /// Like [`Self::tick`], for firmware that measures a real battery.
    pub fn tick_without_battery(&mut self, delta_ms: u64) {
        self.pass(delta_ms, false);
    }

    fn pass(&mut self, delta_ms: u64, battery: bool) {
        let mut remaining_ms = delta_ms;
        if self.clock_synced {
            self.clock_ms_acc = self.clock_ms_acc.saturating_add(delta_ms);
            let minutes = self.clock_ms_acc / MS_PER_MINUTE;
            self.clock_ms_acc %= MS_PER_MINUTE;
            // Every minute counts for the schedule, but the last day decides how it ends.
            let day = u64::from(MINUTES_PER_DAY);
            let steps = minutes.min(day);
            let skipped = ((minutes - steps) % day) as u16;
            self.local_minute_of_day = (self.local_minute_of_day + skipped) % MINUTES_PER_DAY;
            for minutes_left in (0..steps).rev() {
                if self.next_minute_is_scheduled() {
                    // Only time after this boundary applies to a newly armed timer or fade.
                    let after_ms = minutes_left * MS_PER_MINUTE + self.clock_ms_acc;
                    self.advance_interval(remaining_ms - after_ms, battery);
                    remaining_ms = after_ms;
                    self.apply_schedule();
                }
            }
        }
        self.advance_interval(remaining_ms, battery);
    }

    fn advance_interval(&mut self, mut left_ms: u64, battery: bool) {
        // Stop where a timer or fade ends, because the battery drains at another rate from there.
        while left_ms > 0 {
            let step_ms = match (self.fade_remaining_ms, self.sleep_remaining_ms) {
                (0, 0) => left_ms,
                (0, timer_ms) => left_ms.min(timer_ms),
                (fade_ms, _) => left_ms.min(fade_ms),
            };
            left_ms -= step_ms;
            self.uptime_ms = self.uptime_ms.saturating_add(step_ms);
            self.identify_remaining_ms = self.identify_remaining_ms.saturating_sub(step_ms);
            if battery {
                self.use_battery(step_ms);
            }
            if self.fade_remaining_ms > 0 {
                self.fade_remaining_ms -= step_ms;
                if self.fade_remaining_ms == 0 {
                    self.enter_deep_sleep();
                }
            } else if self.sleep_remaining_ms > 0 {
                self.sleep_remaining_ms -= step_ms;
                if self.sleep_remaining_ms == 0 {
                    self.begin_sleep(self.state.sleep.fade_out_secs);
                }
            }
        }
    }

    fn use_battery(&mut self, delta_ms: u64) {
        if self.charging {
            let uv = self.battery_change_uv(SIM_CHARGE_MA, delta_ms);
            // A battery set above the charge limit stays there instead of dropping to it.
            let full_uv = self.battery_uv.max(SIM_FULL_UV);
            self.battery_uv = self.battery_uv.saturating_add(uv).min(full_uv);
        } else if !self.is_sleeping {
            let draw_ma = estimate_total_current_ma(&self.render_frame());
            let uv = self.battery_change_uv(draw_ma, delta_ms);
            // Likewise, one set below the discharge floor stays there instead of recovering.
            let empty_uv = self.battery_uv.min(2_400_000);
            self.battery_uv = self.battery_uv.saturating_sub(uv).max(empty_uv);

            let low_mv = self.state.sleep.low_battery_mv;
            if low_mv > 0 && (self.battery_uv / 1000) as u16 <= low_mv {
                self.enter_deep_sleep();
            }
        }
    }

    /// How far a current moves the voltage. The remainder counts next time, so that many short
    /// steps add up to the same as a long one.
    fn battery_change_uv(&mut self, ma: u16, delta_ms: u64) -> u32 {
        let full = u128::from(self.state.battery_capacity_mah.max(500)) * 3_600_000;
        let moved = u128::from(ma) * u128::from(delta_ms) * u128::from(SIM_SPAN_UV)
            + u128::from(self.battery_uv_rem);
        self.battery_uv_rem = (moved % full) as u64;
        (moved / full).min(u128::from(u32::MAX)) as u32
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
        let ms = u64::from(fade_out_secs) * 1000;
        let left_ms = self.fade_remaining_ms;
        if ms == 0 || !self.state.power || self.is_sleeping {
            self.enter_deep_sleep();
        } else if left_ms == 0 {
            self.fade_total_ms = ms;
            self.fade_remaining_ms = ms;
        } else if ms < left_ms {
            // Finish sooner, starting from the brightness that the fade has reached.
            self.fade_total_ms = self.fade_total_ms.saturating_mul(ms).div_ceil(left_ms);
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

    /// Catch up with the schedule if the clock is about to be corrected to a time slightly ahead, so
    /// that a switching time in between isn't lost.
    fn catch_up_with_clock(&mut self, next_ms: u64) {
        let Some(now_ms) = self.clock_ms_of_day().map(u64::from) else {
            return;
        };
        let day_ms = u64::from(MINUTES_PER_DAY) * MS_PER_MINUTE;
        let ahead_ms = (next_ms + day_ms - now_ms) % day_ms;
        if ahead_ms <= MAX_CLOCK_CORRECTION_MS {
            for _ in 0..(self.clock_ms_acc + ahead_ms) / MS_PER_MINUTE {
                if self.next_minute_is_scheduled() {
                    self.apply_schedule();
                }
            }
        }
    }

    /// Move the clock to the next minute. Returns whether the schedule has something for it.
    fn next_minute_is_scheduled(&mut self) -> bool {
        self.local_minute_of_day = (self.local_minute_of_day + 1) % MINUTES_PER_DAY;
        let schedule = self.state.sleep.schedule;
        schedule.enabled
            && [schedule.on_minute, schedule.off_minute].contains(&self.local_minute_of_day)
    }

    fn apply_schedule(&mut self) {
        if self.local_minute_of_day == self.state.sleep.schedule.on_minute {
            self.wake_into_active();
        } else {
            self.begin_sleep(self.state.sleep.fade_out_secs);
        }
    }
}
