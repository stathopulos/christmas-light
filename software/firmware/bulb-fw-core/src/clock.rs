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
/// Firmware before 0.1.9 never sets this bit. It takes a note that has it for a time that it
/// doesn't know.
const ASLEEP: u32 = 1 << 30;

/// What the bulb needs to go on after a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeptClock {
    /// Local time in milliseconds since midnight.
    pub ms_of_day: u32,
    /// The schedule and the sleep timer switch the light without a save to flash, so flash may not
    /// know that it was on.
    pub lit: bool,
    /// Sleeping is more than being off: the settings decide what may wake the bulb.
    pub asleep: bool,
}

impl KeptClock {
    /// Let `bulb` go on after a restart that took `away_ms`, including what the schedule had for
    /// that time.
    pub fn resume(self, bulb: &mut VirtualBulb, away_ms: u64) {
        bulb.apply_command(if self.asleep {
            Command::SleepNow { fade_out_secs: 0 }
        } else {
            Command::SetPower { on: self.lit }
        });
        bulb.apply_command(Command::SyncClock {
            local_minute_of_day: (self.ms_of_day / 60_000) as u16,
            unix_secs: u64::from(self.ms_of_day / 1000),
        });
        bulb.tick_without_battery(u64::from(self.ms_of_day % 1000) + away_ms);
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
        let flag = |set: bool, bit: u32| if set { bit } else { 0 };
        let memory = [
            clock.ms_of_day | flag(clock.lit, LIT) | flag(clock.asleep, ASLEEP),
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
            ms_of_day: time & !(LIT | ASLEEP),
            lit: time & LIT != 0,
            asleep: time & ASLEEP != 0,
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
