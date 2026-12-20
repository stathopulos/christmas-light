//! Battery voltage monitoring, RC-safe ADC filtering, charging heuristic, and low-battery hysteresis.
//!
//! ## Rev A Hardware Circuit (`pcb/controller/controller.kicad_sch`)
//! - `R16` (1 MΩ) from `+BATT` to `/VBATT_ADC` (`IO4` / `ADC1_CH4`)
//! - `R15` (1 MΩ) from `/VBATT_ADC` to `GND` (2:1 divider, `V_batt = 2 * V_adc`)
//! - `C15` (100 nF) from `/VBATT_ADC` to `GND` (`R_th = 500 kΩ`, `τ = 50 ms`)
//!
//! Sampling at `1 Hz` (`ADC_SAMPLE_INTERVAL_MS = 1000`) gives `20 τ` between samples so
//! `C15` fully recharges and SAR ADC input capacitance causes negligible droop.
//!
//! ## Charging Detection Note (Rev A)
//! On Rev A, `BQ25302` (`U1`) `STAT` drives LED `D3` only and is not connected to an ESP32-C3
//! GPIO, nor is `VBUS`. Therefore the firmware combines:
//! 1. Optional USB Serial/JTAG host connection hint (`usb_connected`), and
//! 2. Sustained positive battery voltage slope (`+25 mV` over >= 15 s) while active,
//!    while conservatively avoiding false positives from LED turn-off rebound.

use bulb_core::{adc_mv_to_battery_mv, battery_mv_to_percent};

/// Minimum interval between ADC1_CH4 samples in ms (`20x` the 50 ms RC time constant of R15||R16 + C15).
pub const ADC_SAMPLE_INTERVAL_MS: u64 = 1_000;

/// Number of consecutive low-battery samples required before asserting low-battery cutoff.
/// Prevents false shutdowns during brief high-current LED transients or ADC noise.
pub const LOW_BATT_DEBOUNCE_SAMPLES: u8 = 5;

/// Hysteresis margin in mV above `low_battery_mv` required to clear low-battery warning.
pub const LOW_BATT_HYSTERESIS_MV: u16 = 120;

/// Valid plausible battery pack voltage range (mV) for sanity / test checking.
pub const BATT_PLAUSIBLE_MIN_MV: u16 = 2_400;
pub const BATT_PLAUSIBLE_MAX_MV: u16 = 4_350;

/// Filtered battery telemetry snapshot produced by [`BatteryMonitor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatteryReading {
    /// Most recent raw calibrated ADC pin reading on IO4 (mV).
    pub last_adc_mv: u16,
    /// Filtered battery pack voltage after 2:1 divider + trim (mV).
    pub battery_mv: u16,
    /// Estimated Li-ion state of charge (0..=100%).
    pub battery_pct: u8,
    /// Best-effort charging indicator (USB host or positive voltage rise trend).
    pub charging_detected: bool,
    /// True once `battery_mv <= low_battery_mv` for `LOW_BATT_DEBOUNCE_SAMPLES` consecutive samples.
    pub low_battery_cutoff: bool,
    /// True if the most recent ADC conversion succeeded.
    pub last_sample_ok: bool,
    /// Total valid samples taken since boot.
    pub sample_count: u32,
}

/// Stateful median-5 + EMA battery ADC monitor.
#[derive(Debug, Clone)]
pub struct BatteryMonitor {
    /// Ring buffer of the last 5 converted battery mV readings for spike rejection.
    window: [u16; 5],
    window_len: usize,
    window_pos: usize,
    /// Fixed-point EMA (`mv * 16`) for smooth voltage readout.
    ema_fp4: u32,
    last_adc_mv: u16,
    /// Optional per-board linear trim in parts-per-thousand (`1000` = unity, `850..=1150`).
    gain_permille: u16,
    /// Consecutive samples at or below the configured low-battery cutoff threshold.
    low_streak: u8,
    low_cutoff_latched: bool,
    /// Charging trend tracker: baseline voltage sampled every 15s + peak decay clearing.
    trend_ref_mv: u16,
    trend_ref_ms: u64,
    trend_peak_mv: u16,
    trend_last_rise_ms: u64,
    trend_charging: bool,
    last_sample_ms: Option<u64>,
    last_sample_ok: bool,
    sample_count: u32,
}

impl Default for BatteryMonitor {
    fn default() -> Self {
        Self::new(1000)
    }
}

