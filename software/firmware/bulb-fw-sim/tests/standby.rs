//! A dark bulb that nobody uses, on the simulated board. There a running radio or USB console holds a
//! wake lock, and light sleep stops the firmware.

use bulb_core::{BulbName, Command, DailySchedule, SleepConfig};
use bulb_fw_core::update::owner::OwnerState;
use bulb_fw_core::{
    BoardHal, ResetReason, SleepMode, BLE_WAKE_WINDOW_MS, MAX_WAKE_INTERVAL_MS, OFF_DELAY_MS,
    RADIO_START_TIMEOUT_MS, SAVE_DEBOUNCE_MS, WAKE_INTERVAL_MS,
};
use bulb_fw_sim::{FlashFault, VirtualBoard};

const MINUTE_MS: u64 = 60_000;
const CYCLE_MS: u64 = WAKE_INTERVAL_MS + BLE_WAKE_WINDOW_MS;

/// The two ways a bulb gets dark.
const ASLEEP: Command = Command::SleepNow { fade_out_secs: 0 };
const OFF: Command = Command::SetPower { on: false };

fn linger_ms(how: Command) -> u64 {
    if how == OFF {
        OFF_DELAY_MS
    } else {
        BLE_WAKE_WINDOW_MS
    }
}

/// A bulb that someone just put to sleep or switched off with an app, and closed the app.
fn dark(how: Command, change: impl FnOnce(&mut SleepConfig)) -> VirtualBoard {
    let mut board = VirtualBoard::new();
    board.advance(1_000, 16);
    assert!(board.connect_ble());
    let mut sleep = board.app.state().sleep;
    change(&mut sleep);
    for cmd in [Command::SetSleepConfig { sleep }, how] {
        board.send_ble_command(&cmd).unwrap();
    }
    board.advance(1_000, 20);
    board.disconnect_ble();
    board
}

/// The same after it stopped lingering, so it is in its cycle of sleep and wake windows.
fn idle(how: Command, change: impl FnOnce(&mut SleepConfig)) -> VirtualBoard {
    let mut board = dark(how, change);
    board.advance(linger_ms(how) + 1_000, 20);
    assert!(board.is_light_sleeping());
    board
}

/// Apps still see what the user did last.
fn assert_dark(board: &VirtualBoard, how: Command) {
    assert_eq!(board.app.is_sleeping(), how == ASLEEP);
    assert!(!board.app.state().power && !board.app.boost_enabled());
    assert_eq!(board.read_ble_state().unwrap(), *board.app.state());
    assert_eq!(board.app.hal().reboot_count, 0);
}

fn is_lit(board: &VirtualBoard) -> bool {
    !board.app.is_sleeping() && board.app.state().power && board.app.boost_enabled()
}

/// Share of the next `ms` that the chip spends in light sleep, in percent.
fn asleep_percent(board: &mut VirtualBoard, ms: u64) -> u64 {
    let before = board.app.hal().light_sleep_ms;
    board.advance(ms, 50);
    (board.app.hal().light_sleep_ms - before) * 100 / ms
}

fn advance_until(board: &mut VirtualBoard, limit_ms: u64, done: impl Fn(&VirtualBoard) -> bool) {
    let deadline = board.now_ms() + limit_ms;
    while !done(board) {
        assert!(board.now_ms() < deadline, "not within {limit_ms} ms");
        board.advance(20, 20);
    }
}

fn press(board: &mut VirtualBoard, ms: u64) {
    board.app.hal_mut().button_pressed = true;
    board.advance(ms, 20);
    board.app.hal_mut().button_pressed = false;
    board.advance(100, 20);
}

fn plug_in(board: &mut VirtualBoard, computer: bool) {
    board.app.hal_mut().usb_vbus_present = computer;
    board.app.hal_mut().usb_host_attached = computer;
}

