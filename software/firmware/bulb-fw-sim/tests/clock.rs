//! The clock and the daily schedule after a restart.

use bulb_core::{Command, DailySchedule, Rgbw, SleepConfig};
use bulb_fw_core::clock::{ClockNote, KeptClock, LONGEST_RESTART_MS};
use bulb_fw_core::{crc32, ResetReason};
use bulb_fw_sim::VirtualBoard;
use proptest::prelude::*;

/// 136 kHz in microseconds, with 19 fractional bits.
const PERIOD: u32 = 3_855_058;
/// These leave the RTC timer alone. The last one stands for a reset over USB, for example.
const RESTARTS: [ResetReason; 4] = [
    ResetReason::Software,
    ResetReason::Watchdog,
    ResetReason::Crash,
    ResetReason::Unknown,
];

const fn at(hour: u32, minute: u32, second: u32) -> u32 {
    ((hour * 60 + minute) * 60 + second) * 1000
}

/// A lit bulb with a schedule from 17:00 to 23:00 and nothing left to save.
fn board(clock_ms: u32, sleep: SleepConfig) -> VirtualBoard {
    let mut board = VirtualBoard::new();
    let schedule = DailySchedule {
        enabled: true,
        on_minute: 17 * 60,
        off_minute: 23 * 60,
    };
    let sleep = SleepConfig { schedule, ..sleep };
    board
        .send_ble_command(&Command::SetSleepConfig { sleep })
        .unwrap();
    board.advance(5_000, 16);
    set_clock(&mut board, clock_ms);
    board
}

fn set_clock(board: &mut VirtualBoard, clock_ms: u32) {
    board
        .send_ble_command(&Command::SyncClock {
            local_minute_of_day: (clock_ms / 60_000) as u16,
            unix_secs: u64::from(clock_ms / 1000),
        })
        .unwrap();
    board.step_now();
}

fn switch(board: &mut VirtualBoard, on: bool) {
    board.send_ble_command(&Command::SetPower { on }).unwrap();
}

/// The clock is within `tolerance_ms` of `expected_ms`.
fn assert_clock(board: &VirtualBoard, expected_ms: u32, tolerance_ms: u32) {
    assert!(board.app.telemetry().clock_synced);
    let clock = board.app.clock_ms_of_day().unwrap();
    assert!(
        clock.abs_diff(expected_ms) <= tolerance_ms,
        "{clock} instead of {expected_ms}"
    );
}

fn assert_no_clock(board: &mut VirtualBoard) {
    assert!(!board.app.telemetry().clock_synced);
    let (_, state) = board.console_cmd("diag state");
    assert!(state.contains("\"clock_ms\":null}"), "{state}");
}

fn is_lit(board: &mut VirtualBoard) -> bool {
    board.advance(100, 4);
    board.app.boost_enabled()
}

#[test]
fn only_losing_power_loses_the_time() {
    for reason in RESTARTS {
        let mut board = board(at(23, 59, 50), SleepConfig::default());
        board.advance(8_000, 16);
        let board = board.reboot_for(reason, 2_500);
        assert_clock(&board, 500, 2);
        assert_eq!(board.app.telemetry().uptime_secs, 0);
    }
    for reason in [ResetReason::PowerOn, ResetReason::Brownout] {
        let mut board = board(at(12, 0, 0), SleepConfig::default());
        board.advance(8_000, 16);
        let mut board = board.reboot_for(reason, 500);
        assert_no_clock(&mut board);
        // The RTC timer now passes the count in the old note.
        board.advance(60_000, 16);
        assert_no_clock(&mut board.reboot(ResetReason::Software));
    }
}

#[test]
fn a_new_time_or_a_switched_light_counts_at_once() {
    let mut board = board(at(12, 0, 0), SleepConfig::default());
    // Immediate reboot after SyncClock or SetPower (without waiting for the next `step()`)
    // preserves both the updated time and the new power state.
    board
        .send_ble_command(&Command::SyncClock {
            local_minute_of_day: (at(13, 0, 0) / 60_000) as u16,
            unix_secs: u64::from(at(13, 0, 0) / 1000),
        })
        .unwrap();
    board = board.reboot(ResetReason::Software);
    assert_clock(&board, at(13, 0, 0), 4);
    for on in [false, true] {
        switch(&mut board, on);
        board = board.reboot(ResetReason::Software);
        assert_eq!(is_lit(&mut board), on);
    }
    assert_clock(&board, at(13, 0, 0) + 200, 4);
}

#[test]
fn schedule_times_during_a_restart_still_count() {
    for reason in RESTARTS {
        let mut board = board(at(16, 59, 50), SleepConfig::default());
        switch(&mut board, false);
        board.advance(5_000, 16);
        assert!(!is_lit(&mut board));
        assert!(is_lit(&mut board.reboot_for(reason, 12_000)), "{reason:?}");
    }
    for fade_out_secs in [0, 600] {
        let sleep = SleepConfig {
            fade_out_secs,
            ..SleepConfig::default()
        };
        let mut board = board(at(22, 59, 50), sleep);
        board.advance(5_000, 16);
        let mut board = board.reboot_for(ResetReason::Watchdog, 12_000);
        assert_eq!(is_lit(&mut board), fade_out_secs > 0);
        board.advance(u64::from(fade_out_secs) * 1000, 16);
        assert!(!is_lit(&mut board), "{fade_out_secs} s fade");
    }
}