impl BatteryMonitor {
    /// Create a new monitor with optional calibration gain trim (`1000` = 1.000x).
    pub const fn new(gain_permille: u16) -> Self {
        let clamped = if gain_permille < 850 {
            850
        } else if gain_permille > 1150 {
            1150
        } else {
            gain_permille
        };
        Self {
            window: [4050; 5],
            window_len: 0,
            window_pos: 0,
            ema_fp4: 4050 << 4,
            last_adc_mv: 2025,
            gain_permille: clamped,
            low_streak: 0,
            low_cutoff_latched: false,
            trend_ref_mv: 4050,
            trend_ref_ms: 0,
            trend_peak_mv: 4050,
            trend_last_rise_ms: 0,
            trend_charging: false,
            last_sample_ms: None,
            last_sample_ok: false,
            sample_count: 0,
        }
    }

    pub const fn gain_permille(&self) -> u16 {
        self.gain_permille
    }

    pub fn set_gain_permille(&mut self, gain_permille: u16) {
        self.gain_permille = gain_permille.clamp(850, 1150);
    }

    /// Returns `true` when enough time has elapsed (`>= ADC_SAMPLE_INTERVAL_MS`) to sample `IO4`
    /// without loading the 500 kΩ / 100 nF RC filter.
    pub fn should_sample(&self, now_ms: u64) -> bool {
        match self.last_sample_ms {
            None => true,
            Some(prev) => now_ms.saturating_sub(prev) >= ADC_SAMPLE_INTERVAL_MS,
        }
    }

    /// Push a calibrated ADC pin reading (`adc_mv` on IO4, before 2:1 scaling).
    pub fn push_sample(
        &mut self,
        adc_mv: u16,
        now_ms: u64,
        low_battery_mv: u16,
        usb_connected: bool,
    ) -> BatteryReading {
        self.last_adc_mv = adc_mv;
        self.last_sample_ms = Some(now_ms);
        self.last_sample_ok = true;
        self.sample_count = self.sample_count.saturating_add(1);

        let raw_batt_mv = adc_mv_to_battery_mv(adc_mv);
        let trimmed_mv = (((raw_batt_mv as u32) * (self.gain_permille as u32) + 500) / 1000)
            .min(u16::MAX as u32) as u16;

        self.window[self.window_pos] = trimmed_mv;
        self.window_pos = (self.window_pos + 1) % self.window.len();
        if self.window_len < self.window.len() {
            self.window_len += 1;
        }

        let median = median_of(&self.window[..self.window_len]);
        if self.sample_count == 1 {
            self.ema_fp4 = (median as u32) << 4;
            self.trend_ref_mv = median;
            self.trend_ref_ms = now_ms;
            self.trend_peak_mv = median;
            self.trend_last_rise_ms = now_ms;
        } else {
            // alpha = 1/4 => fast enough to track real sag/charge, smooth against LSB jitter
            let target = (median as u32) << 4;
            self.ema_fp4 = (self.ema_fp4 * 3 + target + 2) / 4;
        }

        let filtered_mv = ((self.ema_fp4 + 8) >> 4) as u16;

        // Charging trend detection over 15-second windows, with peak-drop and flat-timeout clearing
        // so load-sag rebound or slow real-world discharge (~0.7 mV / 15 s) never latches forever.
        if self.trend_charging {
            if filtered_mv >= self.trend_peak_mv.saturating_add(5) {
                self.trend_peak_mv = filtered_mv;
                self.trend_last_rise_ms = now_ms;
            } else if filtered_mv.saturating_add(15) <= self.trend_peak_mv
                || (filtered_mv < 4_150
                    && now_ms.saturating_sub(self.trend_last_rise_ms) >= 120_000)
            {
                self.trend_charging = false;
            }
        }
        if now_ms.saturating_sub(self.trend_ref_ms) >= 15_000 {
            if !self.trend_charging && filtered_mv >= self.trend_ref_mv.saturating_add(25) {
                self.trend_charging = true;
                self.trend_peak_mv = filtered_mv;
                self.trend_last_rise_ms = now_ms;
            }
            self.trend_ref_mv = filtered_mv;
            self.trend_ref_ms = now_ms;
        }

        // Low-battery debounce + hysteresis.
        // Never allow heuristic `trend_charging` to suppress low-battery cell protection; only
        // live USB host attachment suppresses cutoff (and disables when `low_battery_mv == 0`).
        if low_battery_mv == 0 || usb_connected {
            self.low_streak = 0;
            self.low_cutoff_latched = false;
        } else if filtered_mv <= low_battery_mv {
            self.trend_charging = false;
            self.low_streak = self.low_streak.saturating_add(1);
            if self.low_streak >= LOW_BATT_DEBOUNCE_SAMPLES {
                self.low_cutoff_latched = true;
            }
        } else if filtered_mv >= low_battery_mv.saturating_add(LOW_BATT_HYSTERESIS_MV) {
            self.low_streak = 0;
            self.low_cutoff_latched = false;
        } else {
            // Inside hysteresis band: keep latched state, decay streak slowly
            self.low_streak = self.low_streak.saturating_sub(1);
        }

        self.reading(usb_connected)
    }