#[test]
fn injected_commands_start_their_timers_after_a_long_sleep() {
    for input in ["typed", "raw", "console"] {
        let mut board = idle(ASLEEP, |sleep| {
            sleep.timer_mins = 1;
            sleep.fade_out_secs = 0;
            sleep.ble_wake_interval_secs = 0;
        });
        board.advance(5 * MINUTE_MS, 100);
        assert!(board.is_light_sleeping());
        let before = board.app.light_sleep_stats();

        match input {
            "typed" => {
                board.send_ble_command(&Command::Wake).unwrap();
            }
            "raw" => {
                let mut bytes = [0; bulb_core::MAX_PACKET_LEN];
                let n = bulb_core::encode_command(&Command::Wake, &mut bytes).unwrap();
                board.write_gatt_raw(&bytes[..n]).unwrap();
            }
            _ => assert!(board.console_cmd("wake").0),
        }
        board.advance(40, 4);
        assert!(
            !board.app.is_sleeping(),
            "{input} consumed the new timer while asleep"
        );
        assert_eq!(board.app.light_sleep_stats().0, before.0 + 1);
        assert_eq!(
            board.read_ble_frame().unwrap(),
            board.app.hal().physical_leds()
        );
        board.advance(MINUTE_MS - 80, 20);
        assert!(!board.app.is_sleeping());
        board.advance(100, 20);
        assert!(board.app.is_sleeping());
    }
}

#[test]
fn noise_and_blank_lines_do_not_interrupt_light_sleep() {
    let mut board = idle(ASLEEP, |sleep| sleep.ble_wake_interval_secs = 0);
    board.advance(5 * MINUTE_MS, 100);
    let before = board.app.light_sleep_stats();
    let remaining = board.app.hal().light_sleep_remaining_ms();
    let errors = board.app.ble_stats().command_errors;
    assert!(board.is_light_sleeping());

    assert!(board.write_gatt_raw(&[0xff]).is_err());
    assert_eq!(board.app.ble_stats().command_errors, errors + 1);
    assert_eq!(board.app.hal().light_sleep_remaining_ms(), remaining);
    assert_eq!(board.console_cmd("  \t\r\n"), (true, String::new()));
    assert_eq!(board.app.hal().light_sleep_remaining_ms(), remaining);
    assert_eq!(board.app.light_sleep_stats(), before);
    assert_dark(&board, ASLEEP);

    board.send_ble_command(&Command::Wake).unwrap();
    board.advance(40, 4);
    assert!(is_lit(&board));
    assert_eq!(board.app.light_sleep_stats().0, before.0 + 1);
}

#[test]
fn an_idle_bulb_spends_its_time_in_light_sleep_and_writes_nothing() {
    for how in [ASLEEP, OFF] {
        let mut board = idle(how, |_| {});
        let writes = board.app.hal().flash_ref().write_ops();
        let asleep = asleep_percent(&mut board, 100 * CYCLE_MS);
        let expected = 100 * WAKE_INTERVAL_MS / CYCLE_MS;
        assert!(asleep.abs_diff(expected) <= 1, "{asleep}%");
        assert_eq!(board.app.hal().flash_ref().write_ops(), writes);
        assert_dark(&board, how);
    }
    let mut board = idle(ASLEEP, |sleep| sleep.ble_wake_interval_secs = 0);
    assert!(asleep_percent(&mut board, 10 * MAX_WAKE_INTERVAL_MS) >= 98);

    // A lit bulb never sleeps, and one that a sleep timer switches off does.
    let mut board = VirtualBoard::new();
    assert_eq!(asleep_percent(&mut board, 3 * OFF_DELAY_MS), 0);
    let mut sleep = board.app.state().sleep;
    sleep.timer_mins = 1;
    sleep.fade_out_secs = 5;
    board
        .send_ble_command(&Command::SetSleepConfig { sleep })
        .unwrap();
    board.advance(2 * MINUTE_MS, 20);
    assert!(asleep_percent(&mut board, 10 * CYCLE_MS) > 80);
}

