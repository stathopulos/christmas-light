//! Deep host-simulated verification tests for the Rev A Christmas Bulb firmware.
//!
//! Complements the 12-case `bulb-fw-test virtual` suite with deep sweeps and regression checks:
//! all-9-pattern wire timing/power-cap sweep, all-16-opcode GATT + malformed fuzzing + immediate
//! frame freshness, multi-offset & mid-erase NOR power-loss recovery, all-4-button gestures,
//! deep-sleep reset-and-wake clock/schedule/BLE-window recovery, USB console + deferred reboot,
//! and a 24-hour simulated run.

use bulb_core::{
    estimate_led_current_ma, BuiltinPattern, BulbName, Command, CustomPattern, CustomStop,
    DailySchedule, LightMode, Rgbw, SleepConfig, TransitionMode, LED_COUNT, MAX_CUSTOM_STOPS,
};
use bulb_fw_core::{
    encode_frame_spi, BoardHal, BoostOverride, FlashError, ResetReason, SleepMode, StorageManager,
    WakeEvent, BLE_SLEEP_FLUSH_GRACE_MS, BLE_WAKE_WINDOW_MS, BOOST_SETTLE_MS,
    CONSOLE_SLEEP_FLUSH_GRACE_MS, SAVE_DEBOUNCE_MS, SK6812_SPI_BUF_LEN,
};
use bulb_fw_sim::{FlashFault, HardwareViolation, VirtualBoard, VirtualNorFlash, VirtualPcbHal};

#[test]
fn sk6812_power_cap_and_wire_timing_across_all_builtin_patterns() {
    let mut board = VirtualBoard::new();
    board.advance(20, 2);
    board
        .send_ble_command(&Command::SetBrightness { brightness: 255 })
        .unwrap();

    for pat in BuiltinPattern::ALL {
        board
            .send_ble_command(&Command::SetBuiltinPattern {
                pattern: pat,
                params: pat.default_params(),
            })
            .unwrap();
        board.advance(80, 16);
        let phys = board.app.hal().physical_leds();
        assert!(
            estimate_led_current_ma(&phys) <= board.app.state().power_limit_ma,
            "pattern {pat:?} exceeded power cap on physical SK6812 wire"
        );
    }
    assert!(board.app.hal().violations.is_empty());
}

#[test]
fn ble_gatt_all_opcodes_immediate_frame_freshness_and_fuzzing() {
    let mut board = VirtualBoard::new();
    board.advance(20, 4);

    // CHAR_FRAME_UUID must immediately reflect new color/power before the next 16 ms LED tick (S6)
    board
        .send_ble_command(&Command::SetBrightness { brightness: 255 })
        .unwrap();
    board
        .send_ble_command(&Command::SetSolidColor {
            color: Rgbw::new(0, 0, 220, 0),
        })
        .unwrap();
    let immediate_blue = board.read_ble_frame().unwrap();
    assert!(immediate_blue.iter().all(|c| c.b > 150 && c.r == 0));

    board
        .send_ble_command(&Command::SetPower { on: false })
        .unwrap();
    assert_eq!(board.read_ble_frame().unwrap(), [Rgbw::BLACK; LED_COUNT]);

    // Sweep all 16 command opcodes through real binary encode -> GATT write -> GATT read
    let mut stops = [CustomStop::default(); MAX_CUSTOM_STOPS];
    stops[0] = CustomStop {
        color: Rgbw::rgb(255, 0, 0),
        duration_ds: 10,
    };
    stops[1] = CustomStop {
        color: Rgbw::rgb(0, 255, 0),
        duration_ds: 10,
    };

    let cmds = [
        Command::SetPower { on: true },
        Command::SetBrightness { brightness: 210 },
        Command::SetSolidColor {
            color: Rgbw::new(10, 40, 200, 30),
        },
        Command::SetBuiltinPattern {
            pattern: BuiltinPattern::Aurora,
            params: BuiltinPattern::Aurora.default_params(),
        },
        Command::SetCustomPattern {
            custom: CustomPattern::Sequence {
                stops,
                len: 2,
                transition: TransitionMode::Ripple,
                speed: 140,
            },
        },
        Command::SetSleepConfig {
            sleep: SleepConfig {
                timer_mins: 30,
                fade_out_secs: 15,
                schedule: DailySchedule {
                    enabled: true,
                    on_minute: 18 * 60,
                    off_minute: 23 * 60,
                },
                low_battery_mv: 3250,
                wake_on_button: true,
                ble_wake_interval_secs: 45,
            },
        },
        Command::SyncClock {
            local_minute_of_day: 12 * 60,
            unix_secs: 1_766_200_000,
        },
        Command::SetName {
            name: BulbName::from_str_trunc("Front Porch Giant Bulb"),
        },
        Command::SavePreset { slot: 6 },
        Command::RecallPreset { slot: 1 },
        Command::Identify,
        Command::SetPowerLimit { limit_ma: 300 },
        Command::SetBatteryCapacity { capacity_mah: 6000 },
        Command::RequestState,
        Command::SleepNow { fade_out_secs: 0 },
        Command::Wake,
    ];

    for cmd in cmds {
        board.send_ble_command(&cmd).unwrap();
        board.advance(20, 4);
    }

    let decoded_state = board.read_ble_state().unwrap();
    assert_eq!(decoded_state.name.as_str(), "Front Porch Giant Bulb");
    assert_eq!(decoded_state.power_limit_ma, 300);
    assert_eq!(decoded_state.battery_capacity_mah, 6000);

    let malformed: &[&[u8]] = &[
        &[],
        &[0x01],
        &[0x02, 0x01, 0x01],
        &[0x01, 0xFF],
        &[0x01, 0x03, 10, 20],
        &[0x01, 0x0B, 99],
        &[0x01, 0x0A, 25, b'a', b'b'],
        &[0x01, 0x0A, 2, 0xFF, 0xFE],
        &[0x01, 0x09, 0xFF, 0x0F, 0, 0, 0, 0, 0, 0, 0, 0],
    ];
    for pkt in malformed {
        assert!(board.write_gatt_raw(pkt).is_err());
    }
    assert_eq!(
        board.app.ble_stats().command_errors as usize,
        malformed.len()
    );
    assert!(board.app.hal().violations.is_empty());
}

