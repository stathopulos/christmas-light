//! What a person would notice if the firmware's battery, sleep or reporting rules broke.
//!
//! Mutation testing (see docs/builds.md) found these. The breaks passed every other test.

use std::fmt::Write;

use bulb_core::{Command, DailySchedule, Rgbw, SleepConfig, LED_COUNT};
use bulb_fw_core::adc::LOW_BATT_HYSTERESIS_MV;
use bulb_fw_core::{
    compute_next_wake_ms, decode_and_verify_spi_waveform, encode_frame_spi, BatteryMonitor,
    BoardHal, BoostOverride, FixedResponse, LineBuffer, PersistedConfig, ResetReason, SleepMode,
    StorageManager, ADC_SAMPLE_INTERVAL_MS, BLE_WAKE_WINDOW_MS, SAVE_DEBOUNCE_MS,
    SK6812_SPI_BUF_LEN, SK6812_SPI_HZ,
};
use bulb_fw_sim::{FlashFault, VirtualBoard, VirtualNorFlash};
use bulb_testkit::strategies::*;
use proptest::collection::vec;
use proptest::prelude::*;

const CUTOFF_MV: u16 = 3_200;

/// No timer, schedule or fade, and the default cutoff.
fn plain_sleep() -> SleepConfig {
    SleepConfig {
        fade_out_secs: 0,
        low_battery_mv: CUTOFF_MV,
        ..SleepConfig::default()
    }
}

fn send(board: &mut VirtualBoard, commands: &[Command]) {
    for cmd in commands {
        board.send_ble_command(cmd).unwrap();
    }
}

fn blue() -> Command {
    Command::SetSolidColor {
        color: Rgbw::rgb(0, 0, 120),
    }
}

/// Run until the chip enters deep sleep, and return how long it asked to sleep.
fn until_deep_sleep(board: &mut VirtualBoard) -> u64 {
    for _ in 0..2_000 {
        if let Some(mode) = board.advance(20, 20).sleep_entered {
            let SleepMode::Deep { wake_after_ms, .. } = mode else {
                panic!("entered {mode:?}");
            };
            return wake_after_ms.unwrap();
        }
    }
    panic!("never went to sleep");
}

/// The voltage reading of a monitor fed `mv` once a second, and whether it cut the LEDs off.
fn feed(monitor: &mut BatteryMonitor, now: &mut u64, mv: u16) -> (u16, bool) {
    *now += ADC_SAMPLE_INTERVAL_MS;
    let reading = monitor.push_sample(mv / 2, *now, CUTOFF_MV, false);
    (reading.battery_mv, reading.low_battery_cutoff)
}

proptest! {
    #![proptest_config(bulb_testkit::config())]

    /// A cell recovers a little when the LEDs go off. Lighting it again right away would take it
    /// down to the cutoff over and over.
    #[test]
    fn a_depleted_battery_has_to_recover_before_the_bulb_lights(
        rebound in (0..LOW_BATT_HYSTERESIS_MV / 2).prop_map(|half| half * 2), secs in 1..200usize,
    ) {
        let mut monitor = BatteryMonitor::default();
        let mut now = 0;
        for _ in 0..30 {
            feed(&mut monitor, &mut now, CUTOFF_MV - 50);
        }
        for _ in 0..secs {
            prop_assert!(feed(&mut monitor, &mut now, CUTOFF_MV + rebound).1, "lit at +{rebound} mV");
        }
        let recovered = (0..60).any(|_| !feed(&mut monitor, &mut now, CUTOFF_MV + LOW_BATT_HYSTERESIS_MV).1);
        prop_assert!(recovered, "stayed off after the battery recovered");
    }

    /// The median of five drops up to two wrong readings, whatever they say.
    #[test]
    fn wrong_samples_do_not_move_the_battery_reading(
        good in vec(1_800..1_810u16, 25), bad in any::<[u16; 2]>(), at in 5..20usize, apart in 1..5usize,
    ) {
        let mut monitor = BatteryMonitor::default();
        let mut now = 0;
        for (i, good) in good.into_iter().enumerate() {
            let adc = if i == at { bad[0] } else if i == at + apart { bad[1] } else { good };
            let (mv, _) = feed(&mut monitor, &mut now, adc.saturating_mul(2));
            prop_assert!((3_600..=3_620).contains(&mv), "read {mv} mV after sample {i}");
        }
    }

    /// The buffer is reused, so nothing from the last frame may be left in it.
    #[test]
    fn an_led_frame_replaces_everything_in_the_buffer(frame in frame(), old in any::<u8>()) {
        let mut spi = [old; SK6812_SPI_BUF_LEN];
        encode_frame_spi(&frame, &mut spi);
        let wave = decode_and_verify_spi_waveform(&spi, SK6812_SPI_HZ).unwrap();
        prop_assert_eq!(wave.leds, frame);
        // 10 us low before the first bit, and about 310 us after the last (docs/firmware.md).
        prop_assert_eq!(&spi[..4], &[0; 4]);
        prop_assert!(spi[4] != 0);
        prop_assert!((300..=320).contains(&wave.reset_low_us), "{} us", wave.reset_low_us);
    }

    #[test]
    fn the_chip_wakes_by_itself_only_for_a_reason(
        mut cfg in sleep_config(), now in minute_of_day(), sub_ms in 0..60_000u16, synced in any::<bool>(),
    ) {
        cfg.ble_wake_interval_secs = 0;
        cfg.schedule.enabled = false;
        prop_assert_eq!(compute_next_wake_ms(&cfg, synced, now, sub_ms), None);
        cfg.schedule.enabled = true;
        prop_assert_eq!(compute_next_wake_ms(&cfg, false, now, sub_ms), None);
        // Put to sleep during the minute it switched on, it sleeps until tomorrow.
        cfg.schedule.on_minute = now;
        let tomorrow = 1440 * 60_000 - u64::from(sub_ms);
        prop_assert_eq!(compute_next_wake_ms(&cfg, true, now, sub_ms), Some(tomorrow));
    }
}