#[test]
fn a_bulb_that_is_off_sleeps_five_minutes_after_its_last_use() {
    type Use = fn(&mut VirtualBoard);
    let uses: [(&str, Use); 5] = [
        ("app", |board| {
            assert!(board.connect_ble());
            board.advance(1_000, 20);
            board.disconnect_ble();
        }),
        ("Identify", |board| {
            board.send_ble_command(&Command::Identify).unwrap();
            board.advance(3_000, 20);
        }),
        ("LED test", |board| {
            board.console_cmd("hw led red");
            board.advance(1_000, 20);
            board.console_cmd("hw led resume");
        }),
        ("button", |board| {
            press(board, 100);
            assert!(is_lit(board));
            press(board, 100);
        }),
        ("restart", |board| {
            let old = std::mem::take(board);
            *board = old.reboot(ResetReason::PowerOn);
        }),
    ];
    for (name, use_it) in uses {
        let mut board = dark(OFF, |_| {});
        board.advance(OFF_DELAY_MS - 5_000, 20);
        use_it(&mut board);
        let asleep = asleep_percent(&mut board, OFF_DELAY_MS - 1_000);
        assert_eq!(asleep, 0, "too early after {name}");
        board.advance(2_000, 20);
        assert!(board.is_light_sleeping(), "not at all after {name}");
        assert_dark(&board, OFF);
    }
}

#[test]
fn apps_find_an_idle_bulb_and_keep_it_awake() {
    for (how, wake_interval_secs) in [(ASLEEP, 30), (OFF, 30), (OFF, 0), (OFF, 3_600)] {
        // Nobody asked a bulb that is off to sleep, so its settings for sleep must not hide it.
        let mut board = idle(how, |s| s.ble_wake_interval_secs = wake_interval_secs);
        for _ in 0..5 {
            assert!(!board.connect_ble(), "connected to a sleeping chip");
            advance_until(&mut board, CYCLE_MS, |b| b.app.ble_stats().advertising);
            assert!(board.connect_ble());
            assert_eq!(asleep_percent(&mut board, 2 * OFF_DELAY_MS), 0);
            assert_dark(&board, how);
            board.disconnect_ble();
            board.advance(linger_ms(how) + 1_000, 20);
            assert!(board.is_light_sleeping());
        }
        advance_until(&mut board, CYCLE_MS, |b| b.app.ble_stats().advertising);
        assert!(board.connect_ble());
        board.send_ble_command(&Command::Wake).unwrap();
        board
            .send_ble_command(&Command::SetPower { on: true })
            .unwrap();
        board.disconnect_ble();
        assert_eq!(asleep_percent(&mut board, 2 * OFF_DELAY_MS), 0);
        assert!(is_lit(&board));
    }

    // Someone who sleeps without wake windows does not want to be found.
    let mut board = idle(ASLEEP, |sleep| sleep.ble_wake_interval_secs = 0);
    for _ in 0..3 * MAX_WAKE_INTERVAL_MS / 1_000 {
        board.advance(1_000, 20);
        assert!(!board.app.ble_stats().advertising);
    }
}

/// A short connection can start and end between two firmware polls. Power may
/// disappear during the first light sleep, before the next chance to save.
#[test]
fn a_quick_rename_survives_power_loss_during_the_first_sleep() {
    for how in [ASLEEP, OFF] {
        let mut board = idle(how, |_| {});
        advance_until(&mut board, CYCLE_MS, |b| b.app.drivers_wanted());
        let next_window = board.now_ms() + CYCLE_MS;
        let writes = board.app.hal().flash_ref().write_ops();
        board.advance(BLE_WAKE_WINDOW_MS - 500, 20);
        assert!(board.connect_ble());
        let name = BulbName::from_str_trunc("Attic");
        board.send_ble_command(&Command::SetName { name }).unwrap();
        board.disconnect_ble();

        advance_until(
            &mut board,
            SAVE_DEBOUNCE_MS,
            VirtualBoard::is_light_sleeping,
        );
        assert_eq!(board.app.hal().flash_ref().write_ops(), writes + 1);
        // The debounce consumes part of the sleep interval without moving the next window.
        assert_eq!(
            board.app.hal().light_sleep_remaining_ms(),
            Some(next_window - board.now_ms())
        );
        assert_eq!(board.reboot(ResetReason::PowerOn).app.state().name, name);
    }
}