/// Older firmware allowed 720 mA, because it counted up to 2.5 times the real current.
#[test]
fn a_saved_current_limit_moves_into_the_current_range() {
    for (saved, expected) in [(720, 370), (450, 370), (200, 200)] {
        let mut board = VirtualBoard::new();
        board.app.flush_storage_now(true).unwrap();
        let mut storage = StorageManager::new();
        let flash = board.app.hal_mut().flash();
        let mut config = storage.load(flash).unwrap().unwrap();
        config.state.power_limit_ma = saved;
        storage.save(flash, &config).unwrap();
        let board = board.reboot(ResetReason::PowerOn);
        assert_eq!(board.app.state().power_limit_ma, expected);
    }
}

#[test]
fn nor_flash_wear_leveling_multi_offset_torn_writes_and_mid_erase_recovery() {
    let mut board = VirtualBoard::new();
    board.advance(20, 4);

    board
        .send_ble_command(&Command::SetName {
            name: BulbName::from_str_trunc("Garage Roof"),
        })
        .unwrap();
    board
        .send_ble_command(&Command::SavePreset { slot: 7 })
        .unwrap();
    board.advance(SAVE_DEBOUNCE_MS + 100, 100);

    // Wrap across A/B sectors repeatedly (25 commits -> >= 6 sector erases at 4 slots/sector)
    for i in 0..25u8 {
        board
            .send_ble_command(&Command::SetBrightness {
                brightness: 50 + i * 5,
            })
            .unwrap();
        board.app.flush_storage_now(true).unwrap();
    }
    let last_good_brightness = board.app.state().brightness;
    let last_good_seq = board.app.storage_stats().sequence;
    assert!(board.app.hal().flash_ref().total_erases() >= 4);
    assert_eq!(board.app.hal().flash_ref().nor_violations(), 0);

    // Power-loss mid-write across representative offsets (header, payload, CRC)
    for cut_at in [0usize, 16, 256, 512, 1021] {
        board
            .send_ble_command(&Command::SetBrightness { brightness: 13 })
            .unwrap();
        board
            .app
            .hal_mut()
            .flash()
            .inject_fault(FlashFault::PowerLossDuringWrite {
                bytes_before_cut: cut_at,
            });
        assert!(board.app.flush_storage_now(false).is_err());

        board = board.reboot(ResetReason::Brownout);
        assert_eq!(board.app.state().brightness, last_good_brightness);
        assert_eq!(board.app.storage_stats().sequence, last_good_seq);
        assert!(board.app.presets()[7].occupied);
    }

    // Power-loss mid-erase on peer sector when active sector fills up: current sector survives
    while board.app.storage_stats().next_slot < bulb_fw_core::SLOTS_PER_SECTOR {
        board.app.flush_storage_now(true).unwrap();
    }
    let pre_erase_seq = board.app.storage_stats().sequence;
    board
        .app
        .hal_mut()
        .flash()
        .inject_fault(FlashFault::PowerLossDuringErase);
    assert!(board.app.flush_storage_now(false).is_err());

    let board = board.reboot(ResetReason::Brownout);
    assert_eq!(board.app.storage_stats().sequence, pre_erase_seq);
    assert_eq!(board.app.state().brightness, last_good_brightness);
}

#[test]
fn factory_reset_restores_automatic_led_power() {
    let mut board = VirtualBoard::new();
    board.advance(20, 4);
    assert!(board.console_cmd("hw boost off").0);
    board.advance(100, 10);
    assert!(!board.app.boost_enabled());

    assert!(board.console_cmd("hw flash factory-reset").0);
    board.advance(100, 10);
    assert!(board.app.boost_enabled());
}

#[test]
fn factory_reset_survives_a_reboot_after_a_failed_erase() {
    let mut board = VirtualBoard::new();
    let name = BulbName::from_str_trunc("Old Name");
    board.send_ble_command(&Command::SetName { name }).unwrap();
    // Fill the first sector so the newest record is in the second, past the failed erase.
    for _ in 0..5 {
        board.app.flush_storage_now(true).unwrap();
    }

    let flash = board.app.hal_mut().flash();
    flash.inject_fault(FlashFault::PowerLossDuringErase);
    board.app.hal_mut().button_pressed = true;
    board.advance(8_200, 50);
    board.app.hal_mut().button_pressed = false;
    assert_eq!(board.app.flash_errors(), 1);
    board.advance(3_000, 50);

    let board = board.reboot(ResetReason::PowerOn);
    assert_eq!(board.app.state().name.as_str(), "Christmas Bulb");
}