proptest! {
    #![proptest_config(bulb_testkit::slow_config())]

    /// The clock only runs while the chip is awake, so each wake has to add the time asleep.
    /// Without that, the schedule drifts by up to a minute at every wake.
    #[test]
    fn the_clock_keeps_time_through_deep_sleep(
        minute in minute_of_day(), secs in 0..60u64, interval in 20..=600u16, depleted in any::<bool>(),
    ) {
        let mut board = VirtualBoard::new();
        let sleep = SleepConfig {
            wake_on_button: false,
            ble_wake_interval_secs: interval,
            ..plain_sleep()
        };
        send(&mut board, &[
            Command::SetSleepConfig { sleep },
            Command::SyncClock { local_minute_of_day: minute, unix_secs: secs },
        ]);
        let mut clock_ms = u64::from(minute) * 60_000 + secs * 1000;
        if depleted {
            board.app.hal_mut().set_battery_ocv_mv(3_000);
        }
        for _ in 0..4 {
            if !depleted {
                board.console_cmd(&format!("hw sleep deep {interval}"));
            }
            let before = board.now_ms();
            let asleep_ms = until_deep_sleep(&mut board);
            prop_assert_eq!(asleep_ms, if depleted { 30 * 60_000 } else { u64::from(interval) * 1000 });
            clock_ms += board.now_ms() - before;
            let kept = board.app.hal().rtc_retention.unwrap();
            prop_assert_eq!(
                u64::from(kept.local_minute_of_day) * 60_000 + u64::from(kept.sub_minute_ms),
                clock_ms % (1440 * 60_000)
            );
            clock_ms += asleep_ms;
            board = board.reboot(ResetReason::DeepSleepWakeTimer);
        }
    }

    /// Each erase wears the flash out a little, so four saves share one, whatever restarts between.
    #[test]
    fn four_saves_cost_one_erase(reboots in vec(any::<bool>(), 17)) {
        let mut flash = VirtualNorFlash::new(2);
        let mut storage = StorageManager::new();
        storage.load(&mut flash).unwrap();
        for reboot in reboots {
            if reboot {
                storage = StorageManager::new();
                storage.load(&mut flash).unwrap();
            }
            storage.save(&mut flash, &PersistedConfig::default()).unwrap();
        }
        prop_assert_eq!(flash.total_erases(), 4);
    }
}

/// Sending the same state or an unchanged animation again and again keeps the radio busy, and
/// a missed frame makes the animation stutter.
#[test]
fn a_steady_bulb_draws_smoothly_and_only_reports_telemetry() {
    for step_ms in [1, 4, 7, 16] {
        let mut board = VirtualBoard::new();
        send(&mut board, &[blue()]);
        board.advance(5_000, 16);
        let before = (
            board.app.gatt_snapshot().clone(),
            board.app.frames_transmitted(),
        );
        board.advance(10_000, step_ms);
        let after = board.app.gatt_snapshot();
        assert_eq!(
            after.state_seq, before.0.state_seq,
            "sent an unchanged state"
        );
        assert_eq!(
            after.frame_seq, before.0.frame_seq,
            "sent an unchanged frame"
        );
        // Once a second, and once more when the battery is sampled.
        let telemetry = after.telemetry_seq - before.0.telemetry_seq;
        assert!(
            (9..=22).contains(&telemetry),
            "{telemetry} telemetry updates in 10 s"
        );
        // 16 ms apart, rounded up to whole steps.
        let frames = u64::from(board.app.frames_transmitted() - before.1);
        let ideal = 10_000 / (16u64.div_ceil(step_ms) * step_ms);
        assert!(
            frames.abs_diff(ideal) <= 1,
            "{frames} frames in 10 s, not {ideal}"
        );
    }
}