/// The schedule switches the light without a save to flash.
#[test]
fn the_light_comes_back_as_the_schedule_left_it() {
    let mut on = board(at(16, 59, 50), SleepConfig::default());
    switch(&mut on, false);
    on.advance(60_000, 16);
    assert!(is_lit(&mut on));
    assert!(is_lit(&mut on.reboot(ResetReason::Software)));

    // Five minutes into a ten minute fade, and after a fade that is over.
    for fade_out_secs in [600, 30] {
        let sleep = SleepConfig {
            fade_out_secs,
            ..SleepConfig::default()
        };
        let mut off = board(at(22, 59, 50), sleep);
        off.advance(5 * 60_000, 16);
        let mut off = off.reboot(ResetReason::Software);
        assert!(!is_lit(&mut off), "{fade_out_secs} s fade");
        // Still reachable, and the next day goes as usual.
        assert!(off.app.should_ble_advertise());
        off.advance(18 * 60 * 60_000, 1_000);
        assert!(is_lit(&mut off));
    }
}

/// Otherwise a forgotten bulb stays lit until the battery is flat.
#[test]
fn a_restart_keeps_the_sleep_timer_running() {
    let sleep = SleepConfig {
        timer_mins: 1,
        fade_out_secs: 0,
        ..SleepConfig::default()
    };
    for reason in [ResetReason::Software, ResetReason::PowerOn] {
        let mut board = board(at(12, 0, 0), sleep).reboot(reason);
        assert!(is_lit(&mut board));
        board.advance(60_000, 16);
        assert!(!is_lit(&mut board), "{reason:?}");
    }
}

/// Switched off means that the bulb still listens. Asleep, the settings decide.
#[test]
fn a_restart_does_not_bring_back_ways_to_wake_that_are_switched_off() {
    let sleep = SleepConfig {
        wake_on_button: false,
        ble_wake_interval_secs: 0,
        ..SleepConfig::default()
    };
    for (command, asleep) in [
        (Command::SetPower { on: false }, false),
        (Command::SleepNow { fade_out_secs: 0 }, true),
        // Restarts before the fade is over.
        (Command::SleepNow { fade_out_secs: 30 }, true),
    ] {
        let mut board = board(at(12, 0, 0), sleep);
        board.send_ble_command(&command).unwrap();
        board.advance(5_000, 16);
        let board = board.reboot(ResetReason::Watchdog);
        assert_eq!(board.app.is_sleeping(), asleep);
        assert_eq!(board.app.should_ble_advertise(), !asleep);
    }
}

/// A fade ends with the light off, so that is what the settings have to say by then.
#[test]
fn a_faded_bulb_stays_dark_after_losing_power() {
    let mut board = board(at(12, 0, 0), SleepConfig::default());
    board
        .send_ble_command(&Command::SleepNow { fade_out_secs: 30 })
        .unwrap();
    board.advance(31_000, 16);
    assert!(board.app.is_sleeping());
    assert!(!is_lit(&mut board.reboot(ResetReason::PowerOn)));
}

#[test]
fn an_inaccurate_rtc_timer_hardly_moves_the_clock() {
    for drift_pct in [-5.0, 5.0] {
        let mut board = board(at(12, 0, 0), SleepConfig::default());
        board.app.hal_mut().rtc_drift_pct = drift_pct;
        for _ in 0..20 {
            board.advance(59_500, 16);
            board = board.reboot_for(ResetReason::Software, 500);
        }
        // Each restart adds 5% of half a second, and of up to one second since the last note.
        assert_clock(&board, at(12, 20, 0), 20 * 75);
    }
}

#[test]
fn a_crash_right_after_deep_sleep_keeps_the_time() {
    let mut board = board(at(12, 0, 0), SleepConfig::default());
    // With the restart, this is longer than the RTC timer may count.
    assert!(board.console_cmd("hw sleep deep 3600").0);
    while board.pcb_snapshot().sleep_count == 0 {
        board.advance(16, 16);
    }
    let clock = board.app.clock_ms_of_day().unwrap();
    let board = board.reboot_for(ResetReason::DeepSleepWakeTimer, 3_600_000);
    assert_eq!(board.app.telemetry().uptime_secs, 0);
    let board = board.reboot_for(ResetReason::Watchdog, 11_000);
    assert_clock(&board, clock + 3_611_000, 2);
}

