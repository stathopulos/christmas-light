//! TPS61023 5 V Boost Power Sequencer & ESP32-C3 Rev A Sleep Policy Engine.
//!
//! ## Power Rail Sequencing (`pcb/controller/controller.kicad_sch`)
//! - `IO6` (`/BOOST_EN`) enables `U5` (`TPS61023`, 5 V output into `C10` + `C14` = 44 µF and `U2` `SN74LV1T34`).
//! - `R14` (100 kΩ) pulls `/BOOST_EN` LOW whenever `IO6` is tri-stated (reset / deep sleep).
//! - Safe turn-on: keep `IO7` (`LED_DATA`) LOW -> assert `BOOST_EN = HIGH` -> wait `BOOST_SETTLE_MS` (8 ms)
//!   for `TPS61023` soft-start and `SKC6812RGBW-WS` power-on reset -> start transmitting frames.
//! - Safe turn-off: flush an all-black frame -> drive `IO7` LOW -> wait `BOOST_SHUTDOWN_SETTLE_MS` (2 ms)
//!   -> deassert `BOOST_EN = LOW`.
//!
//! ## ESP32-C3 Rev A Sleep Hardware Constraint
//! On the ESP32-C3, only `GPIO0..=GPIO5` are RTC low-power wake pads. `SW1` is routed to `GPIO9`.
//! So the sequencer selects **Light Sleep**, where `SW1` wakes the chip. [`crate::standby`] decides
//! when. Only a low battery needs **Deep Sleep** (~45–50 µA, timer or `SW2` wake).

use bulb_core::SleepConfig;

use crate::hal::SleepMode;

/// Time in ms to wait after asserting `BOOST_EN = HIGH` before driving SK6812 data.
/// Covers TPS61023 ~1 ms soft-start + 44 µF charge + SKC6812RGBW-WS power-on reset margin.
pub const BOOST_SETTLE_MS: u64 = 8;

/// Brief dwell after sending a black frame + pulling `IO7` LOW before cutting `BOOST_EN`.
pub const BOOST_SHUTDOWN_DWELL_MS: u64 = 2;

/// Manual override mode for hardware test (`hw boost on|off|auto`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BoostOverride {
    #[default]
    Auto,
    ForceOn,
    ForceOff,
}

/// Internal state of the 5 V boost rail sequencer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoostRailState {
    Off,
    /// `BOOST_EN` asserted HIGH at `enabled_at_ms`; waiting `BOOST_SETTLE_MS` before LED TX.
    Starting {
        enabled_at_ms: u64,
    },
    /// Rail settled and ready for LED SPI-DMA frames.
    Ready,
    /// Black frame sent and `IO7` forced LOW at `blackout_at_ms`; waiting before `BOOST_EN = LOW`.
    ShuttingDown {
        blackout_at_ms: u64,
    },
}

/// Actions requested by [`PowerSequencer::step`] for the runtime to execute on the HAL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    None,
    /// Ensure `IO7` is LOW, then assert `BOOST_EN = HIGH`.
    EnableBoost,
    /// Send a black LED frame, then drive `IO7` LOW.
    BlackoutBeforeBoostOff,
    /// Ensure `IO7` is LOW, then deassert `BOOST_EN = LOW`.
    DisableBoost,
}

/// Deterministic state machine guarding the TPS61023 5 V rail and LED data enable sequence.
#[derive(Debug, Clone)]
pub struct PowerSequencer {
    state: BoostRailState,
    override_mode: BoostOverride,
}

impl Default for PowerSequencer {
    fn default() -> Self {
        Self::new()
    }
}

impl PowerSequencer {
    pub const fn new() -> Self {
        Self {
            state: BoostRailState::Off,
            override_mode: BoostOverride::Auto,
        }
    }

    pub const fn state(&self) -> BoostRailState {
        self.state
    }

    pub const fn override_mode(&self) -> BoostOverride {
        self.override_mode
    }

    pub fn set_override(&mut self, mode: BoostOverride) {
        self.override_mode = mode;
    }

    /// True strictly when the 5 V rail is settled and safe to clock SK6812 data onto `IO7`.
    pub const fn can_transmit_leds(&self) -> bool {
        matches!(self.state, BoostRailState::Ready)
    }

    /// True when the 5 V rail is completely powered down (safe to enter sleep).
    pub const fn is_rail_off(&self) -> bool {
        matches!(self.state, BoostRailState::Off)
    }