#[test]
fn a_late_edit_waits_for_debounce_with_drivers_off_and_sleeps_even_if_flash_fails() {
    let mut board = idle(ASLEEP, |sleep| sleep.ble_wake_interval_secs = 2);
    advance_until(&mut board, CYCLE_MS, |b| b.app.drivers_wanted());
    board.advance(BLE_WAKE_WINDOW_MS - 500, 20);
    assert!(board.connect_ble());
    let name = BulbName::from_str_trunc("Hall");
    board.send_ble_command(&Command::SetName { name }).unwrap();
    board.disconnect_ble();

    let writes = board.app.hal().flash_ref().write_ops();
    board.advance(500, 20);
    assert!(!board.app.drivers_wanted());
    board.advance(SAVE_DEBOUNCE_MS - 500 - 20, 20);
    assert!(!board.is_light_sleeping());
    assert_eq!(board.app.hal().flash_ref().write_ops(), writes);

    board
        .app
        .hal_mut()
        .flash()
        .inject_fault(FlashFault::BitFlipAfterWrite {
            byte_offset: 40,
            bit_mask: 1,
        });
    board.advance(20, 20);
    assert!(board.is_light_sleeping());
    assert!(board.app.storage_stats().dirty);
    assert_eq!(board.app.hal().flash_ref().write_ops(), writes + 1);

    // The normal two-second interval started when the drivers stopped. The next
    // window opens during backoff, so even a recovered flash must wait to retry.
    board.advance(500, 20);
    assert!(board.app.drivers_wanted());
    board.advance(SAVE_DEBOUNCE_MS - 500 - 20, 20);
    assert_eq!(board.app.hal().flash_ref().write_ops(), writes + 1);
    board.advance(20, 20);
    assert_eq!(board.app.hal().flash_ref().write_ops(), writes + 2);
    assert_eq!(board.reboot(ResetReason::PowerOn).app.state().name, name);
}

/// The radio task accepts the connection after the firmware asked it to stop, but before it did.
#[test]
fn a_client_that_connects_as_the_window_closes_keeps_the_bulb_awake() {
    let mut board = idle(ASLEEP, |_| {});
    advance_until(&mut board, CYCLE_MS, |b| b.app.drivers_wanted());
    advance_until(&mut board, CYCLE_MS, |b| !b.app.drivers_wanted());
    board.app.set_ble_connection_state(true, false);
    assert_eq!(asleep_percent(&mut board, MINUTE_MS), 0);
    assert!(board.app.drivers_wanted());
    assert_dark(&board, ASLEEP);
}

#[test]
fn a_computer_finds_an_idle_bulb_and_keeps_it_awake() {
    for (how, wake_interval_secs, limit_ms) in [
        (OFF, 0, CYCLE_MS),
        (ASLEEP, 30, CYCLE_MS),
        (ASLEEP, 0, MAX_WAKE_INTERVAL_MS + BLE_WAKE_WINDOW_MS),
        (ASLEEP, 65_535, MAX_WAKE_INTERVAL_MS + BLE_WAKE_WINDOW_MS),
    ] {
        let mut board = idle(how, |s| s.ble_wake_interval_secs = wake_interval_secs);
        plug_in(&mut board, true);
        advance_until(&mut board, limit_ms, |b| b.app.is_usb_connected());
        assert_eq!(asleep_percent(&mut board, 2 * OFF_DELAY_MS), 0);
        assert_dark(&board, how);
        plug_in(&mut board, false);
        board.advance(linger_ms(how) + 1_000, 20);
        assert!(board.is_light_sleeping());
    }
    // A wall charger is not a computer.
    let mut board = idle(ASLEEP, |_| {});
    board.app.hal_mut().usb_vbus_present = true;
    assert!(asleep_percent(&mut board, 10 * CYCLE_MS) >= 84);
}

#[test]
fn the_button_lights_an_idle_bulb_at_any_time() {
    for (how, wake_on_button) in [(ASLEEP, true), (OFF, true), (OFF, false)] {
        for wait_ms in (0..CYCLE_MS).step_by(2_730) {
            let mut board = idle(how, |sleep| sleep.wake_on_button = wake_on_button);
            board.advance(wait_ms, 20);
            press(&mut board, 80);
            assert!(is_lit(&board), "pressed after {wait_ms} ms");
            board.advance(10_000, 20);
            assert!(is_lit(&board) && board.app.ble_stats().advertising);
            assert_eq!(board.app.hal().reboot_count, 0);
        }
    }
}