#[test]
fn a_wake_from_low_battery_sleep_checks_for_recovery() {
    for (margin_mv, lights) in [(110, false), (130, true)] {
        let mut board = VirtualBoard::new();
        let schedule = DailySchedule {
            enabled: true,
            on_minute: 10,
            off_minute: 600,
        };
        send(
            &mut board,
            &[
                Command::SetSleepConfig {
                    sleep: SleepConfig {
                        schedule,
                        ..plain_sleep()
                    },
                },
                Command::SyncClock {
                    local_minute_of_day: 0,
                    unix_secs: 0,
                },
            ],
        );
        board.app.hal_mut().battery_internal_mohm = 0;
        board.app.hal_mut().set_battery_ocv_mv(3_000);
        until_deep_sleep(&mut board);
        // The schedule wants the light on during this sleep.
        let charged = CUTOFF_MV + margin_mv;
        board.app.hal_mut().set_battery_ocv_mv(charged);
        let mut board = board.reboot(ResetReason::DeepSleepWakeTimer);
        board.advance(100, 4);
        assert_eq!(board.app.boost_enabled(), lights, "{charged} mV");
    }
}

/// A connected app keeps the radio on during sleep, but not at the cost of the battery.
#[test]
fn a_connected_app_cannot_keep_a_depleted_bulb_awake() {
    let mut board = VirtualBoard::new();
    send(
        &mut board,
        &[
            Command::SetSleepConfig {
                sleep: plain_sleep(),
            },
            Command::SleepNow { fade_out_secs: 0 },
        ],
    );
    for _ in 0..2_000 {
        if !board.app.hal().sleep_log.is_empty() {
            break;
        }
        board.advance(4, 4);
    }
    assert!(!board.app.hal().sleep_log.is_empty(), "never entered sleep");
    // The app connects in the Bluetooth window after the first wake.
    board.advance(31_000, 100);
    assert!(board.connect_ble());
    board.advance(2 * BLE_WAKE_WINDOW_MS, 100);
    assert_eq!(board.app.hal().sleep_log.len(), 1, "dropped the app");

    board.app.hal_mut().set_battery_ocv_mv(3_000);
    board.advance(20_000, 100);
    assert!(matches!(
        board.app.hal().sleep_log.last().unwrap().mode,
        SleepMode::Deep {
            low_battery_cutoff: true,
            ..
        }
    ));
}

/// Advertising costs far more than standby, so a sleeping bulb advertises only during wake windows.
#[test]
fn a_sleeping_bulb_is_discoverable_briefly_and_regularly() {
    let mut board = VirtualBoard::new();
    let sleep = SleepConfig {
        ble_wake_interval_secs: 60,
        ..plain_sleep()
    };
    send(
        &mut board,
        &[
            Command::SetSleepConfig { sleep },
            Command::SleepNow { fade_out_secs: 0 },
        ],
    );
    board.advance(1_000, 20);
    let mut on_air_ms = 0;
    let cycle_ms = u64::from(sleep.ble_wake_interval_secs) * 1_000 + BLE_WAKE_WINDOW_MS;
    for _ in 0..20 * cycle_ms / 100 {
        board.advance(100, 20);
        on_air_ms += 100 * u64::from(board.app.should_ble_advertise());
    }
    let windows = on_air_ms / BLE_WAKE_WINDOW_MS;
    assert!((19..=21).contains(&windows), "{on_air_ms} ms on air");
}

/// The published check value of this CRC. A weaker sum would load damaged settings, and any other
/// would refuse the settings saved by the previous firmware.
#[test]
fn saved_settings_carry_a_standard_checksum() {
    assert_eq!(bulb_fw_core::storage::crc32(b"123456789"), 0xCBF4_3926);
}

/// Flash wears out with every save, and settings that are never saved are lost with the power.
#[test]
fn dragging_a_slider_saves_once() {
    let mut board = VirtualBoard::new();
    board.advance(SAVE_DEBOUNCE_MS + 100, 20);
    let before = board.app.hal().flash_ref().write_ops();
    for brightness in 1..=100 {
        send(&mut board, &[Command::SetBrightness { brightness }]);
        board.advance(100, 20);
    }
    assert_eq!(board.app.hal().flash_ref().write_ops(), before);
    board.advance(SAVE_DEBOUNCE_MS, 20);
    assert_eq!(board.app.hal().flash_ref().write_ops(), before + 1);
    let board = board.reboot(ResetReason::PowerOn);
    assert_eq!(board.app.state().brightness, 100);
}