#[test]
fn button_all_four_gestures_and_debounce_timing() {
    let mut board = VirtualBoard::new();
    board.advance(20, 4);
    assert!(board.app.state().power);

    // Clean short press toggles power OFF (30 ms debounce + 2 ms boost shutdown dwell)
    board.app.hal_mut().button_pressed = true;
    board.advance(120, 10);
    board.app.hal_mut().button_pressed = false;
    board.advance(60, 10);
    assert!(!board.app.state().power);
    assert!(!board.app.boost_enabled());

    // Medium hold (1.5 s) recalls next occupied preset and wakes power ON
    board.app.hal_mut().button_pressed = true;
    board.advance(1_500, 20);
    board.app.hal_mut().button_pressed = false;
    board.advance(50, 10);
    assert!(board.app.state().power);
    assert_eq!(board.app.state().active_preset, Some(0));

    // Long hold (3.2 s) triggers Identify flash (verified by distinct white flash pulse on wire)
    board
        .send_ble_command(&Command::SetSolidColor {
            color: Rgbw::new(10, 0, 0, 0),
        })
        .unwrap();
    board.advance(20, 4);
    board.app.hal_mut().button_pressed = true;
    board.advance(3_050, 10);
    assert!(
        board.app.hal().physical_leds().iter().any(|c| c.w > 100),
        "long-hold identify flash never appeared on physical SK6812 wire"
    );
    board.app.hal_mut().button_pressed = false;
    board.advance(50, 10);

    // Very long hold (8.2 s) performs Factory Reset
    board
        .send_ble_command(&Command::SetName {
            name: BulbName::from_str_trunc("Custom Temp Name"),
        })
        .unwrap();
    board.app.hal_mut().button_pressed = true;
    board.advance(8_200, 50);
    board.app.hal_mut().button_pressed = false;
    board.advance(50, 10);
    assert_eq!(board.app.state().name.as_str(), "Christmas Bulb");
    assert!(board.app.hal().violations.is_empty());
}

#[test]
fn factory_reset_cancels_running_sleep_timer_and_fade() {
    for cmd in [
        Command::SetSleepConfig {
            sleep: SleepConfig {
                timer_mins: 1,
                ..SleepConfig::default()
            },
        },
        Command::SleepNow { fade_out_secs: 60 },
    ] {
        let mut board = VirtualBoard::new();
        board.advance(20, 4);
        board.send_ble_command(&cmd).unwrap();
        board.app.hal_mut().button_pressed = true;
        board.advance(8_200, 50);
        board.app.hal_mut().button_pressed = false;
        assert_eq!(board.app.telemetry().sleep_remaining_secs, 0, "{cmd:?}");

        board.advance(120_000, 50);
        assert!(!board.app.is_sleeping(), "{cmd:?}");
        assert!(board.app.state().power, "{cmd:?}");
    }
}

#[test]
fn low_battery_debounce_does_not_trip_on_single_sample() {
    let mut board = VirtualBoard::new();
    board.advance(20, 4);
    board.app.hal_mut().set_battery_ocv_mv(3_120);
    board.advance(2_000, 100);
    assert!(
        !board.app.is_sleeping(),
        "low-battery cutoff tripped before 5-sample debounce completed"
    );
    board.advance(12_000, 250);
    assert!(board.app.is_sleeping());
    assert!(!board.app.boost_enabled());
    assert!(matches!(
        board.app.hal().sleep_log.last().unwrap().mode,
        SleepMode::Deep {
            low_battery_cutoff: true,
            ..
        }
    ));
}