    /// Advance the boost rail sequencer toward `need_leds_powered`.
    /// When `low_battery_cutoff` is true, the boost rail is forced off regardless of manual override.
    pub fn step(
        &mut self,
        need_leds_powered: bool,
        low_battery_cutoff: bool,
        now_ms: u64,
    ) -> PowerAction {
        let want_on = if low_battery_cutoff {
            false
        } else {
            match self.override_mode {
                BoostOverride::Auto => need_leds_powered,
                BoostOverride::ForceOn => true,
                BoostOverride::ForceOff => false,
            }
        };

        match self.state {
            BoostRailState::Off => {
                if want_on {
                    self.state = BoostRailState::Starting {
                        enabled_at_ms: now_ms,
                    };
                    PowerAction::EnableBoost
                } else {
                    PowerAction::None
                }
            }
            BoostRailState::Starting { enabled_at_ms } => {
                if !want_on {
                    self.state = BoostRailState::Off;
                    PowerAction::DisableBoost
                } else if now_ms.saturating_sub(enabled_at_ms) >= BOOST_SETTLE_MS {
                    self.state = BoostRailState::Ready;
                    PowerAction::None
                } else {
                    PowerAction::None
                }
            }
            BoostRailState::Ready => {
                if !want_on {
                    self.state = BoostRailState::ShuttingDown {
                        blackout_at_ms: now_ms,
                    };
                    PowerAction::BlackoutBeforeBoostOff
                } else {
                    PowerAction::None
                }
            }
            BoostRailState::ShuttingDown { blackout_at_ms } => {
                if want_on {
                    // Boost is still physically on, so we can resume immediately!
                    self.state = BoostRailState::Ready;
                    PowerAction::None
                } else if now_ms.saturating_sub(blackout_at_ms) >= BOOST_SHUTDOWN_DWELL_MS {
                    self.state = BoostRailState::Off;
                    PowerAction::DisableBoost
                } else {
                    PowerAction::None
                }
            }
        }
    }
}

/// Select the appropriate ESP32-C3 Rev A sleep mode and wake duration.
pub fn select_sleep_mode(
    cfg: &SleepConfig,
    clock_synced: bool,
    local_minute_of_day: u16,
    sub_minute_ms: u16,
    low_battery_cutoff: bool,
) -> SleepMode {
    if low_battery_cutoff {
        // Emergency Li-ion protection: always enter lowest-power deep sleep.
        // Wake periodically (every 30 min) only to re-check if battery recovered via charger.
        return SleepMode::Deep {
            wake_after_ms: Some(30 * 60 * 1000),
            low_battery_cutoff: true,
        };
    }

    // Rev A: SW1 is on GPIO9 (non-RTC pad), so only Light Sleep notices the button. Waking from Deep
    // Sleep is also a restart, which can flash the LEDs. Report the effective 10-minute standby cap.
    let next = compute_next_wake_ms(cfg, clock_synced, local_minute_of_day, sub_minute_ms);
    let max_ms = crate::standby::MAX_WAKE_INTERVAL_MS;
    SleepMode::Light {
        wake_after_ms: Some(next.map_or(max_ms, |ms| ms.min(max_ms))),
    }
}

/// Compute the RTC timer wake interval (ms) until the next enabled daily schedule `on_minute`.
pub fn compute_schedule_wake_ms(
    cfg: &SleepConfig,
    clock_synced: bool,
    local_minute_of_day: u16,
    sub_minute_ms: u16,
) -> Option<u64> {
    if !(clock_synced && cfg.schedule.enabled) {
        return None;
    }
    let now = local_minute_of_day % 1440;
    let target = cfg.schedule.on_minute % 1440;
    let delta_mins = if target > now {
        (target - now) as u64
    } else {
        (1440 - now + target) as u64
    };
    let sub_ms = (sub_minute_ms as u64) % 60_000;
    Some((delta_mins * 60_000).saturating_sub(sub_ms))
}