/// Each try can erase a flash sector, which wears it out and holds up the lights.
#[test]
fn a_failing_save_is_not_retried_at_every_frame() {
    for asleep in [false, true] {
        let mut board = VirtualBoard::new();
        board.app.hal_mut().stuck_wake_lock = true;
        board.advance(SAVE_DEBOUNCE_MS + 100, 20);
        send(&mut board, &[Command::SetBrightness { brightness: 90 }]);
        if asleep {
            send(&mut board, &[Command::SleepNow { fade_out_secs: 0 }]);
        }
        let before = board.app.hal().flash_ref().write_ops();
        for _ in 0..500 {
            let bad_cell = FlashFault::BitFlipAfterWrite {
                byte_offset: 40,
                bit_mask: 1,
            };
            board.app.hal_mut().flash().inject_fault(bad_cell);
            board.advance(20, 20);
        }
        let tries = board.app.hal().flash_ref().write_ops() - before;
        assert!(
            (4..=6).contains(&tries),
            "{tries} in 10 s, asleep: {asleep}"
        );

        board.app.hal_mut().flash().clear_fault();
        board.advance(SAVE_DEBOUNCE_MS + 100, 20);
        let board = board.reboot(ResetReason::PowerOn);
        assert_eq!(board.app.state().brightness, 90, "asleep: {asleep}");
    }
}

/// A transient save failure just before non-emergency deep sleep still gets one last chance once
/// flash recovers, and erasing flash clears any earlier backoff.
#[test]
fn deep_sleep_gets_one_final_save_retry_and_erase_clears_backoff() {
    let mut board = VirtualBoard::new();
    send(
        &mut board,
        &[Command::SetSleepConfig {
            sleep: plain_sleep(),
        }],
    );
    board.advance(SAVE_DEBOUNCE_MS + 100, 20);

    // Trigger one failed debounced save, then let flash recover and enter deep sleep within 2 s.
    send(&mut board, &[Command::SetBrightness { brightness: 135 }]);
    board
        .app
        .hal_mut()
        .flash()
        .inject_fault(FlashFault::BitFlipAfterWrite {
            byte_offset: 40,
            bit_mask: 1,
        });
    board.advance(SAVE_DEBOUNCE_MS + 20, 20);
    assert!(board.app.storage_stats().dirty);

    board.app.hal_mut().flash().clear_fault();
    board.console_cmd("hw sleep deep 60");
    until_deep_sleep(&mut board);
    let board = board.reboot(ResetReason::DeepSleepWakeTimer);
    assert_eq!(board.app.state().brightness, 135);

    // If flash stays broken, deep sleep spends at most one last-chance retry rather than looping.
    let mut board = VirtualBoard::new();
    send(
        &mut board,
        &[Command::SetSleepConfig {
            sleep: plain_sleep(),
        }],
    );
    board.advance(SAVE_DEBOUNCE_MS + 100, 20);
    send(&mut board, &[Command::SetBrightness { brightness: 125 }]);
    let bad_cell = FlashFault::BitFlipAfterWrite {
        byte_offset: 40,
        bit_mask: 1,
    };
    board.app.hal_mut().flash().inject_fault(bad_cell);
    board.advance(SAVE_DEBOUNCE_MS + 20, 20);
    let writes_after_first_fail = board.app.hal().flash_ref().write_ops();
    board.console_cmd("hw sleep deep 60");
    for _ in 0..25 {
        board.app.hal_mut().flash().inject_fault(bad_cell);
        board.advance(20, 20);
    }
    assert_eq!(
        board.app.hal().flash_ref().write_ops(),
        writes_after_first_fail + 1
    );

    // An erase clears any prior failure backoff so a new edit saves before deep sleep within 2 s.
    let mut board = VirtualBoard::new();
    send(&mut board, &[Command::SetBrightness { brightness: 77 }]);
    board
        .app
        .hal_mut()
        .flash()
        .inject_fault(FlashFault::BitFlipAfterWrite {
            byte_offset: 40,
            bit_mask: 1,
        });
    board.advance(SAVE_DEBOUNCE_MS + 20, 20);
    assert!(board.app.storage_stats().dirty);
    board.app.hal_mut().flash().clear_fault();
    board.app.erase_storage_all().unwrap();
    send(
        &mut board,
        &[
            Command::SetSleepConfig {
                sleep: plain_sleep(),
            },
            Command::SetBrightness { brightness: 145 },
        ],
    );
    board.console_cmd("hw sleep deep 60");
    until_deep_sleep(&mut board);
    let board = board.reboot(ResetReason::PowerOn);
    assert_eq!(board.app.state().brightness, 145);
}