#[test]
fn deep_sleep_timer_wake_restores_clock_schedule_and_ble_window() {
    let mut board = VirtualBoard::new();
    board.advance(20, 4);

    // 1. Multi-wake 30 s deep-sleep cycle: clock at 16:59:00, schedule ON at 17:00, 30 s BLE wake.
    //    Each wake adds 30 s sleep + 5 s BLE window; two cycles (30+5+30 = 65 s) must cross 17:00
    //    AND write ZERO times to NOR flash (volatile state lives in RTC RAM).
    board
        .send_ble_command(&Command::SyncClock {
            local_minute_of_day: 16 * 60 + 59,
            unix_secs: 1_766_199_960, // exact minute boundary (:00)
        })
        .unwrap();
    board
        .send_ble_command(&Command::SetSleepConfig {
            sleep: SleepConfig {
                timer_mins: 0,
                fade_out_secs: 0,
                schedule: DailySchedule {
                    enabled: true,
                    on_minute: 17 * 60,
                    off_minute: 23 * 60,
                },
                low_battery_mv: 3200,
                wake_on_button: false,
                ble_wake_interval_secs: 30,
            },
        })
        .unwrap();
    board
        .send_ble_command(&Command::SleepNow { fade_out_secs: 0 })
        .unwrap();
    board.advance(20, 4);
    assert!(matches!(
        board.app.hal().sleep_log.last().unwrap().mode,
        SleepMode::Deep {
            wake_after_ms: Some(30_000),
            low_battery_cutoff: false
        }
    ));
    let flash_writes_before_wakes = board.app.hal().flash_ref().write_ops();

    // Wake #1 (16:59:30): still sleeping, stays awake for 5 s BLE window, then re-enters Deep sleep
    // with ZERO NOR flash writes!
    let mut board = board.reboot(ResetReason::DeepSleepWakeTimer);
    assert!(board.app.is_sleeping());
    assert!(board.app.telemetry().clock_synced);
    assert_eq!(board.app.telemetry().local_minute_of_day, 16 * 60 + 59);

    board.advance(BLE_WAKE_WINDOW_MS / 2, 100);
    assert!(
        board.app.hal().sleep_log.is_empty(),
        "re-slept before BLE wake window expired"
    );

    board.advance(BLE_WAKE_WINDOW_MS, 200);
    assert!(
        matches!(
            board.app.hal().sleep_log.last().map(|r| r.mode),
            Some(SleepMode::Deep { .. })
        ),
        "periodic deep-sleep timer wake did not return to Deep sleep after BLE window"
    );
    assert_eq!(
        board.app.hal().flash_ref().write_ops(),
        flash_writes_before_wakes,
        "periodic deep-sleep wake cycle must not wear NOR flash"
    );

    // Wake #2 (16:59:30 + 5 s window + 30 s sleep = 17:00:05): crosses on_minute and wakes bulb!
    let board = board.reboot(ResetReason::DeepSleepWakeTimer);
    assert!(
        !board.app.is_sleeping() && board.app.state().power,
        "multi-wake 30 s deep-sleep cycle failed to accumulate sub-minute remainder across 17:00"
    );
    assert_eq!(board.app.telemetry().local_minute_of_day, 17 * 60);

    // 2. Low-battery deep-sleep wake on still-dead cell (3.10 V) crossing schedule on_minute:
    //    Must re-latch cutoff immediately, never energize BOOST_EN, and never arm 5 s BLE window (N2).
    let mut dead = VirtualBoard::new();
    dead.advance(20, 4);
    dead.send_ble_command(&Command::SyncClock {
        local_minute_of_day: 16 * 60 + 45,
        unix_secs: 1_766_200_000,
    })
    .unwrap();
    dead.send_ble_command(&Command::SetSleepConfig {
        sleep: SleepConfig {
            timer_mins: 0,
            fade_out_secs: 0,
            schedule: DailySchedule {
                enabled: true,
                on_minute: 17 * 60,
                off_minute: 23 * 60,
            },
            low_battery_mv: 3200,
            wake_on_button: true,
            ble_wake_interval_secs: 30,
        },
    })
    .unwrap();
    dead.app.hal_mut().set_battery_ocv_mv(3_100);
    dead.advance(14_000, 250);
    assert!(dead.app.is_sleeping());

    let mut dead = dead.reboot(ResetReason::DeepSleepWakeTimer);
    assert!(dead.app.is_sleeping());
    assert!(dead.app.battery_reading().low_battery_cutoff);
    assert!(!dead.app.state().power);
    // Mirror ESP32-C3 main(): immediate zero-delta step() before BT/RF init must re-enter deep sleep (M1).
    let outcome = dead.step_now();
    assert!(!dead.app.boost_enabled());
    assert!(matches!(
        outcome.sleep_entered,
        Some(SleepMode::Deep {
            low_battery_cutoff: true,
            ..
        })
    ));

    // 2b. After recovering past low-batt hysteresis (3.34 V) across a 30-min deep sleep that
    //     crosses schedule on_minute with 20 min remaining on a small pack, VirtualBulb's
    //     synthetic discharge must not swallow the scheduled wake (M2).
    let mut recovered = VirtualBoard::new();
    recovered.advance(20, 4);
    recovered
        .send_ble_command(&Command::SetBatteryCapacity { capacity_mah: 2000 })
        .unwrap();
    recovered
        .send_ble_command(&Command::SyncClock {
            local_minute_of_day: 16 * 60 + 50,
            unix_secs: 1_766_200_000,
        })
        .unwrap();
    recovered
        .send_ble_command(&Command::SetSleepConfig {
            sleep: SleepConfig {
                timer_mins: 0,
                fade_out_secs: 0,
                schedule: DailySchedule {
                    enabled: true,
                    on_minute: 17 * 60,
                    off_minute: 23 * 60,
                },
                low_battery_mv: 3200,
                wake_on_button: true,
                ble_wake_interval_secs: 30,
            },
        })
        .unwrap();
    recovered
        .send_ble_command(&Command::SetBrightness { brightness: 255 })
        .unwrap();
    recovered.app.hal_mut().set_battery_ocv_mv(3_100);
    recovered.advance(14_000, 250);
    assert!(recovered.app.is_sleeping());
    // Simulate wall-charging back to 3.34 V during the 30-min low-battery deep sleep
    recovered.app.hal_mut().set_battery_ocv_mv(3_340);
    let recovered = recovered.reboot(ResetReason::DeepSleepWakeTimer);
    assert!(
        !recovered.app.is_sleeping() && recovered.app.state().power,
        "30-min deep sleep crossing on_minute after battery recovery must wake bulb (M2)"
    );

    // 3. Light-sleep WakeEvent::Timer with a 30 s post-wake timestamp jump still honors full 5 s BLE window (N1),
    //    and an explicit SleepNow from a connected BLE client clears the wake window and sleeps after grace (M5).
    let mut light = VirtualBoard::new();
    light.app.hal_mut().next_light_sleep_wake = WakeEvent::Timer;
    light.advance(20, 4);
    light
        .send_ble_command(&Command::SleepNow { fade_out_secs: 0 })
        .unwrap();
    // Advance one tick at a time until enter_sleep() just returned WakeEvent::Timer (Pending window)
    while light.app.hal().sleep_log.is_empty() {
        light.advance(2, 2);
    }
    assert_eq!(light.app.hal().sleep_log.len(), 1);
    // Simulate hardware light sleep advancing wall clock by 30 s before the very next step()
    light.advance(30_000, 30_000);
    assert_eq!(
        light.app.hal().sleep_log.len(),
        1,
        "post-sleep jump must arm BLE window from post-wake now_ms instead of expiring immediately"
    );
    light.advance(BLE_WAKE_WINDOW_MS / 2, 100);
    assert_eq!(light.app.hal().sleep_log.len(), 1);
    light.advance(BLE_WAKE_WINDOW_MS, 200);
    let sleeps_after_natural = light.app.hal().sleep_log.len();
    assert!(sleeps_after_natural >= 2);
    // On the next wake window, a connected BLE client explicitly commands SleepNow (M5)
    light.app.set_ble_connection_state(true, false);
    light
        .send_ble_command(&Command::SleepNow { fade_out_secs: 0 })
        .unwrap();
    light.advance(BLE_SLEEP_FLUSH_GRACE_MS + 100, 50);
    assert!(
        light.app.hal().sleep_log.len() > sleeps_after_natural,
        "explicit SleepNow from connected BLE client must clear active wake window and sleep after grace"
    );
}