#[test]
fn with_its_button_off_only_a_factory_reset_wakes_a_sleeping_bulb() {
    let name = BulbName::from_str_trunc("Attic");
    let owner = ed25519_dalek::SigningKey::from_bytes(&[1; 32])
        .verifying_key()
        .to_bytes();
    // While the chip is stopped, and in the wake window.
    for wait_ms in [10_000, 31_000] {
        let mut board = dark(ASLEEP, |sleep| sleep.wake_on_button = false);
        board.app.set_owner(Some(&owner)).unwrap();
        board.send_ble_command(&Command::SetName { name }).unwrap();
        board.advance(10_000, 20);
        for hold_ms in [20, 100, 1_000, 1_500, 3_500, 7_900] {
            board.advance(wait_ms, 20);
            press(&mut board, hold_ms);
            assert_dark(&board, ASLEEP);
            assert!(asleep_percent(&mut board, 2 * CYCLE_MS) > 80);
        }
        // Taps must not look like one press that lasted from the first to the last.
        for _ in 0..5 {
            press(&mut board, 60);
            board.advance(wait_ms, 20);
        }
        assert_dark(&board, ASLEEP);
        assert_eq!(board.app.state().name, name);

        assert_eq!(board.app.owner(), OwnerState::Key(owner));
        press(&mut board, 8_200);
        assert!(!board.app.is_sleeping() && board.app.boost_enabled());
        assert_ne!(board.app.state().name, name);
        assert_eq!(board.app.hal().reboot_count, 0);
        assert!(board.app.state().sleep.wake_on_button);
        assert_eq!(board.app.owner(), OwnerState::None);
        assert_eq!(
            board.reboot(ResetReason::PowerOn).app.owner(),
            OwnerState::None
        );
    }
}

#[test]
fn the_schedule_wakes_an_idle_bulb_on_time() {
    let schedule = DailySchedule {
        enabled: true,
        on_minute: 17 * 60,
        off_minute: 17 * 60 + 10,
    };
    for (how, wake_interval_secs) in [(ASLEEP, 30), (ASLEEP, 0), (OFF, 30)] {
        let mut board = VirtualBoard::new();
        let mut sleep = board.app.state().sleep;
        sleep.schedule = schedule;
        sleep.ble_wake_interval_secs = wake_interval_secs;
        for cmd in [
            Command::SetSleepConfig { sleep },
            Command::SyncClock {
                local_minute_of_day: 0,
                unix_secs: 0,
            },
            how,
        ] {
            board.send_ble_command(&cmd).unwrap();
        }
        // It falls asleep by itself at 17:10, and wakes again on the next day.
        for day in 0..2 {
            board.advance(17 * 60 * MINUTE_MS - 1_000, 50);
            assert!(!is_lit(&board), "day {day}: too early");
            board.advance(2_000, 20);
            assert!(is_lit(&board), "day {day}: too late");
            board.advance(7 * 60 * MINUTE_MS - 1_000, 50);
            assert!(!is_lit(&board), "day {day}: still lit at midnight");
        }
    }
}

/// Only deep sleep protects the cell, even if something leans on the button.
#[test]
fn an_empty_battery_ends_in_deep_sleep() {
    for (how, stuck_button) in [(ASLEEP, false), (OFF, false), (ASLEEP, true)] {
        let mut board = idle(how, |sleep| sleep.wake_on_button = false);
        board.app.hal_mut().set_battery_ocv_mv(3_100);
        board.app.hal_mut().button_pressed = stuck_button;
        board.advance(5 * MINUTE_MS, 20);
        let deep = |b: &VirtualBoard| {
            let last = b.app.hal().sleep_log.last().unwrap();
            matches!(last.mode, SleepMode::Deep { .. })
        };
        advance_until(&mut board, 5 * MINUTE_MS, deep);
        assert!(!board.app.boost_enabled());
    }
}