#[test]
fn nothing_powers_the_leds_of_a_bulb_that_shows_no_light() {
    for cmd in [
        Command::SetBrightness { brightness: 0 },
        Command::SetPower { on: false },
    ] {
        let mut board = VirtualBoard::new();
        board.advance(100, 4);
        assert!(board.app.boost_enabled());
        send(&mut board, &[cmd]);
        board.advance(100, 4);
        assert!(!board.app.boost_enabled(), "{cmd:?}");
        // The LEDs are told to go dark before their power is cut.
        let hal = board.app.hal();
        assert!(hal.last_black_frame_at_ms().unwrap() < hal.last_boost_disabled_at_ms().unwrap());

        // Identify is for finding a bulb, so it must show on a dark one.
        send(&mut board, &[Command::Identify]);
        let flashed = (0..100).any(|_| {
            board.advance(4, 4);
            board.app.hal().physical_leds()[0].w > 0
        });
        assert!(flashed, "{cmd:?}");
        board.advance(2_000, 4);
        assert!(!board.app.boost_enabled(), "{cmd:?}");
    }
}

/// Apps sync the clock and read the state by themselves. Only a person's command ends the test.
#[test]
fn a_command_from_an_app_ends_a_led_test() {
    let mut board = VirtualBoard::new();
    assert!(board.console_cmd("hw led red").0);
    send(
        &mut board,
        &[
            Command::SyncClock {
                local_minute_of_day: 0,
                unix_secs: 0,
            },
            Command::RequestState,
        ],
    );
    board.advance(100, 4);
    let red = board.app.hal().physical_leds()[0];
    assert_eq!(red, Rgbw::rgb(red.r, 0, 0));
    assert!(red.r > 0);
    send(&mut board, &[blue()]);
    board.advance(100, 4);
    let leds = board.app.hal().physical_leds();
    assert!(leds.iter().all(|led| led.r == 0 && led.b > 0), "{leds:?}");
}

/// Walking along the wire shows which LED is broken or placed wrong.
#[test]
fn the_led_walk_lights_each_led_in_turn() {
    let mut board = VirtualBoard::new();
    board.advance(20, 4);
    assert!(board.console_cmd("hw led walk").0);
    board.advance(100, 10);
    for step in 0..100 {
        let leds = board.app.hal().physical_leds();
        for (i, led) in leds.into_iter().enumerate() {
            assert_eq!(
                led != Rgbw::BLACK,
                i == step % LED_COUNT,
                "LED {i} at step {step}"
            );
        }
        board.advance(350, 10);
    }
}

/// Without the app, holding the button is the only way to change the light.
#[test]
fn holding_the_button_goes_through_the_saved_presets_in_order() {
    let mut board = VirtualBoard::new();
    // The factory fills slots 0 to 5. Slot 6 stays empty.
    send(
        &mut board,
        &[
            blue(),
            Command::SavePreset { slot: 7 },
            Command::Wake,
            blue(),
        ],
    );
    let mut seen = Vec::new();
    for _ in 0..9 {
        board.app.hal_mut().button_pressed = true;
        board.advance(1_500, 20);
        board.app.hal_mut().button_pressed = false;
        board.advance(100, 20);
        seen.push(board.app.state().active_preset.unwrap());
    }
    assert_eq!(seen, [0, 1, 2, 3, 4, 5, 7, 0, 1]);
}

#[test]
fn every_characteristic_stays_dirty_until_its_newest_value_is_sent() {
    let mut board = VirtualBoard::new();
    board.advance(100, 4);
    let seqs = |board: &VirtualBoard| {
        let gatt = board.app.gatt_snapshot();
        [gatt.state_seq, gatt.telemetry_seq, gatt.frame_seq]
    };
    let dirty = |board: &VirtualBoard| {
        let gatt = board.app.gatt_snapshot();
        [gatt.state_dirty, gatt.telemetry_dirty, gatt.frame_dirty]
    };
    let ack = |board: &mut VirtualBoard, [state, telemetry, frame]: [u32; 3]| {
        board.app.acknowledge_gatt_notifications(
            Some((state, true)),
            Some((telemetry, true)),
            Some((frame, true)),
        );
    };
    let old = seqs(&board);
    send(&mut board, &[blue()]);
    ack(&mut board, old);
    assert_eq!(dirty(&board), [true; 3], "dropped a newer value");
    let new = seqs(&board);
    ack(&mut board, new);
    assert_eq!(
        dirty(&board),
        [false; 3],
        "would send the same value forever"
    );
}

#[test]
fn a_new_name_is_advertised_once() {
    let mut board = VirtualBoard::new();
    board.app.acknowledge_adv_name_updated();
    send(&mut board, &[blue()]);
    assert!(!board.advance(4, 4).adv_name_changed);
    let name = bulb_core::BulbName::from_str_trunc("Porch");
    send(&mut board, &[Command::SetName { name }]);
    assert!(board.advance(4, 4).adv_name_changed);
    board.app.acknowledge_adv_name_updated();
    assert!(!board.advance(4, 4).adv_name_changed);
}