#[test]
fn usb_console_commands_and_deferred_reboot() {
    let mut board = VirtualBoard::new();
    board.advance(25, 5);

    let (ok, info) = board.console_cmd("hw info");
    assert!(ok, "hw info failed: {info}");
    assert!(info.contains("ESP32-C3-MINI-1-N4"));
    // The last line survives only if all of the help fits the board's buffer.
    let (_, help) = board.console_cmd("help");
    assert!(help.contains("Shared bulb_core::text_cmd grammar"));

    let (ok, _) = board.console_cmd("hw led raw 4 0 200 0 0");
    assert!(ok);
    board.advance(20, 4);
    let phys = board.app.hal().physical_leds();
    assert!(phys[4].g > 150 && phys[0] == Rgbw::BLACK);

    let (ok, _) = board.console_cmd("hw led resume");
    assert!(ok);
    let (ok, msg) = board.console_cmd("pattern fire speed=150");
    assert!(ok, "{msg}");
    assert!(matches!(
        board.app.state().mode,
        LightMode::Builtin {
            pattern: BuiltinPattern::Fire,
            ..
        }
    ));

    let (ok, verify_out) = board.console_cmd("hw flash verify");
    assert!(ok, "{verify_out}");
    assert!(verify_out.contains("OK flash_verify"));

    // Deferred reboot: command writes response first without triggering hardware reset yet (S7)
    let (ok, reb) = board.console_cmd("reboot");
    assert!(ok && reb.contains("OK rebooting"));
    assert!(board.app.reboot_requested());
    assert_eq!(board.app.hal().reboot_count, 0);
    board.app.execute_pending_reboot();
    assert_eq!(board.app.hal().reboot_count, 1);
}

#[test]
fn hw_perf_reports_frame_times_since_the_last_call() {
    let mut board = VirtualBoard::new();
    for elapsed_us in [800, 900, 4_000] {
        board.app.record_frame_time(elapsed_us);
    }
    let (_, first) = board.console_cmd("hw perf");
    assert_eq!(first, "OK frames=3 frame_avg_us=1900 frame_max_us=4000\n");
    let (_, second) = board.console_cmd("hw perf");
    assert_eq!(second, "OK frames=0 frame_avg_us=0 frame_max_us=0\n");
}

#[test]
fn manual_overrides_cannot_defeat_low_battery_shutdown() {
    let mut board = VirtualBoard::new();
    board.advance(20, 4);

    // Activate both LED walk and boost ForceOn overrides before battery drops.
    let (ok, _) = board.console_cmd("hw led walk");
    assert!(ok);
    let (ok, _) = board.console_cmd("hw boost on");
    assert!(ok);
    assert_eq!(board.app.boost_override(), BoostOverride::ForceOn);

    board.app.hal_mut().set_battery_ocv_mv(3_100);
    board.advance(14_000, 250);

    assert!(board.app.is_sleeping());
    assert!(board.app.battery_reading().low_battery_cutoff);
    assert!(
        !board.app.boost_enabled(),
        "BOOST_EN remained active despite low-battery cutoff"
    );
    assert!(matches!(
        board.app.hal().sleep_log.last().map(|r| r.mode),
        Some(SleepMode::Deep {
            low_battery_cutoff: true,
            ..
        })
    ));

    // Re-issuing overrides while cutoff is latched must keep boost off.
    let (ok, boost_out) = board.console_cmd("hw boost on");
    assert!(ok && boost_out.contains("io6=0"));
    let (ok, _) = board.console_cmd("hw led walk");
    assert!(ok);
    board.advance(20, 4);
    assert!(!board.app.boost_enabled());
}