/// Compute the earliest RTC timer wake interval (ms) from daily schedule + periodic BLE wake window.
pub fn compute_next_wake_ms(
    cfg: &SleepConfig,
    clock_synced: bool,
    local_minute_of_day: u16,
    sub_minute_ms: u16,
) -> Option<u64> {
    let ble_ms =
        (cfg.ble_wake_interval_secs > 0).then(|| u64::from(cfg.ble_wake_interval_secs) * 1000);
    let sched_ms = compute_schedule_wake_ms(cfg, clock_synced, local_minute_of_day, sub_minute_ms);
    match (ble_ms, sched_ms) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bulb_core::DailySchedule;

    #[test]
    fn enforces_boost_settle_and_blackout_before_shutdown() {
        let mut seq = PowerSequencer::new();
        assert!(!seq.can_transmit_leds());
        assert_eq!(seq.step(true, false, 100), PowerAction::EnableBoost);
        assert!(!seq.can_transmit_leds());
        assert_eq!(seq.step(true, false, 105), PowerAction::None);
        assert!(!seq.can_transmit_leds());
        assert_eq!(seq.step(true, false, 108), PowerAction::None);
        assert!(seq.can_transmit_leds());

        // Turn off must blackout first, then disable boost after dwell
        assert_eq!(
            seq.step(false, false, 200),
            PowerAction::BlackoutBeforeBoostOff
        );
        assert!(!seq.can_transmit_leds());
        assert_eq!(seq.step(false, false, 201), PowerAction::None);
        assert_eq!(seq.step(false, false, 202), PowerAction::DisableBoost);
        assert!(seq.is_rail_off());
    }

    #[test]
    fn selects_light_sleep_for_gpio9_button_wake_and_deep_sleep_for_low_batt() {
        let mut cfg = SleepConfig {
            ble_wake_interval_secs: 30,
            ..SleepConfig::default()
        };
        let mode = select_sleep_mode(&cfg, false, 0, 0, false);
        assert_eq!(
            mode,
            SleepMode::Light {
                wake_after_ms: Some(30_000),
            }
        );

        // Low battery always overrides to Deep Sleep
        let mode_low = select_sleep_mode(&cfg, false, 0, 0, true);
        assert!(matches!(
            mode_low,
            SleepMode::Deep {
                low_battery_cutoff: true,
                ..
            }
        ));

        // Schedule wake wraps cleanly across midnight, while Light Sleep reports the 10-minute cap.
        cfg.wake_on_button = false;
        cfg.ble_wake_interval_secs = 0;
        cfg.schedule = DailySchedule {
            enabled: true,
            on_minute: 7 * 60, // 07:00
            off_minute: 23 * 60,
        };
        assert_eq!(
            compute_next_wake_ms(&cfg, true, 23 * 60 + 30, 0),
            Some((7 * 60 + 30) * 60_000)
        );
        let mode_sched = select_sleep_mode(&cfg, true, 23 * 60 + 30, 0, false);
        assert_eq!(
            mode_sched,
            SleepMode::Light {
                wake_after_ms: Some(crate::standby::MAX_WAKE_INTERVAL_MS),
            }
        );
        // Without a schedule or BLE wake interval, Light Sleep still caps at 10 minutes.
        cfg.schedule.enabled = false;
        assert_eq!(
            select_sleep_mode(&cfg, false, 0, 0, false),
            SleepMode::Light {
                wake_after_ms: Some(crate::standby::MAX_WAKE_INTERVAL_MS),
            }
        );
        cfg.schedule.enabled = true;

        // Sub-minute remainder is subtracted so sleeping at 16:59:55 for 17:00 wakes in 5 s.
        cfg.schedule.on_minute = 17 * 60;
        assert_eq!(
            compute_next_wake_ms(&cfg, true, 16 * 60 + 59, 55_000),
            Some(5_000)
        );
    }

    #[test]
    fn low_battery_cutoff_overrides_force_on() {
        let mut seq = PowerSequencer::new();
        seq.set_override(BoostOverride::ForceOn);
        assert_eq!(seq.step(false, false, 0), PowerAction::EnableBoost);
        assert_eq!(seq.step(false, false, BOOST_SETTLE_MS), PowerAction::None);
        assert!(seq.can_transmit_leds());

        // Low-battery cutoff forces blackout + disable even with ForceOn active.
        assert_eq!(
            seq.step(true, true, 20),
            PowerAction::BlackoutBeforeBoostOff
        );
        assert_eq!(
            seq.step(true, true, 20 + BOOST_SHUTDOWN_DWELL_MS),
            PowerAction::DisableBoost
        );
        assert!(seq.is_rail_off());
    }
}