#[test]
fn a_calibration_applies_at_once_and_after_a_reboot() {
    let mut board = VirtualBoard::new();
    board.app.hal_mut().set_battery_ocv_mv(3_600);
    board.advance(30_000, 100);
    let before = board.app.telemetry();
    assert!(board.console_cmd("hw adc cal 1100").0);
    board.advance(30_000, 100);
    for _ in 0..2 {
        let after = board.app.telemetry();
        // 10% more than 3.6 V, less the drop under load.
        assert!((3_900..=3_960).contains(&after.battery_mv), "{after:?}");
        assert!(after.battery_pct > before.battery_pct + 20, "{after:?}");
        let (_, out) = board.console_cmd("hw adc");
        assert!(out.contains("gain_permille=1100"), "{out}");
        board = board.reboot(ResetReason::PowerOn);
        board.advance(1_000, 100);
    }
}

/// LEDs pull the voltage of a pack with bad contacts down by 0.15 V at once. The level must not follow it.
#[test]
fn switching_the_light_on_does_not_drop_the_level() {
    let mut board = VirtualBoard::new();
    board.app.hal_mut().battery_internal_mohm = 300;
    board.app.hal_mut().set_battery_ocv_mv(3_800);
    let mut board = board.reboot(ResetReason::PowerOn);
    send(&mut board, &[Command::SetBrightness { brightness: 255 }]);
    let light = |board: &mut VirtualBoard, color, secs| {
        send(board, &[Command::SetSolidColor { color }]);
        // The real frame rate, because the load is averaged over every frame.
        for _ in 0..secs {
            board.advance(1_000, 16);
        }
        board.app.telemetry()
    };
    let white = Rgbw::new(255, 255, 255, 255);
    light(&mut board, white, 60);
    let dim = light(&mut board, Rgbw::rgb(20, 0, 0), 300);
    for color in [white, Rgbw::rgb(20, 0, 0), white] {
        for _ in 0..60 {
            let t = light(&mut board, color, 1);
            let change = t.battery_pct.abs_diff(dim.battery_pct);
            assert!(change <= 3, "{dim:?} {t:?}");
        }
    }
    let lit = light(&mut board, white, 10);
    assert!(lit.battery_mv + 150 < dim.battery_mv, "{dim:?} {lit:?}");
}

/// Cells settle for hours after a charge, and sleep itself uses almost nothing.
#[test]
fn a_long_sleep_after_a_charge_does_not_change_the_level() {
    let mut board = VirtualBoard::new();
    board.app.hal_mut().set_battery_ocv_mv(3_700);
    let mut board = board.reboot(ResetReason::PowerOn);
    board.advance(60_000, 100);
    board.app.hal_mut().usb_vbus_present = true;
    // Still at the full charge current, which unsettles the cells most.
    board.advance(1_800_000, 100);
    board.app.hal_mut().usb_vbus_present = false;
    // The bulb wakes up dark, so compare the voltage without the load of the LEDs.
    send(&mut board, &[Command::SetPower { on: false }]);
    board.advance(60_000, 100);
    let before = board.app.telemetry();
    assert!(board.console_cmd("hw sleep deep 14400").0);
    until_deep_sleep(&mut board);
    let mut board = board.reboot(ResetReason::DeepSleepWakeTimer);
    board.advance(3_000, 100);
    let after = board.app.telemetry();
    let change = after.battery_pct.abs_diff(before.battery_pct);
    assert!(change <= 2, "{before:?} {after:?}");
    assert!(
        after.battery_mv + 20 < before.battery_mv,
        "{before:?} {after:?}"
    );
}

/// The remaining runtime is what the battery page is for.
#[test]
fn runtime_follows_the_load_and_the_configured_capacity() {
    let mut board = VirtualBoard::new();
    send(&mut board, &[blue()]);
    let mut runtime = |capacity_mah| {
        send(&mut board, &[Command::SetBatteryCapacity { capacity_mah }]);
        board.advance(120_000, 100);
        let t = board.app.telemetry();
        let measured = board.app.battery_reading().runtime_mins;
        assert_eq!(t.estimated_runtime_mins, measured);
        let full_mah = f64::from(t.estimated_runtime_mins) / 60.0 * f64::from(t.estimated_ma)
            / f64::from(t.battery_pct)
            * 100.0;
        // The charger stops at 4.1 V and the bulb at 3.2 V, which leaves about 90% of the pack.
        let share = full_mah / f64::from(capacity_mah);
        assert!(
            (0.75..1.05).contains(&share),
            "{share:.2} of the pack: {t:?}"
        );
    };
    runtime(5_000);
    runtime(2_500);
    runtime(10_000);
}