#[test]
fn wake_and_set_power_do_not_clear_low_battery_latch_while_depleted() {
    let mut board = VirtualBoard::new();
    board.advance(20, 4);
    board.app.hal_mut().set_battery_ocv_mv(3_100);

    // Repeated Wake / SetPower(true) during EMA settling and 5-sample debounce must not prevent cutoff.
    for _ in 0..15 {
        board.advance(1_000, 100);
        board.send_ble_command(&Command::Wake).unwrap();
        board
            .send_ble_command(&Command::SetPower { on: true })
            .unwrap();
    }
    board.advance(50, 10);
    assert!(board.app.battery_reading().low_battery_cutoff);
    assert!(board.app.is_sleeping());
    assert!(!board.app.boost_enabled());

    // Once latched, Wake / SetPower(true) with USB detached must keep cutoff latched.
    board.send_ble_command(&Command::Wake).unwrap();
    board
        .send_ble_command(&Command::SetPower { on: true })
        .unwrap();
    board.advance(50, 10);
    assert!(board.app.battery_reading().low_battery_cutoff);
    assert!(board.app.is_sleeping());
    assert!(!board.app.boost_enabled());

    // 1. Explicit threshold reconfiguration clears the latch.
    let mut relaxed = board.app.state().sleep;
    relaxed.low_battery_mv = 2_900;
    board
        .send_ble_command(&Command::SetSleepConfig { sleep: relaxed })
        .unwrap();
    assert!(!board.app.battery_reading().low_battery_cutoff);

    // Re-latch at 3.20 V threshold, then verify USB attachment clears it.
    let mut default_sleep = board.app.state().sleep;
    default_sleep.low_battery_mv = 3_200;
    board
        .send_ble_command(&Command::SetSleepConfig {
            sleep: default_sleep,
        })
        .unwrap();
    board.advance(10_000, 250);
    assert!(board.app.battery_reading().low_battery_cutoff);
    board.app.hal_mut().usb_host_attached = true;
    board.send_ble_command(&Command::Wake).unwrap();
    board.advance(20, 4);
    assert!(!board.app.battery_reading().low_battery_cutoff);
    assert!(!board.app.is_sleeping());

    // Detach USB, re-latch, then verify real voltage recovery clears it.
    board.app.hal_mut().usb_host_attached = false;
    board.advance(10_000, 250);
    assert!(board.app.battery_reading().low_battery_cutoff);
    board.app.hal_mut().set_battery_ocv_mv(3_600);
    board.advance(10_000, 250);
    assert!(!board.app.battery_reading().low_battery_cutoff);
    board.send_ble_command(&Command::Wake).unwrap();
    assert!(!board.app.is_sleeping());
}

#[test]
fn failed_boot_flash_scan_refuses_writes_and_preserves_existing_config() {
    let mut board = VirtualBoard::new();
    board.advance(20, 4);
    board
        .send_ble_command(&Command::SetName {
            name: BulbName::from_str_trunc("Saved Config"),
        })
        .unwrap();
    board.app.flush_storage_now(true).unwrap();

    // Clone persisted flash and inject a transient read error during the next boot scan.
    let mut flash = board.app.hal().flash_ref().clone();
    let writes_before = flash.write_ops();
    let erases_before = flash.total_erases();
    flash.inject_fault(FlashFault::ReadError);
    let mut bad_boot = VirtualBoard::boot_with_hal(VirtualPcbHal::new(flash), 1_000);

    assert!(!bad_boot.app.storage_stats().scan_ok);
    assert!(bad_boot.app.flash_errors() >= 1);

    // Mutate state and advance past debounce: no automatic writes or erases may happen.
    bad_boot
        .send_ble_command(&Command::SetName {
            name: BulbName::from_str_trunc("Should Not Write"),
        })
        .unwrap();
    bad_boot.advance(SAVE_DEBOUNCE_MS + 500, 100);
    assert_eq!(
        bad_boot.app.flush_storage_now(true),
        Err(FlashError::NotInitialized)
    );
    let (reb_ok, reb_msg) = bad_boot.console_cmd("reboot");
    assert!(!reb_ok && reb_msg.contains("ERR"));
    assert!(!bad_boot.app.run_selfcheck(bad_boot.now_ms()).storage_ok);
    assert_eq!(bad_boot.app.hal().flash_ref().write_ops(), writes_before);
    assert_eq!(bad_boot.app.hal().flash_ref().total_erases(), erases_before);

    // Next clean boot recovers the original persisted configuration untouched.
    let recovered = bad_boot.reboot(ResetReason::PowerOn);
    assert!(recovered.app.storage_stats().scan_ok);
    assert_eq!(recovered.app.state().name.as_str(), "Saved Config");
}

#[test]
fn adc_failure_fails_diag_selfcheck_and_hw_adc() {
    let mut hal = VirtualPcbHal::new(VirtualNorFlash::new(4));
    hal.inject_adc_error = true;
    let mut board = VirtualBoard::boot_with_hal(hal, 0);
    assert!(!board.app.battery_reading().last_sample_ok);

    board.app.hal_mut().inject_adc_error = true;
    let (ok, out) = board.console_cmd("diag selfcheck");
    assert!(!ok, "diag selfcheck must fail on ADC error: {out}");
    assert!(out.contains("\"adc_plausible\":false"));
    assert!(out.contains("\"pass\":false"));

    board.app.hal_mut().inject_adc_error = true;
    let (ok, out) = board.console_cmd("hw adc");
    assert!(!ok && out.contains("ERR adc_read_failed"));
}

