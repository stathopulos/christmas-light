//! Deep host-simulated verification tests for the Rev A Christmas Bulb firmware.
//!
//! Complements the 12-case `bulb-fw-test virtual` suite with deep sweeps and regression checks:
//! all-9-pattern wire timing/power-cap sweep, all-16-opcode GATT + malformed fuzzing + immediate
//! frame freshness, multi-offset & mid-erase NOR power-loss recovery, all-4-button gestures,
//! deep-sleep reset-and-wake clock/schedule/BLE-window recovery, USB console + deferred reboot,
//! live WebSocket `bulb-client` interop, and a 24-hour 24-hour simulated run.

use bulb_client::{BulbController, WsSimTransport};
use bulb_core::{
    estimate_led_current_ma, BuiltinPattern, BulbName, Command, CustomPattern, CustomStop,
    DailySchedule, LightMode, Rgbw, SleepConfig, TransitionMode, LED_COUNT, MAX_CUSTOM_STOPS,
};
use bulb_fw_core::{
    BoardHal, ResetReason, SleepMode, WakeEvent, BLE_SLEEP_FLUSH_GRACE_MS, BLE_WAKE_WINDOW_MS,
    SAVE_DEBOUNCE_MS,
};
use bulb_fw_sim::{build_router, FirmwareSimServer, FlashFault, VirtualBoard};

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
        Command::SetPowerLimit { limit_ma: 400 },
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
    assert_eq!(decoded_state.power_limit_ma, 400);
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
            unix_secs: 1_766_200_000,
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

#[tokio::test]
async fn bulb_client_websocket_end_to_end_against_virtual_firmware() {
    let hub = FirmwareSimServer::new();
    let app = build_router(hub);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let ws_url = format!("ws://{addr}/ws");
    let transport = WsSimTransport::connect(&ws_url, None).await.unwrap();
    let ctrl = BulbController::connect(Box::new(transport)).await.unwrap();

    ctrl.set_brightness(180).await.unwrap();
    ctrl.set_solid_color(Rgbw::new(255, 40, 10, 0))
        .await
        .unwrap();
    let state = ctrl.read_state().await.unwrap();
    assert_eq!(state.brightness, 180);
    assert_eq!(
        state.mode,
        LightMode::Solid {
            color: Rgbw::new(255, 40, 10, 0)
        }
    );

    let telem = ctrl.read_telemetry().await.unwrap();
    assert_eq!(telem.hw_rev, 1);
    assert!(telem.clock_synced);

    let frame = ctrl.read_frame().await.unwrap();
    assert!(frame.iter().all(|c| c.r > 50));

    server.abort();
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