#[test]
fn using_the_app_does_not_forget_the_pack_but_a_factory_reset_does() {
    let mut board = VirtualBoard::new();
    // Near full the gauge doesn't learn the capacity.
    board.app.hal_mut().set_battery_ocv_mv(3_700);
    send(
        &mut board,
        &[Command::SetBatteryCapacity {
            capacity_mah: 3_000,
        }],
    );
    board.advance(1_800_000, 100);
    let learned = board.app.fuel_gauge().learned_capacity_mah();
    assert_ne!(learned, 3_000);
    send(&mut board, &[Command::SetBrightness { brightness: 90 }]);
    assert_eq!(board.app.fuel_gauge().learned_capacity_mah(), learned);

    assert!(board.console_cmd("hw flash factory-reset").0);
    let learned = board.app.fuel_gauge().learned_capacity_mah();
    assert!((4_900..=5_100).contains(&learned), "{learned} mAh");
}

/// The meter's capacitor needs a second to recover from each reading, even a failed one.
#[test]
fn a_failing_battery_meter_is_not_read_more_often() {
    let mut board = VirtualBoard::new();
    board.advance(1_000, 100);
    let before = board.app.adc_errors();
    for _ in 0..100 {
        board.app.hal_mut().inject_adc_error = true;
        board.advance(100, 100);
    }
    let failures = board.app.adc_errors() - before;
    assert!((9..=11).contains(&failures), "{failures} in 10 s");
    assert!(!board.app.battery_reading().last_sample_ok);
}

#[test]
fn the_console_accepts_corrections_while_typing() {
    let mut line = LineBuffer::<32>::new();
    let mut type_in = |text: &str| {
        let lines = text
            .bytes()
            .filter_map(|b| line.push_byte(b).map(str::to_string));
        lines.collect::<Vec<_>>()
    };
    assert_eq!(type_in("\x08hw inf\x08\x7Ffo\r\n"), ["hw ifo"]);
    assert_eq!(type_in("name Noël 🎄\x08⭐\r\n"), ["name Noël ⭐"]);
    // Arrow keys and other control codes don't end up in the command.
    assert_eq!(type_in("sta\x01\x1Btus\x00\n"), ["status"]);

    let mut out = FixedResponse::<8>::new();
    out.write_str("0123456789").unwrap();
    out.clear();
    assert!(!out.is_truncated());
    out.write_str("next").unwrap();
    assert_eq!(out.as_str(), "next");
}

#[test]
fn cutoff_clears_a_color_requested_while_boost_was_forced_off() {
    let mut board = VirtualBoard::new();
    assert!(board.console_cmd("hw boost off").0);
    board.advance(100, 4);
    assert!(board.connect_ble());
    send(&mut board, &[blue()]);
    let black = [Rgbw::BLACK; LED_COUNT];
    let preview = board.read_ble_frame().unwrap();
    assert_ne!(preview, black);
    assert_eq!(board.app.hal().physical_leds(), black);

    board.app.hal_mut().set_battery_ocv_mv(3_100);
    board.advance(15_000, 100);
    assert!(board.app.battery_reading().low_battery_cutoff);
    assert!(board.console_cmd("hw boost auto").0);
    board.step_now();
    assert_eq!(board.app.hal().physical_leds(), black);
    assert_eq!(board.read_ble_frame().unwrap(), black);

    // USB clears the cutoff. Stay asleep with the client connected until it asks for light.
    board.app.hal_mut().usb_host_attached = true;
    board.advance(100, 4);
    let seq = board.app.gatt_snapshot().frame_seq;
    board
        .app
        .acknowledge_gatt_notifications(None, None, Some((seq, true)));
    let writes = board.app.frames_transmitted();
    board.advance(60_000, 20);
    assert!(board.app.ble_stats().connected);
    assert_eq!(board.app.gatt_snapshot().frame_seq, seq);
    assert!(!board.app.gatt_snapshot().frame_dirty);
    assert_eq!(board.app.frames_transmitted(), writes);

    send(&mut board, &[Command::Wake, blue()]);
    board.advance(100, 4);
    assert_eq!(board.app.hal().physical_leds(), preview);
    assert_eq!(board.read_ble_frame().unwrap(), preview);
}

#[test]
fn console_overrides_end_when_asked_to() {
    let mut board = VirtualBoard::new();
    for (line, on) in [("off", false), ("auto", true), ("off", false), ("on", true)] {
        assert!(board.console_cmd(&format!("hw boost {line}")).0);
        board.advance(100, 4);
        assert_eq!(board.app.boost_enabled(), on, "hw boost {line}");
    }
    assert!(
        !board.console_cmd("hw led raw 9 1 1 1").0,
        "there is no LED 9"
    );
    assert!(board.console_cmd("hw boost auto").0);
    assert!(board.console_cmd("hw sleep deep 7").0);
    board.advance(200, 4);
    assert!(matches!(
        board.app.hal().sleep_log[0].mode,
        SleepMode::Deep {
            wake_after_ms: Some(7_000),
            ..
        }
    ));
}