#[test]
fn button_wake_press_is_consumed_until_release() {
    let mut board = VirtualBoard::new();
    board.advance(20, 4);
    board.app.hal_mut().next_light_sleep_wake = WakeEvent::Button;
    board
        .send_ble_command(&Command::SleepNow { fade_out_secs: 0 })
        .unwrap();

    // User presses SW1 while bulb enters light sleep, waking it immediately while still held.
    board.app.hal_mut().button_pressed = true;
    board.advance(10, 2);
    assert!(!board.app.is_sleeping());
    assert!(board.app.state().power);

    // Continue holding for 120 ms, then release SW1: must stay ON (no second toggle).
    board.advance(120, 10);
    board.app.hal_mut().button_pressed = false;
    board.advance(100, 10);
    assert!(
        board.app.state().power,
        "releasing SW1 after GPIO wake falsely toggled power off"
    );

    // A subsequent independent short press + release still toggles power OFF.
    board.app.hal_mut().button_pressed = true;
    board.advance(100, 10);
    board.app.hal_mut().button_pressed = false;
    board.advance(60, 10);
    assert!(!board.app.state().power);
}

#[test]
fn scheduled_wake_subtracts_sub_minute_time() {
    let mut board = VirtualBoard::new();
    board.advance(20, 4);
    board
        .send_ble_command(&Command::SyncClock {
            local_minute_of_day: 16 * 60 + 59,
            unix_secs: 1_766_200_000, // :40 past the minute
        })
        .unwrap();
    board
        .send_ble_command(&Command::SetSleepConfig {
            sleep: SleepConfig {
                timer_mins: 0,
                fade_out_secs: 0,
                schedule: DailySchedule {
                    enabled: true,
                    on_minute: 17 * 60,
                    off_minute: 23 * 60,
                },
                low_battery_mv: 3200,
                wake_on_button: false,
                ble_wake_interval_secs: 0,
            },
        })
        .unwrap();

    // Immediately at 16:59:40, planned wake interval is 20 s (not 60 s).
    assert_eq!(
        board.app.planned_sleep_mode(),
        SleepMode::Deep {
            wake_after_ms: Some(20_000),
            low_battery_cutoff: false,
        }
    );

    // Advance 15 s to 16:59:55 -> planned wake interval is 5 s.
    board.advance(15_000, 500);
    assert_eq!(
        board.app.planned_sleep_mode(),
        SleepMode::Deep {
            wake_after_ms: Some(5_000),
            low_battery_cutoff: false,
        }
    );
}

#[test]
fn virtual_pcb_accumulates_fractional_discharge_and_catches_boost_disable_violation() {
    // 1. Fractional discharge and taper-charge accumulation at 60 FPS (16 ms ticks).
    let mut hal = VirtualPcbHal::new(VirtualNorFlash::new(4));
    hal.set_boost_enable(true);
    hal.advance_model(BOOST_SETTLE_MS);
    let mut spi = [0u8; SK6812_SPI_BUF_LEN];
    encode_frame_spi(&[Rgbw::new(100, 0, 0, 0); LED_COUNT], &mut spi);
    hal.transmit_led_spi(&spi).unwrap();

    let start_uv = hal.battery_ocv_uv;
    for _ in 0..600 {
        hal.advance_model(16);
    }
    assert!(
        hal.battery_ocv_uv < start_uv,
        "battery_ocv_uv truncated to 0 uV per 16 ms frame"
    );

    // Taper charge near 4.10 V at 16 ms frames must also accumulate cleanly.
    hal.set_battery_ocv_mv(4_060);
    hal.usb_vbus_present = true;
    let taper_start = hal.battery_ocv_uv;
    for _ in 0..600 {
        hal.advance_model(16);
    }
    assert!(
        hal.battery_ocv_uv > taper_start,
        "taper charge truncated to 0 uV per 16 ms frame"
    );

    // 2. Negative test: disabling boost while non-black LED data is active without idle-low fires violation.
    hal.set_boost_enable(false);
    assert!(
        hal.violations
            .iter()
            .any(|v| matches!(v, HardwareViolation::BoostDisabledWhileDataActive { .. })),
        "expected BoostDisabledWhileDataActive violation, got {:?}",
        hal.violations
    );
}

#[test]
fn console_hw_boost_off_reports_rail_state_and_hw_sleep_deep_waits_for_tx_flush() {
    let mut board = VirtualBoard::new();
    board.advance(20, 4);

    // While rail is Ready, `hw boost off` transitions through ShuttingDown before Off.
    let (ok, off_out) = board.console_cmd("hw boost off");
    assert!(ok && off_out.contains("rail=ShuttingDown"), "{off_out}");
    board.advance(10, 2);
    let (ok, status_out) = board.console_cmd("hw boost");
    assert!(ok && status_out.contains("io6=0") && status_out.contains("rail=Off"));

    // With LEDs already off, `hw sleep deep` refreshes cached GATT State immediately and waits
    // CONSOLE_SLEEP_FLUSH_GRACE_MS before entering hardware sleep.
    let (ok, sleep_out) = board.console_cmd("hw sleep deep 5");
    assert!(ok && sleep_out.contains("OK sleep_scheduled=deep"));
    assert!(!board.read_ble_state().unwrap().power);
    assert!(board.read_ble_telemetry().unwrap().is_sleeping);
    assert!(board.app.gatt_snapshot().state_dirty);
    board.advance(CONSOLE_SLEEP_FLUSH_GRACE_MS / 2, 5);
    assert!(
        board.app.hal().sleep_log.is_empty(),
        "entered deep sleep before USB TX flush grace elapsed"
    );
    board.advance(CONSOLE_SLEEP_FLUSH_GRACE_MS, 5);
    assert!(matches!(
        board.app.hal().sleep_log.first().map(|r| r.mode),
        Some(SleepMode::Deep {
            wake_after_ms: Some(5_000),
            low_battery_cutoff: false
        })
    ));
}

