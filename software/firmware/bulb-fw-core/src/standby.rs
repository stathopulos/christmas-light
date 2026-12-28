//! Lets a dark bulb that nobody uses save its battery.
//!
//! The ESP32-C3 can't enter light sleep while the radio or the USB console runs. So an idle bulb
//! stops both and sleeps, and starts them again every [`WAKE_INTERVAL_MS`] for
//! [`BLE_WAKE_WINDOW_MS`], so that apps and computers find it. Any use keeps it awake.

use crate::runtime::BLE_WAKE_WINDOW_MS;

/// Time asleep between two wake windows, unless the settings say otherwise.
pub const WAKE_INTERVAL_MS: u64 = 30_000;
/// The longest that settings can make it. A computer finds the bulb only in a wake window, and only
/// then does the bulb measure its battery.
pub const MAX_WAKE_INTERVAL_MS: u64 = 10 * 60_000;
/// A bulb that is switched off goes to sleep this long after it was last used.
pub const OFF_DELAY_MS: u64 = 5 * 60_000;
/// Restart the chip if the radio needs longer than this to come back.
pub const RADIO_START_TIMEOUT_MS: u64 = 3_000;

const _: () = assert!(RADIO_START_TIMEOUT_MS < BLE_WAKE_WINDOW_MS);

#[derive(Debug, Clone)]
pub struct Standby {
    awake: bool,
    awake_until_ms: u64,
    next_window_ms: u64,
}

impl Standby {
    /// A start counts as a use.
    pub const fn new(now_ms: u64) -> Self {
        Self {
            awake: true,
            awake_until_ms: now_ms.saturating_add(OFF_DELAY_MS),
            next_window_ms: 0,
        }
    }

    /// The radio and the console should run.
    pub const fn is_awake(&self) -> bool {
        self.awake
    }

    /// Returns how long to sleep, if the bulb may. It stays awake for `linger_ms` after it was last
    /// in use. When `defer_wake` is true (e.g. SW1 is being debounced), periodic wake windows wait
    /// so synchronous radio init cannot stall gesture sampling.
    pub fn step(
        &mut self,
        now_ms: u64,
        in_use: bool,
        defer_wake: bool,
        linger_ms: u64,
        interval_ms: u64,
    ) -> Option<u64> {
        let linger_until_ms = now_ms.saturating_add(linger_ms);
        // A bulb that is told to sleep while it is off no longer has to wait for the longer time.
        self.awake_until_ms = self.awake_until_ms.min(linger_until_ms);
        if !self.awake {
            self.next_window_ms = self.next_window_ms.min(now_ms.saturating_add(interval_ms));
        }
        if in_use {
            self.awake_until_ms = linger_until_ms;
        } else if !self.awake && !defer_wake && now_ms >= self.next_window_ms {
            self.awake_until_ms = now_ms.saturating_add(BLE_WAKE_WINDOW_MS);
        }
        let awake = now_ms < self.awake_until_ms;
        if self.awake && !awake {
            self.next_window_ms = now_ms.saturating_add(interval_ms);
        }
        self.awake = awake;
        (!awake).then(|| self.next_window_ms.saturating_sub(now_ms))
    }
}

/// Correct the calibrated period of the slow clock that times light sleep, from an interval that the
/// crystal also measured. `esp-hal` measures it only at boot. On a Rev A board, that put the clock off
/// by about 1% of the time asleep. Sample again soon after each wake, while the
/// oscillator is still close to its sleeping temperature.
///
/// Returns `None` if the interval is too short, or the result too far off to be drift.
pub fn corrected_slow_clock_period(period: u32, crystal_us: u64, slow_us: u64) -> Option<u32> {
    // The board samples at or after 40 ms. Leave room for a slow RTC while
    // rejecting intervals so short that one tick can dominate the correction.
    const MIN_INTERVAL_US: u64 = 35_000;
    if crystal_us < MIN_INTERVAL_US || slow_us < MIN_INTERVAL_US {
        return None;
    }
    // Keep every microsecond of a normal sample. Only scale long
    // intervals to fit both readings in 32 bits, so the product and rounding
    // fit in u64 even for the largest period.
    let shift = crystal_us.max(slow_us).ilog2().saturating_sub(31);
    let crystal = crystal_us >> shift;
    let slow = slow_us >> shift;
    let corrected = (u64::from(period) * crystal + slow / 2).checked_div(slow)?;
    let corrected = u32::try_from(corrected).ok()?;
    (corrected.abs_diff(period) <= period / 10).then_some(corrected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_wakes_correct_errors_smaller_than_64_microseconds() {
        // A stable 125 kHz RTC. Both readings used to fall in the same 64 us bin
        // on every wake, even with a 500 ppm error in the stored period.
        const TICK_US: u64 = 8;
        const PERIOD: u32 = 8 << 19;
        for (sample_us, mut period) in [
            (40_000, PERIOD + 2097),
            (47_304, PERIOD - 2097),
            (100_040, PERIOD + 2097),
            (100_088, PERIOD - 2097),
        ] {
            let mut ticks = 0;
            let mut elapsed_us = 0;
            let mut reported_us = 0;
            while elapsed_us < 86_400_000_000u64 {
                // Like board.rs, subtract two absolute esp-hal RTC timestamps.
                let rtc_us = |count: u64| (count * u64::from(period)) >> 19;
                let slow_us = rtc_us(ticks + sample_us / TICK_US) - rtc_us(ticks);
                period = corrected_slow_clock_period(period, sample_us, slow_us).unwrap();

                // Awake time uses the crystal. The HAL programs the alarm and
                // advances the monotonic clock using the same calibrated period.
                let awake_us = BLE_WAKE_WINDOW_MS * 1000;
                let sleep_ticks = ((WAKE_INTERVAL_MS * 1000) << 19) / u64::from(period);
                ticks += awake_us / TICK_US + sleep_ticks;
                elapsed_us += awake_us + sleep_ticks * TICK_US;
                reported_us += awake_us + ((sleep_ticks * u64::from(period)) >> 19);
            }
            let error_us = reported_us as i64 - elapsed_us as i64;
            assert!(
                error_us.abs() < 1_000_000,
                "{sample_us} us sample: {error_us} us drift"
            );
        }
    }

    #[test]
    fn slow_clock_correction_follows_drift_and_ignores_bad_measurements() {
        // 136 kHz in microseconds with 19 fractional bits.
        const PERIOD: u32 = 3_855_058;
        // A clock that runs 2% slow counts 4.9 s in 5 s, so each cycle lasts longer than assumed.
        let corrected = corrected_slow_clock_period(PERIOD, 5_000_000, 4_900_000).unwrap();
        let expected = PERIOD as f64 * 5.0 / 4.9;
        assert!((f64::from(corrected) / expected - 1.0).abs() < 1e-4);

        let year_us = 365 * 24 * 3_600 * 1_000_000;
        assert_eq!(
            corrected_slow_clock_period(PERIOD, year_us, year_us),
            Some(PERIOD)
        );
        for (crystal_us, slow_us) in [
            (1_000, 1_000),
            (34_999, 35_000),
            (35_000, 34_999),
            (5_000_000, 0),
            (5_000_000, 2_500_000),
            (u64::MAX, 50_000),
        ] {
            assert_eq!(
                corrected_slow_clock_period(PERIOD, crystal_us, slow_us),
                None
            );
        }
    }
}
