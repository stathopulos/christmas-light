//! Battery voltage monitoring, RC-safe ADC filtering, and low-battery hysteresis.
//!
//! ## Rev A Hardware Circuit (`pcb/controller/controller.kicad_sch`)
//! - `R16` (1 MΩ) from `+BATT` to `/VBATT_ADC` (`IO4` / `ADC1_CH4`)
//! - `R15` (1 MΩ) from `/VBATT_ADC` to `GND` (2:1 divider, `V_batt = 2 * V_adc`)
//! - `C15` (100 nF) from `/VBATT_ADC` to `GND` (`R_th = 500 kΩ`, `τ = 50 ms`)
//!
//! Sampling at `1 Hz` (`ADC_SAMPLE_INTERVAL_MS = 1000`) gives `20 τ` between samples so
//! `C15` fully recharges and SAR ADC input capacitance causes negligible droop.
//!
//! The filtered voltage only drives the low-battery cutoff and the voltage readout. Charge level,
//! runtime and USB power detection come from the [`FuelGauge`], which sees every raw sample.

use bulb_core::{
    adc_mv_to_battery_mv, BOOST_EFFICIENCY_PCT, CONTROLLER_ACTIVE_MA, CONTROLLER_LIGHT_SLEEP_UA,
    CONTROLLER_SLEEP_UA, DEFAULT_BATTERY_CAPACITY_MAH,
};

use crate::gauge::{FuelGauge, GaugeCheckpoint, GaugeSample};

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

/// Battery-side efficiency of the `TPS61023` boost converter that feeds the LEDs.
const BOOST_EFFICIENCY: f32 = BOOST_EFFICIENCY_PCT as f32 / 100.0;
const LED_RAIL_V: f32 = bulb_core::hardware::LED_RAIL_MV as f32 / 1000.0;
pub(crate) const ACTIVE_A: f32 = CONTROLLER_ACTIVE_MA as f32 / 1000.0;
pub(crate) const LIGHT_SLEEP_A: f32 = CONTROLLER_LIGHT_SLEEP_UA as f32 / 1_000_000.0;
const SLEEP_A: f32 = CONTROLLER_SLEEP_UA as f32 / 1_000_000.0;
/// Time constant (ms) of `C15`, which averages the load seen by one ADC sample.
const ADC_FILTER_MS: f32 = 50.0;

/// Filtered battery telemetry snapshot produced by [`BatteryMonitor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatteryReading {
    /// Most recent raw calibrated ADC pin reading on IO4 (mV).
    pub last_adc_mv: u16,
    /// Filtered battery pack voltage after 2:1 divider + trim (mV).
    pub battery_mv: u16,
    /// Charge left before the low-battery cutoff (0..=100%), from the [`FuelGauge`].
    pub battery_pct: u8,
    /// Minutes of battery power left in the current light mode.
    pub runtime_mins: u16,
    /// USB powers the bulb: a host is attached, or the voltage shows that a charger is.
    pub charging_detected: bool,
    /// True once `battery_mv <= low_battery_mv` for `LOW_BATT_DEBOUNCE_SAMPLES` consecutive samples.
    pub low_battery_cutoff: bool,
    /// True if the most recent ADC conversion succeeded.
    pub last_sample_ok: bool,
    /// Total valid samples taken since boot.
    pub sample_count: u32,
}