#[test]
fn the_fuel_gauge_counts_time_asleep_as_time_asleep() {
    let mut board = idle(ASLEEP, |_| {});
    let level = board.app.telemetry().battery_pct;
    let slept = asleep_percent(&mut board, 24 * 60 * MINUTE_MS);
    let expected = 100 * WAKE_INTERVAL_MS / CYCLE_MS;
    assert!(
        (expected - 1..=expected + 2).contains(&slept),
        "slept {slept}% of a day"
    );
    let used = level - board.app.telemetry().battery_pct;
    // At 70 mA awake and 250 µA asleep the pack supplies about 245 mAh a day
    // with 5 s windows or 111 mAh with 2 s windows.
    // The gauge shows the usable part between the 4.1 V charger and the cutoff,
    // with a different cell curve from the virtual board. Always awake would
    // cost 1,680 mAh, over a third of the pack.
    assert!((4..=9).contains(&used), "used {used}% in a day");
}

#[test]
fn a_radio_that_stays_silent_restarts_the_chip() {
    let mut board = dark(ASLEEP, |_| {});
    board.app.hal_mut().radio_restart_fails = true;
    let name = BulbName::from_str_trunc("Before");
    board.send_ble_command(&Command::SetName { name }).unwrap();
    let limit_ms = CYCLE_MS + RADIO_START_TIMEOUT_MS;
    advance_until(&mut board, limit_ms, |b| b.app.hal().reboot_count > 0);

    let mut board = board.reboot(ResetReason::Software);
    board.advance(1_000, 16);
    assert!(board.connect_ble());
    assert_eq!(board.app.state().name, name);
}

/// The chip then stays awake, as it did before it could light-sleep.
#[test]
fn a_wake_lock_that_is_never_released_leaves_the_bulb_reachable() {
    let mut board = idle(ASLEEP, |_| {});
    board.app.hal_mut().stuck_wake_lock = true;
    board.advance(CYCLE_MS, 20);
    assert_eq!(asleep_percent(&mut board, 5 * CYCLE_MS), 0);
    advance_until(&mut board, CYCLE_MS, |b| b.app.ble_stats().advertising);
    assert!(board.connect_ble());
}

#[test]
fn hw_sleep_light_gives_the_first_radio_restart_a_full_window_during_a_save() {
    let mut board = VirtualBoard::new();
    plug_in(&mut board, true);
    board.advance(1_000, 16);
    assert!(board.console_cmd("sleep blewake 1").0);
    assert!(board.console_cmd("hw sleep light 30").0);
    advance_until(&mut board, 500, |b| !b.app.drivers_wanted());
    assert!(board.app.storage_stats().dirty);
    assert!(!board.is_light_sleeping());

    // The first radio restart arrives before the two-second save debounce.
    // The short grace period for flushing the USB reply must not apply again.
    advance_until(&mut board, 1_100, |b| b.app.drivers_wanted());
    assert!(board.app.storage_stats().dirty);
    for _ in 0..(BLE_WAKE_WINDOW_MS - 40) / 20 {
        board.advance(20, 20);
        assert!(board.app.drivers_wanted(), "first wake window ended early");
    }
    assert!(!board.app.storage_stats().dirty);
    advance_until(&mut board, 200, VirtualBoard::is_light_sleeping);
}