    /// Return the latest reading without taking a new sample.
    pub fn reading(&self, usb_connected: bool) -> BatteryReading {
        let battery_mv = ((self.ema_fp4 + 8) >> 4) as u16;
        BatteryReading {
            last_adc_mv: self.last_adc_mv,
            battery_mv,
            battery_pct: battery_mv_to_percent(battery_mv),
            charging_detected: usb_connected || self.trend_charging,
            low_battery_cutoff: self.low_cutoff_latched,
            last_sample_ok: self.last_sample_ok,
            sample_count: self.sample_count,
        }
    }

    /// Reset low-battery cutoff latch (only on USB attachment, verified voltage recovery,
    /// or explicit cutoff threshold reconfiguration).
    pub fn clear_low_cutoff(&mut self) {
        self.low_streak = 0;
        self.low_cutoff_latched = false;
    }

    /// Immediately re-latch low-battery cutoff (used when waking from low-battery deep sleep
    /// with the cell still below recovery hysteresis).
    pub fn latch_low_cutoff(&mut self) {
        self.low_streak = LOW_BATT_DEBOUNCE_SAMPLES;
        self.low_cutoff_latched = true;
    }

    /// Record a failed ADC read timestamp so retries still honor the 1 Hz RC filter spacing.
    pub fn record_sample_error(&mut self, now_ms: u64) {
        self.last_sample_ms = Some(now_ms);
        self.last_sample_ok = false;
    }
}

fn median_of(slice: &[u16]) -> u16 {
    let mut buf = [0u16; 5];
    let n = slice.len().min(5);
    if n == 0 {
        return 0;
    }
    let mut i = 0;
    while i < n {
        buf[i] = slice[i];
        i += 1;
    }
    // Insertion sort on <= 5 elements (no_std, zero alloc)
    let mut j = 1;
    while j < n {
        let key = buf[j];
        let mut k = j;
        while k > 0 && buf[k - 1] > key {
            buf[k] = buf[k - 1];
            k -= 1;
        }
        buf[k] = key;
        j += 1;
    }
    buf[n / 2]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_single_sample_adc_spike_and_enforces_low_batt_debounce() {
        let mut mon = BatteryMonitor::default();
        // Normal 3.80 V readings (ADC = 1900 mV)
        for i in 0..4 {
            let r = mon.push_sample(1900, i * 1000, 3200, false);
            assert!(!r.low_battery_cutoff);
            assert!((3790..=3810).contains(&r.battery_mv));
        }
        // Single glitch spike down to 2.90 V (ADC = 1450 mV) must not trigger cutoff or distort median
        let r = mon.push_sample(1450, 4000, 3200, false);
        assert!(!r.low_battery_cutoff);
        assert!(r.battery_mv > 3700);

        // Sustained low battery (3.10 V => ADC = 1550 mV) triggers cutoff after debounce samples
        let mut cut = false;
        for i in 5..20 {
            let r = mon.push_sample(1550, i * 1000, 3200, false);
            if r.low_battery_cutoff {
                cut = true;
                break;
            }
        }
        assert!(cut);
    }

    #[test]
    fn usb_charging_suppresses_low_battery_cutoff() {
        let mut mon = BatteryMonitor::default();
        for i in 0..10 {
            let r = mon.push_sample(1550, i * 1000, 3200, true);
            assert!(r.charging_detected);
            assert!(!r.low_battery_cutoff);
        }
    }

    #[test]
    fn voltage_rebound_then_slow_discharge_clears_trend_and_triggers_cutoff() {
        let mut mon = BatteryMonitor::default();
        // Start under load at 3.24 V (ADC = 1620 mV)
        for s in 0..5u64 {
            mon.push_sample(1620, s * 1000, 3200, false);
        }
        // Load-sag rebound (+40 mV -> 3.28 V) trips trend_charging heuristic
        for s in 5..25u64 {
            mon.push_sample(1640, s * 1000, 3200, false);
        }
        assert!(mon.reading(false).charging_detected);

        // Realistic slow discharge (~1 mV per 15 s = ~0.24 V/h) down past 3.20 V cutoff
        let mut cleared_trend = false;
        let mut tripped_cutoff = false;
        for step in 0..1500u64 {
            let now_ms = (25 + step) * 1000;
            let batt_mv = 3280u16.saturating_sub((step / 15) as u16);
            let r = mon.push_sample(batt_mv / 2, now_ms, 3200, false);
            if !r.charging_detected {
                cleared_trend = true;
            }
            if r.low_battery_cutoff {
                tripped_cutoff = true;
                break;
            }
        }
        assert!(
            cleared_trend,
            "trend_charging never cleared on slow discharge"
        );
        assert!(
            tripped_cutoff,
            "low_battery_cutoff stayed suppressed after load-sag rebound"
        );
    }
}