/// Stateful median-5 + EMA battery ADC monitor and fuel gauge.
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
    gauge: FuelGauge,
    /// Charge drawn (A ms) and time passed (ms) since the last sample.
    drawn_a_ms: f32,
    elapsed_ms: f32,
    /// Load as filtered by `C15`, for the next sample.
    load_a: f32,
    /// Mean LED current (mA on the 5 V rail) of the current light mode.
    mode_led_ma: u16,
    runtime_mins: u16,
    /// From [`FuelGauge::full_in_mins`], which is too slow to call for every reader.
    full_in_mins: Option<u16>,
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
    pub fn new(gain_permille: u16) -> Self {
        Self {
            window: [4050; 5],
            window_len: 0,
            window_pos: 0,
            ema_fp4: 4050 << 4,
            last_adc_mv: 2025,
            gain_permille: gain_permille.clamp(850, 1150),
            low_streak: 0,
            low_cutoff_latched: false,
            gauge: FuelGauge::new(DEFAULT_BATTERY_CAPACITY_MAH),
            drawn_a_ms: 0.0,
            elapsed_ms: 0.0,
            load_a: ACTIVE_A,
            mode_led_ma: 0,
            runtime_mins: 0,
            full_in_mins: None,
            last_sample_ms: None,
            last_sample_ok: false,
            sample_count: 0,
        }
    }

    pub const fn gain_permille(&self) -> u16 {
        self.gain_permille
    }

    pub fn set_gain_permille(&mut self, gain_permille: u16) {
        let gain_permille = gain_permille.clamp(850, 1150);
        if gain_permille != self.gain_permille {
            self.gain_permille = gain_permille;
            self.gauge.recalibrate();
        }
    }

    pub const fn gauge(&self) -> &FuelGauge {
        &self.gauge
    }

    /// Minutes until the charger stops, as of the last sample.
    pub const fn full_in_mins(&self) -> Option<u16> {
        self.full_in_mins
    }

    /// Start with an unknown pack of this rated capacity.
    pub fn reset_gauge(&mut self, capacity_mah: u16) {
        self.gauge = FuelGauge::new(capacity_mah);
    }

    /// Change the rated capacity of the current pack.
    pub fn set_capacity_mah(&mut self, capacity_mah: u16) {
        self.gauge.set_capacity(capacity_mah);
    }

    /// Continue after a reset from what the gauge knew before it. `slept_ms` is the length of a
    /// timed deep sleep, or `None` if the power may have been off.
    pub fn restore_gauge(
        &mut self,
        capacity_mah: u16,
        checkpoint: &GaugeCheckpoint,
        slept_ms: Option<u32>,
    ) {
        let restored = match slept_ms {
            Some(_) => FuelGauge::resume(capacity_mah, checkpoint),
            None => FuelGauge::restore(capacity_mah, checkpoint),
        };
        if let Some(gauge) = restored {
            self.gauge = gauge;
            self.record_sleep(u64::from(slept_ms.unwrap_or(0)));
        }
    }

    pub(crate) fn resume_stop_timer(&mut self, timer: u16) {
        self.gauge.resume_stop_timer(timer);
    }

    /// Account for `ms` of running with the LEDs drawing `led_ma` from the 5 V rail.
    pub fn record_load(&mut self, led_ma: u16, ms: u64) {
        self.record_current(self.battery_load_a(led_ma), ms);
    }

    /// Set the mean LED current of the light mode, which the runtime estimate is for.
    pub fn set_mode_led_ma(&mut self, led_ma: u16) {
        self.mode_led_ma = led_ma;
    }

    /// Battery current while the LEDs draw `led_ma` from the 5 V rail.
    fn battery_load_a(&self, led_ma: u16) -> f32 {
        // The boost converter draws constant power, so its current rises as the battery empties.
        let battery_v = (self.ema_fp4 as f32 / 16_000.0).max(2.5);
        ACTIVE_A + f32::from(led_ma) / 1000.0 * LED_RAIL_V / (BOOST_EFFICIENCY * battery_v)
    }

    /// Account for `ms` of hardware deep sleep.
    pub fn record_sleep(&mut self, ms: u64) {
        self.record_current(SLEEP_A, ms);
    }

    /// Account for `ms` of hardware light sleep.
    pub fn record_light_sleep(&mut self, ms: u64) {
        self.record_current(LIGHT_SLEEP_A, ms);
    }

    fn record_current(&mut self, amps: f32, ms: u64) {
        let ms = ms as f32;
        self.drawn_a_ms += amps * ms;
        self.elapsed_ms += ms;
        self.load_a += (amps - self.load_a) * ms / (ms + ADC_FILTER_MS);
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
        } else {
            // alpha = 1/4 => fast enough to track real sag/charge, smooth against LSB jitter
            let target = (median as u32) << 4;
            self.ema_fp4 = (self.ema_fp4 * 3 + target + 2) / 4;
        }

        let filtered_mv = ((self.ema_fp4 + 8) >> 4) as u16;

        self.update_gauge(trimmed_mv, low_battery_mv, usb_connected);

        // Low-battery debounce + hysteresis.
        // Never allow inferred USB power to suppress low-battery cell protection; only live USB
        // host attachment suppresses cutoff (and disables when `low_battery_mv == 0`).
        if low_battery_mv == 0 || usb_connected {
            self.low_streak = 0;
            self.low_cutoff_latched = false;
        } else if filtered_mv <= low_battery_mv {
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

    fn update_gauge(&mut self, battery_mv: u16, low_battery_mv: u16, usb_host: bool) {
        let elapsed_s = self.elapsed_ms / 1000.0;
        let mean_load_a = if self.elapsed_ms > 0.0 {
            self.drawn_a_ms / self.elapsed_ms
        } else {
            self.load_a
        };
        self.drawn_a_ms = 0.0;
        self.elapsed_ms = 0.0;
        let sample = GaugeSample {
            volts: f32::from(battery_mv) / 1000.0,
            load_a: self.load_a,
            mean_load_a,
            elapsed_s,
            usb_host,
        };
        self.gauge.update(&sample, low_battery_mv);
        self.runtime_mins = self
            .gauge
            .runtime_mins(low_battery_mv, self.battery_load_a(self.mode_led_ma));
        self.full_in_mins = self.gauge.full_in_mins();
    }

    /// Return the latest reading without taking a new sample.
    pub fn reading(&self, usb_connected: bool) -> BatteryReading {
        let battery_mv = ((self.ema_fp4 + 8) >> 4) as u16;
        BatteryReading {
            last_adc_mv: self.last_adc_mv,
            battery_mv,
            battery_pct: self.gauge.percent(),
            runtime_mins: self.runtime_mins,
            charging_detected: usb_connected || self.gauge.on_usb_power(),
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
    fn slow_discharge_after_a_load_rebound_still_triggers_cutoff() {
        let mut mon = BatteryMonitor::default();
        // Start under load at 3.24 V, then rebound by 40 mV when the load drops.
        for s in 0..25u64 {
            mon.push_sample(if s < 5 { 1620 } else { 1640 }, s * 1000, 3200, false);
        }
        // About 0.24 V per hour, down past the 3.20 V cutoff.
        let cut = (0..1500u64).any(|step| {
            let batt_mv = 3280u16.saturating_sub((step / 15) as u16);
            mon.push_sample(batt_mv / 2, (25 + step) * 1000, 3200, false)
                .low_battery_cutoff
        });
        assert!(cut, "cutoff stayed suppressed after the rebound");
    }
}