#[test]
fn hw_sleep_light_runs_the_same_cycle_with_a_computer_attached() {
    let mut board = VirtualBoard::new();
    plug_in(&mut board, true);
    board.advance(1_000, 16);
    let (ok, reply) = board.console_cmd("hw sleep light 600");
    assert!(ok && reply.contains("sleep_scheduled=light"), "{reply}");
    let asleep = asleep_percent(&mut board, 590_000);
    assert!(asleep > 80, "{asleep}%");
    // Wait for the 600 s window to expire naturally so USB wakes without forced console wake.
    advance_until(&mut board, 10_000 + CYCLE_MS, |b| b.app.is_usb_connected());
    let (_, status) = board.console_cmd("hw sleep status");
    let parse_u64 = |key: &str| -> u64 {
        status
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix(key))
            .unwrap_or_else(|| panic!("missing {key} in {status}"))
            .parse()
            .unwrap_or_else(|e| panic!("bad {key} in {status}: {e}"))
    };
    let light_sleeps = parse_u64("light_sleeps=");
    let asleep_s = parse_u64("asleep_s=");
    assert!(light_sleeps >= 16, "light_sleeps={light_sleeps} ({status})");
    assert!(asleep_s >= 480, "asleep_s={asleep_s} ({status})");
    // Afterwards the computer keeps the bulb awake again.
    assert_eq!(asleep_percent(&mut board, 10 * MINUTE_MS), 0);

    // Even a short USB test can finish saving before the computer wakes it again.
    let mut short_board = VirtualBoard::new();
    plug_in(&mut short_board, true);
    short_board.advance(1_000, 16);
    let (ok, _) = short_board.console_cmd("hw sleep light 5");
    assert!(ok);
    short_board.advance(SAVE_DEBOUNCE_MS, 20);
    assert!(
        short_board.is_light_sleeping() || short_board.app.light_sleep_stats().0 > 0,
        "hw sleep light 5 never entered light sleep"
    );
    assert!(!short_board.app.storage_stats().dirty);
    short_board.advance(5_000 - SAVE_DEBOUNCE_MS, 20);
    assert!(short_board.app.drivers_wanted());
}

#[test]
fn pending_deep_sleep_test_does_not_override_low_battery_cutoff() {
    let mut board = VirtualBoard::new();
    board.advance(1_000, 16);
    // Keep the deep sleep test pending via a held SW1 while battery drops into low-battery cutoff.
    board.app.hal_mut().button_pressed = true;
    let (ok, _) = board.console_cmd("hw sleep deep 60");
    assert!(ok);
    board.app.hal_mut().set_battery_ocv_mv(3_100);
    advance_until(&mut board, 15_000, |b| {
        b.app.hal().sleep_log.iter().any(|s| {
            matches!(
                s.mode,
                SleepMode::Deep {
                    low_battery_cutoff: true,
                    ..
                }
            )
        })
    });
    assert!(!board.app.boost_enabled());

    // Across reboot from DeepSleepWakeTimer with the cell still depleted, cutoff remains latched.
    let mut rebooted = board.reboot(ResetReason::DeepSleepWakeTimer);
    rebooted.advance(2_000, 20);
    assert!(!rebooted.app.boost_enabled());
    assert!(rebooted.app.hal().sleep_log.iter().any(|s| {
        matches!(
            s.mode,
            SleepMode::Deep {
                low_battery_cutoff: true,
                ..
            }
        )
    }));
}

#[test]
fn sw1_press_just_before_wake_window_defers_driver_startup() {
    for lead_ms in [10u64, 30] {
        let mut board = idle(ASLEEP, |sleep| sleep.wake_on_button = false);
        let rem = board
            .app
            .hal()
            .light_sleep_remaining_ms()
            .expect("bulb should be in light sleep");
        // Advance to `lead_ms` before the next scheduled wake window, then press SW1.
        board.advance(rem.saturating_sub(lead_ms), 16);
        assert!(!board.app.drivers_wanted());
        board.app.hal_mut().button_pressed = true;
        // Cross the scheduled wake deadline while SW1 is still being sampled/debounced.
        board.advance(lead_ms + 20, 10);
        assert!(
            !board.app.drivers_wanted(),
            "drivers started during SW1 press at wake boundary (lead={lead_ms} ms)"
        );
        // Once the ignored press is released, the deferred wake window starts cleanly.
        board.app.hal_mut().button_pressed = false;
        board.advance(100, 16);
        assert!(
            board.app.drivers_wanted(),
            "deferred wake window never resumed after release (lead={lead_ms} ms)"
        );
    }
}