#[test]
fn a_long_restart_makes_the_time_unknown_and_leaves_the_battery_alone() {
    let start = || {
        let mut board = board(at(12, 0, 0), SleepConfig::default());
        // This would be empty within the hour.
        let (capacity_mah, color) = (500, Rgbw::new(255, 255, 255, 255));
        for command in [
            Command::SetBatteryCapacity { capacity_mah },
            Command::SetSolidColor { color },
        ] {
            board.send_ble_command(&command).unwrap();
        }
        board.advance(5_000, 16);
        set_clock(&mut board, at(12, 0, 0));
        board
    };
    let long = LONGEST_RESTART_MS - 2_000;
    let before = start().app.telemetry();
    let mut board = start().reboot_for(ResetReason::Software, long);
    assert_clock(&board, at(12, 0, 0) + long as u32, 2);
    let after = board.app.telemetry();
    assert!(after.battery_mv.abs_diff(before.battery_mv) < 50 && !after.charging);
    assert!(is_lit(&mut board));

    let mut board = start().reboot_for(ResetReason::Software, long + 4_000);
    assert_no_clock(&mut board);
}

/// Should the RTC timer ever start over without clearing the register with the checksum.
#[test]
fn a_note_from_before_the_timer_started_over_is_never_used() {
    let mut board = board(at(12, 0, 0), SleepConfig::default());
    board.advance(60_000, 16);
    board.app.hal_mut().rtc_ticks = 0.0;
    let mut board = board.reboot(ResetReason::Software);
    assert_no_clock(&mut board);
    board.advance(120_000, 16);
    assert_no_clock(&mut board.reboot(ResetReason::Software));
}

#[test]
fn keeping_the_time_does_not_use_flash() {
    let mut board = board(at(12, 0, 0), SleepConfig::default());
    let writes = board.app.hal().flash_ref().write_ops();
    board.advance(10 * 60_000, 16);
    assert_eq!(board.app.hal().flash_ref().write_ops(), writes);
}

/// The oscillator is measured at every start. After ten days, a result that differs by 0.1% would be
/// 14 minutes if it applied to the whole count.
#[test]
fn a_new_measurement_only_applies_to_the_restart() {
    let clock = KeptClock {
        ms_of_day: at(12, 0, 0),
        lit: true,
        asleep: false,
    };
    let ten_days = 136_000 * 60 * 60 * 24 * 10;
    let note = ClockNote::new(clock, ten_days);
    let (kept, ms) = note.read(ten_days + 136_000, PERIOD * 1001 / 1000).unwrap();
    assert_eq!(kept, clock);
    assert!((1000..=1001).contains(&ms), "{ms} ms");
}

#[test]
fn invalid_period_or_time_of_day_is_rejected() {
    let valid = ClockNote::new(
        KeptClock {
            ms_of_day: at(12, 0, 0),
            lit: true,
            asleep: false,
        },
        1_000,
    );
    assert_eq!(valid.read(2_000, 0), None);

    let out_of_range = ClockNote::new(
        KeptClock {
            ms_of_day: at(24, 0, 0),
            lit: false,
            asleep: false,
        },
        1_000,
    );
    assert_eq!(out_of_range.read(2_000, PERIOD), None);
}

proptest! {
    #![proptest_config(bulb_testkit::config())]

    #[test]
    fn a_note_is_exact_or_absent(
        ms_of_day in 0..at(24, 0, 0), lit: bool, asleep: bool, ticks in 0..1u64 << 48, later in 0..400_000_000u64,
        bit in 0..128usize, old_ms in 0..at(24, 0, 0),
    ) {
        let clock = KeptClock { ms_of_day, lit, asleep };
        let note = ClockNote::new(clock, ticks);
        let since_ms = ((later * u64::from(PERIOD)) >> 19) / 1000;
        prop_assert_eq!(note.read(ticks + later, PERIOD), Some((clock, since_ms)));

        let mut damaged = note;
        match bit / 32 {
            3 => damaged.checksum ^= 1 << (bit % 32),
            word => damaged.memory[word] ^= 1 << (bit % 32),
        }
        prop_assert_eq!(damaged.read(ticks + later, PERIOD), None);

        // Memory from an older note, which another firmware version may have left behind.
        prop_assume!(old_ms != ms_of_day);
        let old = ClockNote::new(KeptClock { ms_of_day: old_ms, lit, asleep }, ticks);
        let mixed = ClockNote { memory: old.memory, checksum: note.checksum };
        prop_assert_eq!(mixed.read(ticks + later, PERIOD), None);

        // Another version may use the memory differently.
        let mut other = note;
        other.memory[2] ^= 1 << (16 + bit % 16);
        other.checksum = crc32(other.memory.map(u32::to_le_bytes).as_flattened());
        prop_assert_eq!(other.read(ticks + later, PERIOD), None);
    }

    #[test]
    fn whatever_is_in_memory_at_power_on_is_not_a_time(memory: [u32; 3], ticks: u64) {
        prop_assert_eq!(ClockNote { memory, checksum: 0 }.read(ticks, PERIOD), None);
    }
}