/// The serial console is the only way to find out what is wrong with a board.
#[test]
fn the_console_shows_what_the_board_is_doing() {
    let mut board = VirtualBoard::new();
    for (line, expected) in [("hw led", "tx_errs=0"), ("hw flash", "errs=0")] {
        let (_, out) = board.console_cmd(line);
        assert!(out.contains(expected), "{out}");
    }
    send(&mut board, &[Command::SetPowerLimit { limit_ma: 300 }]);
    board.advance(SAVE_DEBOUNCE_MS + 100, 20);
    let mut board = board.reboot(ResetReason::Brownout);
    let (_, out) = board.console_cmd("hw info");
    assert!(
        out.contains("boot_count=2 reset=brownout clean_prev=false"),
        "{out}"
    );
    assert!(board.console_cmd("reboot").0);
    let mut board = board.reboot(ResetReason::Software);
    assert!(!board.app.reboot_requested());
    board.advance(SAVE_DEBOUNCE_MS + 100, 20);
    board.app.set_ble_connection_state(true, false);
    send(&mut board, &[Command::RequestState]);
    board.app.hal_mut().usb_host_attached = true;
    board.app.hal_mut().inject_adc_error = true;
    board.advance(1_100, 20);
    board.app.hal_mut().inject_led_tx_error = true;
    board.app.hal_mut().button_pressed = true;
    board.advance(100, 20);
    board
        .app
        .hal_mut()
        .flash()
        .inject_fault(FlashFault::BitFlipAfterWrite {
            byte_offset: 40,
            bit_mask: 1,
        });
    let (ok, out) = board.console_cmd("hw flash verify");
    assert!(!ok && out.starts_with("ERR"), "{out}");

    let frames = board.app.frames_transmitted();
    assert!(frames > 100);
    for (line, expected) in [
        (
            "hw info",
            vec!["boot_count=3 reset=software clean_prev=true"],
        ),
        ("hw pins", vec!["IO6_boost_en=1", "IO9_sw1_pressed=1 usb=1"]),
        (
            "hw button",
            vec!["raw_pressed=true debounced_pressed=true press_count=1"],
        ),
        ("hw led", vec!["tx_errs=1", "cap_ma=300"]),
        ("hw ble", vec!["connected=true adv=false cmds=1 cmd_errs=0"]),
        ("hw flash", vec!["seq=3", "scan_ok=true"]),
        (
            "diag state",
            vec![
                "\"power\":true",
                "\"ble_connected\":true",
                "\"button_presses\":1",
            ],
        ),
        (
            "diag selfcheck",
            vec!["\"pass\":true", "\"tx_errs\":1,\"adc_errs\":1"],
        ),
    ] {
        let (_, out) = board.console_cmd(line);
        for part in expected {
            assert!(out.contains(part), "{line}: no {part} in {out}");
        }
    }
    let leds = board.app.hal().physical_leds();
    assert_eq!(board.app.last_rendered_frame(), leds);
    assert_ne!(leds, [Rgbw::BLACK; LED_COUNT]);

    board.app.hal_mut().button_pressed = false;
    board.app.hal_mut().usb_host_attached = false;
    board.advance(100, 20);
    let (_, out) = board.console_cmd("hw button");
    assert!(
        out.contains("raw_pressed=false debounced_pressed=false"),
        "{out}"
    );
    let (_, out) = board.console_cmd("hw pins");
    assert!(out.contains("usb=0"), "{out}");
}

#[test]
fn malformed_usb_lines_cannot_run_a_partial_command() {
    let mut line = LineBuffer::<32>::new();
    let received: Vec<_> = b"o\xffn\nstatus\n"
        .iter()
        .filter_map(|&byte| line.push_byte(byte).map(str::to_string))
        .collect();
    assert_eq!(received, ["status"]);

    let mut board = VirtualBoard::new();
    assert!(board.console_cmd("name Noël 🎄").0);
    assert!(board.console_cmd("hw flash save").0);
    let before = *board.app.state();
    for command in [
        "hw flash factory-reset later",
        "hw flash erase now",
        "hw boost of",
        "hw boost on off",
        "hw adc cal 900 extra",
        "hw led raw 4 9 9 9 white",
        "hw led raw 4 9 9 9 0 extra",
        "hw led red 9",
        "hw sleep deep 1h",
        "hw sleep deep 1 h",
        "reboot later",
        "update 0101 extra",
        "sleep now fdae=1",
        "ble ble on",
    ] {
        let (ok, reply) = board.console_cmd(command);
        assert!(!ok && reply.starts_with("ERR"), "{command}: {reply}");
        assert_eq!(board.app.state(), &before);
        assert!(!board.app.reboot_requested());
        assert!(board.app.test_led_override().is_none());
        assert_eq!(board.app.boost_override(), BoostOverride::Auto);
        assert_eq!(board.app.adc_gain_permille(), 1000);
    }
    assert!(board.console_cmd("hw flash verify").0);
}
