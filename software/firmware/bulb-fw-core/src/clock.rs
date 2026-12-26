//! Keeps the time of day through a restart.
//!
//! The firmware counts time with the crystal, but that count starts over at every reset. The RTC
//! timer counts on, but its oscillator is inaccurate. So the bulb notes the time together with the
//! count of the RTC timer about once a second, and after a restart adds what the timer counted
//! since. The timer only has to measure that short gap.
//!
//! The note is in RTC memory, which can outlive the count of the timer. Its checksum is in a
//! register of the same unit as the timer, so that a reset of the timer also ends the note. If the
//! timer ever starts over without that, its count is lower than the noted one.

use bulb_core::{Command, VirtualBulb};

use crate::storage::crc32;

/// How often the bulb notes the time. RTC memory does not wear out.
pub const CLOCK_NOTE_INTERVAL_MS: u64 = 1_000;
/// After a longer gap the time counts as unknown. The RTC timer can be off by a few percent, which
/// is minutes by then.
pub const LONGEST_RESTART_MS: u64 = 60 * 60_000;

/// Fractional bits in the period of the slow clock, as in `esp-hal` and ESP-IDF.
const PERIOD_FRACTION_BITS: u32 = 19;
/// Milliseconds in one 24-hour day.
const MS_PER_DAY: u32 = 24 * 60 * 60 * 1_000;
/// The next firmware version reads what this one wrote, so change this with the format.
const FORMAT: u16 = 0xC10C;
const LIT: u32 = 1 << 31;

/// What the bulb needs to go on after a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeptClock {
    /// Local time in milliseconds since midnight.
    pub ms_of_day: u32,
    /// The schedule and the sleep timer switch the light without a save to flash, so flash may not
    /// know that it was on.
    pub lit: bool,
}

impl KeptClock {
    /// Let `bulb` go on after a restart that took `away_ms`, including what the schedule had for
    /// that time. Returns the milliseconds since the last full minute.
    pub fn resume(self, bulb: &mut VirtualBulb, away_ms: u64) -> u16 {
        bulb.state.power = self.lit;
        bulb.apply_command(Command::SyncClock {
            local_minute_of_day: (self.ms_of_day / 60_000) as u16,
            unix_secs: u64::from(self.ms_of_day / 1000),
        });
        let (battery_uv, charging) = (bulb.battery_uv, bulb.charging);
        // `tick` also drains a simulated battery, which could switch the light off.
        bulb.set_charging(true);
        bulb.tick(u64::from(self.ms_of_day % 1000) + away_ms);
        bulb.set_charging(charging);
        bulb.battery_uv = battery_uv;
        bulb.uptime_ms = 0;
        ((u64::from(self.ms_of_day) + away_ms) % 60_000) as u16
    }
}

/// A [`KeptClock`] in the form the chip keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ClockNote {
    pub memory: [u32; 3],
    /// For a register next to the RTC timer.
    pub checksum: u32,
}

impl ClockNote {
    /// `ticks` is the count of the RTC timer at that time.
    pub fn new(clock: KeptClock, ticks: u64) -> Self {
        let memory = [
            clock.ms_of_day | if clock.lit { LIT } else { 0 },
            ticks as u32,
            (u32::from(FORMAT) << 16) | (ticks >> 32) as u32,
        ];
        Self {
            memory,
            checksum: checksum(&memory),
        }
    }

    /// The clock in this note and the milliseconds since then, or `None` if the time is unknown.
    ///
    /// `ticks` is the count of the RTC timer now, and `period` the calibrated time between two
    /// counts in microseconds, with 19 fractional bits.
    pub fn read(&self, ticks: u64, period: u32) -> Option<(KeptClock, u64)> {
        let [time, low, high] = self.memory;
        if checksum(&self.memory) != self.checksum || high >> 16 != u32::from(FORMAT) {
            return None;
        }
        let clock = KeptClock {
            ms_of_day: time & !LIT,
            lit: time & LIT != 0,
        };
        if period == 0 || clock.ms_of_day >= MS_PER_DAY {
            return None;
        }
        let noted_at = (u64::from(high & 0xFFFF) << 32) | u64::from(low);
        // Not converted to a time before subtracting. Every start measures the period anew, and a
        // small difference times all the ticks since power-on would be minutes.
        let counted = u32::try_from(ticks.checked_sub(noted_at)?).ok()?;
        let since_ms = ((u64::from(counted) * u64::from(period)) >> PERIOD_FRACTION_BITS) / 1000;
        (since_ms <= LONGEST_RESTART_MS).then_some((clock, since_ms))
    }
}

fn checksum(memory: &[u32; 3]) -> u32 {
    crc32(memory.map(u32::to_le_bytes).as_flattened())
}
