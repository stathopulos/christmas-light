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
    encode_frame_spi, BoardHal, BoostOverride, CrashKind, CrashRecord, FlashError, ResetReason,
    SleepMode, StorageManager, BLE_WAKE_WINDOW_MS, BOOST_SETTLE_MS, CONSOLE_SLEEP_FLUSH_GRACE_MS,
    SAVE_DEBOUNCE_MS, SK6812_SPI_BUF_LEN,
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
                wake_on_button: true,
                ble_wake_interval_secs: 30,
            },
        })
        .unwrap();
    assert!(board.console_cmd("hw sleep deep 30").0);
    board.advance(100, 4);
    assert!(matches!(
        board.app.hal().sleep_log.last().unwrap().mode,
        SleepMode::Deep {
            wake_after_ms: Some(30_000),
            low_battery_cutoff: false
        }
    ));
    let flash_writes_before_wakes = board.app.hal().flash_ref().write_ops();

    // Wake #1 (16:59:30): still sleeping, and stays awake for a BLE window with ZERO NOR flash writes!
    let mut board = board.reboot(ResetReason::DeepSleepWakeTimer);
    assert!(board.app.is_sleeping());
    assert!(board.app.telemetry().clock_synced);
    assert_eq!(board.app.telemetry().local_minute_of_day, 16 * 60 + 59);

    board.advance(BLE_WAKE_WINDOW_MS / 2, 100);
    assert!(
        board.app.hal().sleep_log.is_empty(),
        "re-slept before BLE wake window expired"
    );

    board.advance(BLE_WAKE_WINDOW_MS / 4, 100);
    assert!(board.app.is_sleeping());
    assert!(board.console_cmd("hw sleep deep 30").0);
    board.advance(100, 4);
    assert_eq!(
        board.app.hal().flash_ref().write_ops(),
        flash_writes_before_wakes,
        "periodic deep-sleep wake cycle must not wear NOR flash"
    );

    // Wake #2 (16:59:30 + 4 s awake + 30 s sleep = 17:00:04): crosses on_minute and wakes bulb!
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
}

#[test]
fn usb_console_excludes_simulator_commands_even_inside_ble_inspection() {
    use bulb_core::text_cmd::{parse_text_command, TextAction};

    let mut board = VirtualBoard::new();
    assert_eq!(
        parse_text_command("sim tick 1s", board.app.state()),
        Ok(TextAction::SimTickMs(1000))
    );
    for line in [
        "sim tick 1s",
        "SIM button",
        "ble sim tick 1s",
        r#"ble "sim battery 3500""#,
    ] {
        let (ok, out) = board.console_cmd(line);
        assert!(!ok && out.contains("simulator-only"), "{line}: {out}");
    }
}

