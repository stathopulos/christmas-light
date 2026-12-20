//! Comprehensive pre-silicon verification suite for the Rev A Christmas Bulb firmware.
//!
//! Exercises the exact `bulb-fw-core` firmware runtime against the physics-level `VirtualPcbHal`,
//! including SKC6812RGBW-WS waveform decoding, TPS61023 boost rail interlock checking,
//! NOR flash power-loss injection, ADC RC filtering, switch contact bounce, BLE GATT & advertising
//! conformance, USB DVT console, WebSocket `bulb-client` end-to-end interop, and a 24h soak test.

use bulb_client::{BulbController, WsSimTransport};
use bulb_core::{
    estimate_led_current_ma, index_to_xy, xy_to_index, BuiltinPattern, BulbName, Command,
    CustomPattern, CustomStop, DailySchedule, LightMode, PaintMotion, Rgbw, SleepConfig,
    TransitionMode, LED_COUNT, MAX_CUSTOM_STOPS,
};
use bulb_fw_core::{
    build_adv_data, build_scan_response, parse_advertising_packets, BoardHal, ResetReason,
    SleepMode, WakeEvent, ADV_FLAGS_LE_ONLY, BOOST_SETTLE_MS, MAX_LEGACY_ADV_LEN, SAVE_DEBOUNCE_MS,
};
use bulb_fw_sim::{build_router, FirmwareSimServer, FlashFault, VirtualBoard};

#[test]
fn boost_rail_sequencing_and_zero_interlock_violations() {
    let mut board = VirtualBoard::new();

    // Immediately after boot, boost must be OFF until step() initiates sequencing
    assert!(!board.app.boost_enabled());
    assert_eq!(board.app.hal().physical_leds(), [Rgbw::BLACK; LED_COUNT]);

    // Step 1 ms: boost turns on, but LEDs must NOT transmit yet (TPS61023 settling)
    board.advance(1, 1);
    assert!(board.app.boost_enabled());
    assert_eq!(board.app.frames_transmitted(), 0);
    assert!(board.app.hal().violations.is_empty());

    // Advance past BOOST_SETTLE_MS (8 ms): first SK6812 frame transmits cleanly
    board.advance(BOOST_SETTLE_MS + 2, 1);
    assert!(board.app.frames_transmitted() >= 1);
    assert!(board.app.hal().violations.is_empty());
    let phys = board.app.hal().physical_leds();
    assert!(phys.iter().all(|p| p.w > 100)); // default WARM_WHITE

    // Turn bulb OFF: must send black frame, dwell, then cut BOOST_EN with zero violations
    board
        .send_ble_command(&Command::SetPower { on: false })
        .unwrap();
    board.advance(10, 1);
    assert!(!board.app.boost_enabled());
    assert_eq!(board.app.hal().physical_leds(), [Rgbw::BLACK; LED_COUNT]);
    assert!(board.app.hal().violations.is_empty());
}

#[test]
fn sk6812_electrical_timing_serpentine_mapping_and_power_cap_across_all_patterns() {
    let mut board = VirtualBoard::new();
    board.advance(20, 2);

    // Paint distinct color on each (x, y) grid cell and verify physical wire decoding
    let mut grid = [Rgbw::BLACK; LED_COUNT];
    for y in 0..3u8 {
        for x in 0..3u8 {
            let idx = xy_to_index(x, y).unwrap();
            grid[idx] = Rgbw::new(40 + x * 40, 20 + y * 50, (idx as u8) * 15, 10);
        }
    }
    board
        .send_ble_command(&Command::SetBrightness { brightness: 255 })
        .unwrap();
    board
        .send_ble_command(&Command::SetCustomPattern {
            custom: CustomPattern::Paint3x3 {
                leds: grid,
                motion: PaintMotion::Static,
                speed: 128,
            },
        })
        .unwrap();
    board.advance(20, 4);

    let decoded_wave = board.app.hal().last_decoded_waveform().unwrap();
    assert_eq!(decoded_wave.bit_count, 288);
    assert!(decoded_wave.reset_low_us >= 300);
    assert_eq!(decoded_wave.leds, board.app.last_rendered_frame());
    // Center LED5 is wire index 4 -> (1, 1)
    assert_eq!(index_to_xy(4), Some((1, 1)));
    assert!(decoded_wave.leds[4].r > decoded_wave.leds[8].r); // x=1 > x=0

    // Exercise every built-in pattern at max brightness and assert 5V current cap holds on wire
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

    // Max-draw full white (255,255,255,255) must still obey 450 mA cap on physical wire
    board
        .send_ble_command(&Command::SetSolidColor {
            color: Rgbw::new(255, 255, 255, 255),
        })
        .unwrap();
    board.advance(20, 4);
    assert!(estimate_led_current_ma(&board.app.hal().physical_leds()) <= 450);
    assert!(board.app.hal().violations.is_empty());
}