#[test]
fn gatt_notification_ack_preserves_newer_dirty_flag() {
    let mut board = VirtualBoard::new();
    board.advance(20, 4);
    let old_seq = board.app.gatt_snapshot().state_seq;
    assert!(board.app.gatt_snapshot().state_dirty);

    // A newer state change arrives while the previous notification is in flight.
    board
        .send_ble_command(&Command::SetBrightness { brightness: 123 })
        .unwrap();
    let new_seq = board.app.gatt_snapshot().state_seq;
    assert_ne!(old_seq, new_seq);

    // Acknowledging the stale seq increments sent count but keeps state_dirty=true for the newer update.
    board
        .app
        .acknowledge_gatt_notifications(Some((old_seq, true)), None, None);
    assert!(board.app.gatt_snapshot().state_dirty);
    assert_eq!(board.app.ble_stats().state_notifications, 1);

    // Acknowledging the latest seq with sent=false clears dirty without bumping notification count.
    board
        .app
        .acknowledge_gatt_notifications(Some((new_seq, false)), None, None);
    assert!(!board.app.gatt_snapshot().state_dirty);
    assert_eq!(board.app.ble_stats().state_notifications, 1);
}

#[test]
fn changing_ble_wake_interval_while_sleeping_clears_standby_deadline() {
    let mut board = VirtualBoard::new();
    board.app.hal_mut().next_light_sleep_wake = WakeEvent::BleOrConsole;
    board.advance(20, 4);

    let mut cfg = board.app.state().sleep;
    cfg.wake_on_button = true;
    cfg.ble_wake_interval_secs = 30;
    board
        .send_ble_command(&Command::SetSleepConfig { sleep: cfg })
        .unwrap();
    board
        .send_ble_command(&Command::SleepNow { fade_out_secs: 0 })
        .unwrap();
    board.advance(20, 4);
    assert!(board.app.is_sleeping());
    assert!(!board.app.should_ble_advertise(board.now_ms()));

    // Setting ble_wake_interval_secs to 0 cancels the previously queued 30 s standby window.
    cfg.ble_wake_interval_secs = 0;
    board
        .send_ble_command(&Command::SetSleepConfig { sleep: cfg })
        .unwrap();
    board.advance(40_000, 1_000);
    assert!(
        !board.app.should_ble_advertise(board.now_ms()),
        "queued standby BLE wake window fired after interval was set to 0"
    );

    // Changing to a non-zero interval recalculates from now_ms and opens a fresh wake window.
    cfg.ble_wake_interval_secs = 5;
    board
        .send_ble_command(&Command::SetSleepConfig { sleep: cfg })
        .unwrap();
    board.advance(20, 10);
    assert!(!board.app.should_ble_advertise(board.now_ms()));
    board.advance(5_000, 500);
    assert!(board.app.should_ble_advertise(board.now_ms()));
}

#[test]
fn simulated_24_hour_schedule_and_flash_wear() {
    let mut board = VirtualBoard::new();
    board.app.hal_mut().next_light_sleep_wake = WakeEvent::Timer;
    board.advance(20, 4);

    board
        .send_ble_command(&Command::SyncClock {
            local_minute_of_day: 16 * 60 + 50,
            unix_secs: 1_766_200_000,
        })
        .unwrap();
    board
        .send_ble_command(&Command::SetSleepConfig {
            sleep: SleepConfig {
                timer_mins: 0,
                fade_out_secs: 10,
                schedule: DailySchedule {
                    enabled: true,
                    on_minute: 17 * 60,
                    off_minute: 23 * 60,
                },
                low_battery_mv: 3200,
                wake_on_button: true,
                ble_wake_interval_secs: 60,
            },
        })
        .unwrap();
    board
        .send_ble_command(&Command::SetBuiltinPattern {
            pattern: BuiltinPattern::Christmas,
            params: BuiltinPattern::Christmas.default_params(),
        })
        .unwrap();
    board
        .send_ble_command(&Command::SleepNow { fade_out_secs: 0 })
        .unwrap();
    board.advance(20, 4);
    assert!(board.app.is_sleeping());

    let mut saw_active = false;
    let mut saw_sleep_after_23 = false;
    for step in 0..5_760u64 {
        board.advance(15_000, 15_000);
        if !board.app.is_sleeping() && board.app.state().power {
            saw_active = true;
        }
        if step > 1_800 && board.app.is_sleeping() {
            saw_sleep_after_23 = true;
        }
    }

    assert!(saw_active, "daily schedule 17:00 ON never woke the bulb");
    assert!(
        saw_sleep_after_23,
        "daily schedule 23:00 OFF never slept the bulb"
    );
    assert!(board.app.hal().violations.is_empty());
    assert_eq!(board.app.hal().flash_ref().nor_violations(), 0);
    assert!(board.app.hal().flash_ref().total_erases() <= 2);
}