#[test]
fn usb_console_sleep_settings_survive_power_loss() {
    let mut board = VirtualBoard::new();
    let original = board.app.state().sleep;
    let (ok, packet) = board.console_cmd(r#"ble "sleep blewake 1""#);
    assert!(ok && packet.starts_with("gatt ("), "{packet}");
    assert_eq!(board.app.state().sleep, original);

    for line in ["sleep blewake 1", "sleep button off", "sleep fade 45s"] {
        let (ok, out) = board.console_cmd(line);
        assert!(ok, "{line}: {out}");
    }
    let expected = SleepConfig {
        ble_wake_interval_secs: 1,
        wake_on_button: false,
        fade_out_secs: 45,
        ..original
    };
    for line in ["sleep blewake 65536", "sleep button", "sleep fade 1 2"] {
        let (ok, out) = board.console_cmd(line);
        assert!(!ok && out.starts_with("ERR "), "{line}: {out}");
        assert_eq!(board.app.state().sleep, expected);
    }
    let (ok, out) = board.console_cmd("hw sleep");
    assert!(
        ok && out.contains("wake_on_btn=false ble_wake_s=1 "),
        "{out}"
    );

    board.advance(SAVE_DEBOUNCE_MS + 100, 20);
    let mut board = board.reboot(ResetReason::PowerOn);
    assert_eq!(board.app.state().sleep, expected);
    assert!(board.console_cmd("sleep blewake 30").0);
    assert!(board.console_cmd("hw sleep").1.contains("ble_wake_s=30 "));
}

#[test]
fn usb_lists_every_custom_preset_in_the_board_response_buffer() {
    let mut board = VirtualBoard::new();
    board
        .send_ble_command(&Command::SetCustomPattern {
            custom: CustomPattern::default(),
        })
        .unwrap();
    for slot in 0..bulb_core::PRESET_COUNT {
        board
            .send_ble_command(&Command::SavePreset { slot: slot as u8 })
            .unwrap();
    }
    let (ok, response) = board.console_cmd("presets");
    assert!(ok);
    assert_eq!(
        response.matches("custom:seq(").count(),
        bulb_core::PRESET_COUNT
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
    assert!(help.contains("sleep blewake"));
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
    // Asleep, the battery is only measured in the wake windows.
    board.advance(45_000, 250);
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
    // It looks again every 30 minutes.
    board.advance(31 * 60_000, 250);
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
    assert!(!bad_boot.app.reboot_requested());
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
        SleepMode::Light {
            wake_after_ms: Some(20_000),
        }
    );

    // Advance 15 s to 16:59:55 -> planned wake interval is 5 s.
    board.advance(15_000, 500);
    assert_eq!(
        board.app.planned_sleep_mode(),
        SleepMode::Light {
            wake_after_ms: Some(5_000),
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
fn simulated_24_hour_schedule_and_flash_wear() {
    let mut board = VirtualBoard::new();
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

/// Reset the board the way a crash does.
fn crash(mut board: VirtualBoard, kind: CrashKind, uptime_ms: u64) -> VirtualBoard {
    board.app.hal_mut().rtc_crash = Some(CrashRecord::new(kind, uptime_ms, [7; 32]));
    board.reboot(ResetReason::Crash)
}

#[test]
fn last_crash_stays_until_cleared_or_replaced() {
    let reported = |board: &mut VirtualBoard, uptime_ms: u64, kind: &str| {
        let (_, record) = board.console_cmd("hw crash");
        let (_, selfcheck) = board.console_cmd("diag selfcheck");
        record.starts_with(&format!("OK crash={kind} uptime_ms={uptime_ms} "))
            && selfcheck.contains(&format!("\"last_crash\":\"{kind}\""))
    };
    let mut board = VirtualBoard::new();
    assert_eq!(board.console_cmd("hw crash").1, "OK crash=none\n");
    board.console_cmd("brightness 175");
    board.console_cmd("hw flash save");

    let mut board = crash(board, CrashKind::Hang, 1);
    assert!(reported(&mut board, 1, "hang"));
    let mut board = crash(board, CrashKind::Panic, 2);
    assert!(reported(&mut board, 2, "panic"));
    assert_eq!(board.app.state().brightness, 175);

    // A factory reset and pulling the batteries are what people try first.
    assert!(board.console_cmd("hw flash factory-reset").0);
    let mut board = board.reboot(ResetReason::PowerOn);
    assert!(reported(&mut board, 2, "panic"));
    let erases = board.app.hal().flash_ref().total_erases();
    let mut board = board.reboot(ResetReason::Software);
    assert_eq!(board.app.hal().flash_ref().total_erases(), erases);

    assert!(board.console_cmd("hw crash clear").0);
    for reason in [ResetReason::Software, ResetReason::PowerOn] {
        board = board.reboot(reason);
        assert_eq!(board.console_cmd("hw crash").1, "OK crash=none\n");
    }
}

#[test]
fn a_flash_error_does_not_hide_a_crash() {
    for fault in [
        FlashFault::PowerLossDuringErase,
        FlashFault::PowerLossDuringWrite {
            bytes_before_cut: 9,
        },
    ] {
        let mut board = VirtualBoard::new();
        board.app.hal_mut().flash().inject_fault(fault);
        let mut board = crash(board, CrashKind::Panic, 3);
        let errors = board.app.flash_errors();
        assert!(board.console_cmd("hw crash").1.contains("uptime_ms=3 "));
        assert_eq!(errors, 1);

        // The next start copies it again.
        let board = board.reboot(ResetReason::Software);
        assert_eq!(board.app.flash_errors(), 0);
        let mut board = board.reboot(ResetReason::PowerOn);
        assert!(board.console_cmd("hw crash").1.contains("uptime_ms=3 "));
    }
}

#[test]
fn third_quick_crash_is_a_temporary_boot_even_after_edits_and_clear() {
    let mut board = VirtualBoard::new();
    for cmd in [
        "brightness 175",
        "name Keepsake",
        "preset save 1",
        "powerlimit 123",
        "clock 12:00",
        "hw flash save",
    ] {
        assert!(board.console_cmd(cmd).0, "{cmd}");
    }
    let saved = *board.app.state();
    let presets = *board.app.presets();
    let bytes = board.app.hal().flash_ref().raw_bytes()[..8192].to_vec();
    for kind in [CrashKind::Panic, CrashKind::Exception] {
        board = board.crash(CrashRecord::new(kind, 59999, [0; 32]));
        assert!(!board.app.diagnostics().recovery);
        assert_eq!(board.app.state().brightness, 175);
    }
    board = board.crash(CrashRecord::new(CrashKind::Hang, 1, [0; 32]));
    assert!(board.app.diagnostics().recovery);
    assert_eq!(board.app.state(), &bulb_core::BulbState::default());
    assert_eq!(board.app.presets(), &bulb_core::default_presets());
    assert!(board.console_cmd("hw crash clear").0);
    assert!(board.app.diagnostics().recovery);
    board
        .send_ble_command(&Command::SetBrightness { brightness: 12 })
        .unwrap();
    assert!(board.console_cmd("preset save 1").0);
    board.advance(65000, 50);
    assert!(!board.console_cmd("hw flash save").0);
    assert!(!board.console_cmd("hw flash verify").0);
    board.app.request_radio_restart();
    assert_eq!(&board.app.hal().flash_ref().raw_bytes()[..8192], bytes);
    board = board.reboot(ResetReason::Software);
    assert!(!board.app.diagnostics().recovery);
    assert_eq!(board.app.state(), &saved);
    assert_eq!(board.app.presets(), &presets);
}

#[test]
fn console_reboot_retries_saved_settings_without_flushing_recovery_edits() {
    let mut board = VirtualBoard::new();
    assert!(board.console_cmd("brightness 175").0);
    assert!(board.console_cmd("hw flash save").0);
    for _ in 0..3 {
        board = board.crash(CrashRecord::new(CrashKind::Panic, 1, [0; 32]));
    }
    assert!(board.app.diagnostics().recovery);
    let writes = board.app.hal().flash_ref().write_ops();
    assert!(board.console_cmd("brightness 12").0);
    let (ok, reply) = board.console_cmd("reboot");
    assert!(ok && reply.contains("OK rebooting"), "{reply}");
    assert!(board.app.reboot_requested());
    assert_eq!(board.app.hal().flash_ref().write_ops(), writes);
    board.app.execute_pending_reboot();
    board = board.reboot(ResetReason::Software);
    assert!(!board.app.diagnostics().recovery);
    assert_eq!(board.app.state().brightness, 175);
}

#[test]
fn identical_crashes_are_distinct_but_history_never_triggers_recovery() {
    let mut board = VirtualBoard::new();
    let record = CrashRecord::new(CrashKind::Panic, 60000, [0; 32]);
    board = board.crash(record);
    let first = board.app.diagnostics();
    board = board.crash(record);
    assert_ne!(first, board.app.diagnostics());
    assert_eq!(board.app.last_crash().unwrap().in_a_row, 1);
    for _ in 0..2 {
        board = board.crash(CrashRecord::new(CrashKind::Panic, 1, [0; 32]));
    }
    let history = board.app.diagnostics();
    assert!(history.recovery);
    for reason in [
        ResetReason::Software,
        ResetReason::PowerOn,
        ResetReason::Watchdog,
    ] {
        board = board.reboot(reason);
        assert_eq!(board.app.diagnostics().crash, history.crash);
        assert!(!board.app.diagnostics().recovery);
    }
}

#[test]
fn old_or_torn_event_ids_do_not_hide_a_valid_record() {
    use bulb_fw_core::CRASH_RECORD_BYTES;
    let mut board = VirtualBoard::new();
    for _ in 0..3 {
        board = board.crash(CrashRecord::new(CrashKind::Hang, 42, [0; 32]));
    }
    let expected = *board.app.last_crash().unwrap();
    let trailer = 8192 + CRASH_RECORD_BYTES;
    for len in [1, 12] {
        let raw = board.app.hal_mut().flash().raw_bytes_mut();
        assert_eq!(
            CrashRecord::decode(raw[8192..trailer].try_into().unwrap()),
            Some(expected)
        );
        raw[trailer..trailer + len].fill(0xff);
        board = board.reboot(ResetReason::PowerOn);
        assert_eq!(board.app.last_crash(), Some(&expected));
        assert_eq!(board.app.diagnostics().crash.unwrap().event_id, [0; 8]);
        assert!(!board.app.diagnostics().recovery);
    }
}

#[test]
fn explicit_factory_reset_leaves_recovery_and_allows_saving_again() {
    let mut board = VirtualBoard::new();
    assert!(board.console_cmd("brightness 175").0);
    assert!(board.console_cmd("hw flash save").0);
    for _ in 0..3 {
        board = board.crash(CrashRecord::new(CrashKind::Hang, 1, [0; 32]));
    }
    assert!(board.app.diagnostics().recovery);
    assert!(board.console_cmd("hw flash factory-reset").0);
    assert!(!board.app.diagnostics().recovery);
    assert!(board.app.last_crash().is_some());
    assert!(board.console_cmd("brightness 33").0);
    board.advance(10000, 50);
    board = board.reboot(ResetReason::PowerOn);
    assert_eq!(board.app.state().brightness, 33);
}

#[test]
fn deep_sleep_does_not_commit_temporary_settings_or_gauge() {
    let mut board = VirtualBoard::new();
    assert!(board.console_cmd("brightness 175").0);
    assert!(board.console_cmd("hw flash save").0);
    for _ in 0..3 {
        board = board.crash(CrashRecord::new(CrashKind::Panic, 1, [0; 32]));
    }
    let writes = board.app.hal().flash_ref().write_ops();
    for cmd in ["brightness 12", "clock 14:00", "hw sleep deep 30"] {
        assert!(board.console_cmd(cmd).0);
    }
    board.advance(200, 4);
    let retained = board.app.hal().rtc_retention.unwrap();
    assert!(!retained.clock_synced);
    assert!(retained.battery.is_none());
    assert_eq!(retained.stop_timer, 0);
    assert_eq!(writes, board.app.hal().flash_ref().write_ops());
    board = board.reboot(ResetReason::DeepSleepWakeTimer);
    assert_eq!(board.app.state().brightness, 175);
    assert!(!board.app.diagnostics().recovery);
}