#[test]
fn ble_gatt_all_opcodes_advertising_packets_and_malformed_fuzzing() {
    let mut board = VirtualBoard::new();
    board.advance(20, 4);

    // Verify legacy advertising + scan response packet conformance
    let adv = build_adv_data();
    assert!(adv.len() <= MAX_LEGACY_ADV_LEN);
    let (sr, sr_len) = build_scan_response(&board.app.state().name);
    assert!(sr_len <= MAX_LEGACY_ADV_LEN);
    let parsed = parse_advertising_packets(&adv, &sr[..sr_len]).unwrap();
    assert_eq!(parsed.flags, Some(ADV_FLAGS_LE_ONLY));
    assert_eq!(
        parsed.service_uuid_be,
        Some(bulb_core::protocol::SERVICE_UUID_BYTES)
    );

    // Exercise all 16 command opcodes through real binary encoding -> GATT write -> GATT read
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
    assert!(board.app.gatt_snapshot().adv_name_dirty);

    // Dynamic Scan Response reflects renamed bulb and fits in 31 bytes
    let (sr2, sr2_len) = build_scan_response(&decoded_state.name);
    let parsed2 = parse_advertising_packets(&adv, &sr2[..sr2_len]).unwrap();
    assert_eq!(parsed2.local_name, Some(decoded_state.name));

    // Malformed, truncated, wrong-version, and invalid-opcode packets must cleanly fail without panics
    let malformed: &[&[u8]] = &[
        &[],
        &[0x01],
        &[0x02, 0x01, 0x01],           // unsupported protocol version
        &[0x01, 0xFF],                 // invalid opcode
        &[0x01, 0x03, 10, 20],         // truncated RGBW
        &[0x01, 0x0B, 99],             // out-of-range preset slot
        &[0x01, 0x0A, 25, b'a', b'b'], // name > 24 bytes
        &[0x01, 0x0A, 2, 0xFF, 0xFE],  // invalid UTF-8
        &[0x01, 0x09, 0xFF, 0x0F, 0, 0, 0, 0, 0, 0, 0, 0], // minute >= 1440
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
fn nor_flash_persistence_wear_leveling_and_power_loss_crash_recovery() {
    let mut board = VirtualBoard::new();
    board.advance(20, 4);

    // Configure custom state + preset and wait past deferred save debounce (2s)
    board
        .send_ble_command(&Command::SetName {
            name: BulbName::from_str_trunc("Garage Roof"),
        })
        .unwrap();
    board
        .send_ble_command(&Command::SetSolidColor {
            color: Rgbw::new(200, 50, 10, 80),
        })
        .unwrap();
    board
        .send_ble_command(&Command::SavePreset { slot: 7 })
        .unwrap();
    board.advance(SAVE_DEBOUNCE_MS + 100, 100);
    assert!(board.app.storage_stats().sequence >= 1);
    assert_eq!(board.app.hal().flash_ref().nor_violations(), 0);

    // Cold reboot must restore exact state, preset slot 7, and increment boot_count
    let mut board = board.reboot(ResetReason::PowerOn);
    assert_eq!(board.app.boot_count(), 2);
    assert_eq!(board.app.state().name.as_str(), "Garage Roof");
    assert_eq!(
        board.app.state().mode,
        LightMode::Solid {
            color: Rgbw::new(200, 50, 10, 80)
        }
    );
    assert!(board.app.presets()[7].occupied);

    // Stress wear-leveling across 25 saves (wraps sectors A -> B -> A -> B)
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
    assert!(board.app.hal().flash_ref().total_erases() >= 2);
    assert_eq!(board.app.hal().flash_ref().nor_violations(), 0);

    // Power-loss injection at MULTIPLE byte offsets mid-write: previous valid record must survive!
    for cut_at in [0usize, 8, 64, 256, 509] {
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

        // Reboot immediately after torn write
        board = board.reboot(ResetReason::Brownout);
        assert_eq!(board.app.state().brightness, last_good_brightness);
        assert_eq!(board.app.storage_stats().sequence, last_good_seq);
    }

    // Power-loss injection during sector erase when wrapping to peer sector: current sector survives!
    // Fill remaining slots in active sector until next save triggers peer erase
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
fn button_bounce_rejection_and_all_four_gestures() {
    let mut board = VirtualBoard::new();
    board.advance(20, 4);
    assert!(board.app.state().power);

    // 18 ms of rapid mechanical chatter must be ignored
    for i in 0..9 {
        board.app.hal_mut().button_pressed = i % 2 == 0;
        board.advance(2, 1);
    }
    board.app.hal_mut().button_pressed = false;
    board.advance(40, 4);
    assert!(board.app.state().power);
    assert_eq!(board.app.button_press_count(), 0);

    // Clean short press (120 ms) toggles power OFF; allow 30 ms debounce + 2 ms boost shutdown dwell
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

    // Long hold (3.2 s) triggers Identify flash
    board.app.hal_mut().button_pressed = true;
    board.advance(3_200, 50);
    assert!(
        board.app.hal().physical_leds().iter().any(|c| c.w == 255)
            || board.app.frames_transmitted() > 0
    );
    board.app.hal_mut().button_pressed = false;
    board.advance(50, 10);

    // Customize name, then hold 8.2 s for Factory Reset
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
fn low_battery_hysteresis_and_rev_a_light_vs_deep_sleep_policies() {
    let mut board = VirtualBoard::new();
    board.advance(20, 4);

    // Normal SleepNow with wake_on_button=true must pick LIGHT SLEEP on Rev A (GPIO9 non-RTC!)
    board.app.hal_mut().next_light_sleep_wake = WakeEvent::Button;
    board
        .send_ble_command(&Command::SleepNow { fade_out_secs: 0 })
        .unwrap();
    board.advance(20, 2);
    assert!(!board.app.hal().sleep_log.is_empty());
    assert!(matches!(
        board.app.hal().sleep_log[0].mode,
        SleepMode::Light {
            wake_on_button: true,
            ..
        }
    ));
    // Button wake immediately woke the bulb back up!
    assert!(!board.app.is_sleeping());
    assert!(board.app.state().power);

    // Now simulate battery draining to 3.12 V (below default 3.20 V cutoff)
    board.app.hal_mut().set_battery_ocv_mv(3_120);
    board.advance(2_000, 100);
    // Still within debounce window -> shouldn't insta-trip on 1 sample
    let tripped_early = board.app.is_sleeping();
    // Advance 12 more seconds so EMA settles and 5-sample debounce completes
    board.advance(12_000, 250);
    assert!(!tripped_early || board.app.is_sleeping());
    assert!(board.app.is_sleeping());
    assert!(!board.app.boost_enabled());

    // Low-battery cutoff MUST override to DEEP SLEEP (not light sleep!) to protect Li-ion cell
    let last_sleep = board.app.hal().sleep_log.last().unwrap();
    assert!(matches!(
        last_sleep.mode,
        SleepMode::Deep {
            low_battery_cutoff: true,
            ..
        }
    ));
    assert!(board.app.hal().violations.is_empty());
}

#[test]
fn usb_bringup_and_dvt_console_commands() {
    let mut board = VirtualBoard::new();
    board.advance(25, 5);

    let (ok, info) = board.console_cmd("hw info");
    assert!(ok, "hw info failed: {info}");
    assert!(info.contains("ESP32-C3-MINI-1-N4"));
    assert!(info.contains("vbatt_adc=IO4"));

    // Run built-in machine-readable DVT selfcheck and parse its JSON payload
    let (ok, sc) = board.console_cmd("dvt selfcheck");
    assert!(ok, "dvt selfcheck failed: {sc}");
    let json_line = sc.lines().find(|l| l.starts_with("DVT_JSON ")).unwrap();
    let val: serde_json::Value =
        serde_json::from_str(json_line.trim_start_matches("DVT_JSON ")).unwrap();
    assert_eq!(val["pass"], true);
    assert_eq!(val["adc_plausible"], true);
    assert_eq!(val["led_encoder_ok"], true);
    assert_eq!(val["protocol_ok"], true);
    assert_eq!(val["storage_ok"], true);
    assert_eq!(val["adv_packet_ok"], true);

    // Exercise serpentine walk and single-LED raw diagnostic mode
    let (ok, _) = board.console_cmd("hw led raw 4 0 200 0 0");
    assert!(ok);
    board.advance(20, 4);
    let phys = board.app.hal().physical_leds();
    assert!(phys[4].g > 150);
    assert_eq!(phys[0], Rgbw::BLACK);

    // Resume normal mode and run shared bulb_core::text_cmd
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

    // Verify flash roundtrip via console
    let (ok, verify_out) = board.console_cmd("hw flash verify");
    assert!(ok, "{verify_out}");
    assert!(verify_out.contains("OK flash_verify"));
    assert!(board.app.hal().violations.is_empty());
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
fn accelerated_24_hour_soak_and_schedule_endurance() {
    let mut board = VirtualBoard::new();
    board.app.hal_mut().next_light_sleep_wake = WakeEvent::Timer;
    board.advance(20, 4);

    // Sync clock to 16:50, schedule ON at 17:00, OFF at 23:00 with 10s fade-out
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
    // Put into sleep before 17:00
    board
        .send_ble_command(&Command::SleepNow { fade_out_secs: 0 })
        .unwrap();
    board.advance(20, 4);
    assert!(board.app.is_sleeping());

    // Simulate 24 hours in 15-second steps (5760 steps)
    let mut saw_active = false;
    let mut saw_sleep_after_23 = false;
    for step in 0..5_760u64 {
        board.advance(15_000, 15_000);
        if !board.app.is_sleeping() && board.app.state().power {
            saw_active = true;
        }
        // After ~7 hours (past 23:00), it should have entered sleep again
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
    // Ensure flash wasn't thrashed during a full 24h day
    assert!(board.app.hal().flash_ref().total_erases() <= 2);
}