#[test]
fn light_sleep_uses_250ua_and_consistent_terminal_voltage() {
    use bulb_core::{CONTROLLER_LIGHT_SLEEP_UA, CONTROLLER_SLEEP_UA};

    let mut light_board = idle(ASLEEP, |sleep| sleep.ble_wake_interval_secs = 0);
    assert!(light_board.is_light_sleeping());
    let ocv_mv = light_board.app.hal().snapshot().battery_ocv_mv;
    let term_mv = light_board.app.hal().battery_terminal_mv();
    // At 250 uA across 100 mOhm internal resistance, sag is < 1 mV (unlike 70 mA active draw).
    assert!(
        ocv_mv.abs_diff(term_mv) <= 1,
        "terminal voltage during light sleep sagged unexpectedly: ocv={ocv_mv} term={term_mv}"
    );
    assert_eq!(CONTROLLER_LIGHT_SLEEP_UA, 250);
    assert_eq!(CONTROLLER_SLEEP_UA, 50);

    // Light sleep discharges faster than deep sleep (250 uA vs 50 uA) over the same duration.
    let start_uv = light_board.app.hal().battery_ocv_uv;
    light_board.app.hal_mut().advance_model(60 * MINUTE_MS);
    let light_drop = start_uv - light_board.app.hal().battery_ocv_uv;

    let mut deep_hal = bulb_fw_sim::VirtualPcbHal::new(bulb_fw_sim::VirtualNorFlash::new(4));
    deep_hal.set_battery_ocv_mv((start_uv / 1000) as u16);
    bulb_fw_core::BoardHal::enter_sleep(
        &mut deep_hal,
        SleepMode::Deep {
            wake_after_ms: Some(60 * MINUTE_MS),
            low_battery_cutoff: false,
        },
    );
    let deep_start_uv = deep_hal.battery_ocv_uv;
    deep_hal.advance_model(60 * MINUTE_MS);
    let deep_drop = deep_start_uv - deep_hal.battery_ocv_uv;
    assert!(
        light_drop > deep_drop * 3 && light_drop < deep_drop * 7,
        "expected ~5x discharge ratio (light={light_drop} uV, deep={deep_drop} uV)"
    );
}

#[test]
fn off_bulb_ignores_short_ble_wake_interval_and_short_press_waits_to_start_drivers() {
    // Switched-off bulb must keep 30 s sleep cadence even when `ble_wake_interval_secs = 1`.
    let mut board = idle(OFF, |sleep| sleep.ble_wake_interval_secs = 1);
    let sleeps_before = board.app.light_sleep_stats().0;
    board.advance(2 * CYCLE_MS, 20);
    let sleeps = board.app.light_sleep_stats().0 - sleeps_before;
    assert!((1..=3).contains(&sleeps), "unexpected {sleeps} sleeps");

    // While SW1 is debouncing from sleep, drivers stay off so radio init cannot stall the press.
    let mut board = idle(ASLEEP, |_| {});
    board.app.hal_mut().button_pressed = true;
    board.advance(20, 20);
    assert!(
        !board.app.drivers_wanted(),
        "drivers started before press gesture completed"
    );
    board.advance(40, 20);
    board.app.hal_mut().button_pressed = false;
    board.advance(100, 20);
    assert!(is_lit(&board) && board.app.drivers_wanted());
}

#[test]
fn initial_boot_silent_radio_restarts_even_before_first_advertisement() {
    let mut board = VirtualBoard::new();
    board.app.hal_mut().set_drivers(false);
    board.app.hal_mut().radio_restart_fails = true;
    board.app.mark_radio_present();
    board.app.set_ble_connection_state(false, false);
    advance_until(&mut board, RADIO_START_TIMEOUT_MS + 200, |b| {
        b.app.hal().reboot_count > 0
    });
}

#[test]
fn scheduled_sleep_clears_a_wake_frame_before_boost_starts() {
    let mut board = dark(ASLEEP, |sleep| {
        sleep.fade_out_secs = 0;
        sleep.schedule = DailySchedule {
            enabled: true,
            on_minute: 60,
            off_minute: 1,
        };
    });
    board.advance(10, 10);
    assert!(board.connect_ble());
    board
        .send_ble_command(&Command::SyncClock {
            local_minute_of_day: 0,
            unix_secs: 59,
        })
        .unwrap();
    board.advance(999, 10);
    board.send_ble_command(&Command::Wake).unwrap();
    assert_ne!(
        board.read_ble_frame().unwrap(),
        board.app.hal().physical_leds()
    );

    // The schedule cancels the wake on the very next step, before the rail turns on.
    board.advance(40, 4);
    assert_dark(&board, ASLEEP);
    assert_eq!(
        board.read_ble_frame().unwrap(),
        board.app.hal().physical_leds()
    );
}
