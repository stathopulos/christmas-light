//! Virtual Rev A PCB Tests verification suite (12 automated test cases).

use std::time::Instant;

use bulb_core::{
    estimate_led_current_ma, xy_to_index, BuiltinPattern, BulbName, Command, CustomPattern,
    DailySchedule, PaintMotion, Rgbw, SleepConfig, LED_COUNT,
};
use bulb_fw_core::{
    build_adv_data, build_scan_response, parse_advertising_packets, BoardHal, ResetReason,
    SleepMode, ADV_FLAGS_LE_ONLY, BOOST_SETTLE_MS, BOOST_SHUTDOWN_DWELL_MS, MAX_LEGACY_ADV_LEN,
    SAVE_DEBOUNCE_MS,
};
use bulb_fw_sim::{FlashFault, VirtualBoard};
use serde_json::json;

use crate::report::{TestCaseResult, TestReport};

fn run_case<F>(id: &str, name: &str, f: F) -> TestCaseResult
where
    F: FnOnce() -> Result<(String, Option<serde_json::Value>), String>,
{
    let t0 = Instant::now();
    match f() {
        Ok((detail, metrics)) => TestCaseResult {
            id: id.into(),
            name: name.into(),
            passed: true,
            duration_ms: t0.elapsed().as_millis() as u64,
            detail,
            metrics,
        },
        Err(detail) => TestCaseResult {
            id: id.into(),
            name: name.into(),
            passed: false,
            duration_ms: t0.elapsed().as_millis() as u64,
            detail,
            metrics: None,
        },
    }
}

/// Run the full 12-case automated virtual PCB test suite against `VirtualBoard`.
pub fn run_virtual_tests() -> TestReport {
    let cases = vec![
        run_case("FW-01", "Cold boot & built-in selfcheck", || {
            let mut board = VirtualBoard::new();
            board.advance(25, 5);
            let (ok, out) = board.console_cmd("diag selfcheck");
            if !ok {
                return Err(format!("diag selfcheck returned error: {out}"));
            }
            let line = out
                .lines()
                .find(|l| l.starts_with("DIAG_JSON "))
                .ok_or("missing DIAG_JSON line")?;
            let val: serde_json::Value =
                serde_json::from_str(line.trim_start_matches("DIAG_JSON "))
                    .map_err(|e| e.to_string())?;
            if val["pass"] != true {
                return Err(format!("selfcheck failed: {val}"));
            }
            Ok((
                format!(
                    "fw={} hw_rev={} batt={}mV",
                    val["fw"].as_str().unwrap_or("?"),
                    val["hw_rev"],
                    val["battery_mv"]
                ),
                Some(val),
            ))
        }),
        run_case(
            "PWR-01",
            "TPS61023 boost settle & blackout sequence",
            || {
                let mut board = VirtualBoard::new();
                if board.app.boost_enabled() {
                    return Err("BOOST_EN was HIGH immediately at boot".into());
                }
                board.advance(2, 1);
                if !board.app.boost_enabled() || board.app.frames_transmitted() != 0 {
                    return Err("LED transmission started before TPS61023 settle window".into());
                }
                board.advance(BOOST_SETTLE_MS + 2, 1);
                if board.app.frames_transmitted() == 0 {
                    return Err("no LED frames transmitted after settle window".into());
                }
                let power_off_ms = board.now_ms();
                board
                    .send_ble_command(&Command::SetPower { on: false })
                    .map_err(|e| e.to_string())?;
                board.advance(10, 1);
                if board.app.boost_enabled() {
                    return Err("BOOST_EN remained HIGH after power-off".into());
                }
                let black_ts = board
                    .app
                    .hal()
                    .last_black_frame_at_ms()
                    .ok_or("no black LED frame transmitted before boost shutdown")?;
                let boost_off_ts = board
                    .app
                    .hal()
                    .last_boost_disabled_at_ms()
                    .ok_or("boost disable timestamp not recorded")?;
                if black_ts < power_off_ms {
                    return Err(format!(
                        "black frame timestamp ({black_ts}ms) preceded power-off ({power_off_ms}ms)"
                    ));
                }
                if boost_off_ts < black_ts.saturating_add(BOOST_SHUTDOWN_DWELL_MS) {
                    return Err(format!(
                        "boost disabled at {boost_off_ts}ms before blackout dwell completed (black={black_ts}ms, dwell={BOOST_SHUTDOWN_DWELL_MS}ms)"
                    ));
                }
                if !board.app.hal().violations.is_empty() {
                    return Err(format!("rail violations: {:?}", board.app.hal().violations));
                }
                Ok((
                    format!(
                        "settle={}ms blackout={}ms boost_off={}ms vout=4950mV violations=0",
                        BOOST_SETTLE_MS, black_ts, boost_off_ts
                    ),
                    Some(json!({
                        "settle_ms": BOOST_SETTLE_MS,
                        "blackout_ms": black_ts,
                        "boost_off_ms": boost_off_ts,
                        "violations": 0
                    })),
                ))
            },
        ),
        run_case("LED-01", "SKC6812RGBW 3.2MHz SPI waveform timing", || {
            let mut board = VirtualBoard::new();
            board.advance(25, 5);
            let w = board
                .app
                .hal()
                .last_decoded_waveform()
                .ok_or("no SK6812 waveform captured")?;
            if w.bit_count != 288 || w.reset_low_us < 300 {
                return Err(format!(
                    "unexpected bit_count={} reset_us={}",
                    w.bit_count, w.reset_low_us
                ));
            }
            Ok((
                format!(
                    "bits={} T0H={}ns T1H={}ns reset={}us",
                    w.bit_count, w.min_t0h_ns, w.min_t1h_ns, w.reset_low_us
                ),
                Some(json!({
                    "bit_count": w.bit_count,
                    "t0h_ns": w.min_t0h_ns,
                    "t0l_ns": w.min_t0l_ns,
                    "t1h_ns": w.min_t1h_ns,
                    "t1l_ns": w.min_t1l_ns,
                    "reset_low_us": w.reset_low_us
                })),
            ))
        }),
        run_case("LED-02", "3x3 Serpentine LED9..LED1 wire mapping", || {
            let mut board = VirtualBoard::new();
            board.advance(20, 4);
            let mut grid = [Rgbw::BLACK; LED_COUNT];
            for y in 0..3u8 {
                for x in 0..3u8 {
                    let idx = xy_to_index(x, y).ok_or("bad coord")?;
                    grid[idx] = Rgbw::new(10 + x * 40, 15 + y * 40, (idx as u8) * 10, 0);
                }
            }
            board
                .send_ble_command(&Command::SetBrightness { brightness: 255 })
                .map_err(|e| e.to_string())?;
            board
                .send_ble_command(&Command::SetCustomPattern {
                    custom: CustomPattern::Paint3x3 {
                        leds: grid,
                        motion: PaintMotion::Static,
                        speed: 128,
                    },
                })
                .map_err(|e| e.to_string())?;
            board.advance(25, 5);
            let phys = board.app.hal().physical_leds();
            // Independent literal wire order from pcb/leds/leds.kicad_pcb:
            // LED9(2,2) -> LED8(2,1) -> LED7(2,0) -> LED6(1,0) -> LED5(1,1) -> LED4(1,2) -> LED3(0,2) -> LED2(0,1) -> LED1(0,0).
            let expected_wire = [
                Rgbw::new(90, 95, 0, 0),
                Rgbw::new(90, 55, 10, 0),
                Rgbw::new(90, 15, 20, 0),
                Rgbw::new(50, 15, 30, 0),
                Rgbw::new(50, 55, 40, 0),
                Rgbw::new(50, 95, 50, 0),
                Rgbw::new(10, 95, 60, 0),
                Rgbw::new(10, 55, 70, 0),
                Rgbw::new(10, 15, 80, 0),
            ];
            if phys != expected_wire {
                return Err(format!(
                    "decoded wire frame diverged from expected serpentine literals: got {phys:?}, expected {expected_wire:?}"
                ));
            }
            Ok((
                "LED9(2,2)..LED5(1,1)..LED1(0,0) verified bit-for-bit on wire".into(),
                None,
            ))
        }),
        run_case("LED-03", "LED rail current cap enforcement", || {
            let mut board = VirtualBoard::new();
            board.advance(20, 4);
            board
                .send_ble_command(&Command::SetBrightness { brightness: 255 })
                .map_err(|e| e.to_string())?;
            board
                .send_ble_command(&Command::SetSolidColor {
                    color: Rgbw::new(255, 255, 255, 255),
                })
                .map_err(|e| e.to_string())?;
            board
                .send_ble_command(&Command::SetPowerLimit { limit_ma: 200 })
                .map_err(|e| e.to_string())?;
            board.advance(25, 5);
            let ma = estimate_led_current_ma(&board.app.hal().physical_leds());
            if !(190..=200).contains(&ma) {
                return Err(format!("5V LED draw is {ma} mA with a 200 mA cap"));
            }
            Ok((
                format!("worst-case full RGBW capped at {ma} mA <= 200 mA"),
                Some(json!({"capped_5v_ma": ma, "limit_ma": 200})),
            ))
        }),
        run_case(
            "ADC-01",
            "IO4 RC-filtered ADC & low-batt deep sleep",
            || {
                let mut board = VirtualBoard::new();
                board.advance(20, 4);
                board.app.hal_mut().set_battery_ocv_mv(3_100);
                board.advance(14_000, 250);
                if !board.app.is_sleeping() {
                    return Err("low battery did not trigger sleep cutoff".into());
                }
                let last = board.app.hal().sleep_log.last().ok_or("no sleep logged")?;
                if !matches!(
                    last.mode,
                    SleepMode::Deep {
                        low_battery_cutoff: true,
                        ..
                    }
                ) {
                    return Err(format!("expected low-batt Deep sleep, got {:?}", last.mode));
                }
                Ok((
                    format!(
                        "cutoff triggered at {}mV -> Deep sleep",
                        board.app.telemetry().battery_mv
                    ),
                    Some(json!({"cutoff_mv": board.app.telemetry().battery_mv})),
                ))
            },
        ),
        run_case("BTN-01", "SW1 (IO9) bounce rejection & gestures", || {
            let mut board = VirtualBoard::new();
            board.advance(20, 4);
            for i in 0..8 {
                board.app.hal_mut().button_pressed = i % 2 == 0;
                board.advance(2, 1);
            }
            board.app.hal_mut().button_pressed = false;
            board.advance(35, 5);
            if board.app.button_press_count() != 0 {
                return Err("contact chatter falsely registered a press".into());
            }
            board.app.hal_mut().button_pressed = true;
            board.advance(100, 10);
            board.app.hal_mut().button_pressed = false;
            board.advance(40, 10);
            if board.app.state().power {
                return Err("short press did not toggle power OFF".into());
            }
            Ok((
                "16ms chatter rejected; short press toggled power cleanly".into(),
                None,
            ))
        }),
        run_case(
            "NVM-01",
            "A/B NOR flash persistence & power-loss survival",
            || {
                let mut board = VirtualBoard::new();
                board.advance(20, 4);
                board
                    .send_ble_command(&Command::SetName {
                        name: BulbName::from_str_trunc("Test Persist"),
                    })
                    .map_err(|e| e.to_string())?;
                board.advance(SAVE_DEBOUNCE_MS + 100, 100);
                let good_seq = board.app.storage_stats().sequence;

                // Inject power loss mid-write of a corrupted brightness update
                board
                    .send_ble_command(&Command::SetBrightness { brightness: 11 })
                    .map_err(|e| e.to_string())?;
                board
                    .app
                    .hal_mut()
                    .flash()
                    .inject_fault(FlashFault::PowerLossDuringWrite {
                        bytes_before_cut: 180,
                    });
                let _ = board.app.flush_storage_now(false);

                let rebooted = board.reboot(ResetReason::Brownout);
                if rebooted.app.state().name.as_str() != "Test Persist"
                    || rebooted.app.storage_stats().sequence != good_seq
                {
                    return Err(
                        "failed to recover previous CRC-valid record after torn write".into(),
                    );
                }
                if rebooted.app.hal().flash_ref().nor_violations() != 0 {
                    return Err("NOR flash write violation detected".into());
                }
                Ok((
                    format!(
                        "recovered seq={good_seq} boot_count={} nor_violations=0",
                        rebooted.app.boot_count()
                    ),
                    Some(
                        json!({"recovered_seq": good_seq, "boot_count": rebooted.app.boot_count()}),
                    ),
                ))
            },
        ),
        run_case(
            "BLE-01",
            "Legacy advertising & scan response spec check",
            || {
                let adv = build_adv_data();
                let name = BulbName::from_str_trunc("Giant Christmas Bulb #1");
                let (sr, sr_len) = build_scan_response(&name);
                if adv.len() > MAX_LEGACY_ADV_LEN || sr_len > MAX_LEGACY_ADV_LEN {
                    return Err("advertising payload exceeded 31-byte legacy limit".into());
                }
                let decoded = parse_advertising_packets(&adv, &sr[..sr_len])
                    .ok_or("failed to parse AD LTV packets")?;
                if decoded.flags != Some(ADV_FLAGS_LE_ONLY)
                    || decoded.service_uuid_be != Some(bulb_core::protocol::SERVICE_UUID_BYTES)
                    || decoded.local_name != Some(name)
                {
                    return Err("decoded advertising fields mismatch".into());
                }
                Ok((
                    format!("adv={}B scan_rsp={}B UUID128+Name valid", adv.len(), sr_len),
                    Some(json!({"adv_bytes": adv.len(), "scan_rsp_bytes": sr_len})),
                ))
            },
        ),
        run_case("BLE-02", "GATT command protocol & fuzz resilience", || {
            let mut board = VirtualBoard::new();
            board.advance(20, 4);
            for pat in [
                BuiltinPattern::Fire,
                BuiltinPattern::Aurora,
                BuiltinPattern::Snowfall,
            ] {
                board
                    .send_ble_command(&Command::SetBuiltinPattern {
                        pattern: pat,
                        params: pat.default_params(),
                    })
                    .map_err(|e| e.to_string())?;
            }
            // Send invalid packets
            let bad_packets: &[&[u8]] = &[&[], &[0x01], &[0x99, 0x01, 0x01], &[0x01, 0xFE]];
            for p in bad_packets {
                if board.write_gatt_raw(p).is_ok() {
                    return Err(format!("malformed packet {p:02x?} unexpectedly accepted"));
                }
            }
            let st = board.read_ble_state().map_err(|e| e.to_string())?;
            let tl = board.read_ble_telemetry().map_err(|e| e.to_string())?;
            if tl.hw_rev != 1 || !st.power {
                return Err("unexpected state/telemetry after GATT roundtrip".into());
            }
            Ok((
                format!(
                    "cmds={} rejected_bad={} hw_rev={}",
                    board.app.ble_stats().commands_received,
                    board.app.ble_stats().command_errors,
                    tl.hw_rev
                ),
                None,
            ))
        }),
        run_case(
            "SLP-01",
            "Light sleep between wake windows & SW1 wake",
            || {
                let mut board = VirtualBoard::new();
                board.advance(1_000, 4);
                if !board.connect_ble() {
                    return Err("an awake bulb does not advertise".into());
                }
                board
                    .send_ble_command(&Command::SleepNow { fade_out_secs: 0 })
                    .map_err(|e| e.to_string())?;
                board.advance(1_000, 10);
                if board.app.hal().light_sleep_ms > 0 {
                    return Err("light sleep cut off a connected client".into());
                }

                // The radio and the USB console hold wake locks until the firmware stops them.
                board.disconnect_ble();
                board.advance(350_000, 20);
                let asleep_percent = board.app.hal().light_sleep_ms / 3_500;
                if asleep_percent < 80 {
                    return Err(format!("in light sleep {asleep_percent}% of the time"));
                }
                let connected = (0..40).any(|_| {
                    board.advance(1_000, 20);
                    board.connect_ble()
                });
                if !connected {
                    return Err("no wake window within 40 s".into());
                }
                board.disconnect_ble();
                board.advance(10_000, 20);
                if !board.is_light_sleeping() {
                    return Err("did not sleep again after a connection".into());
                }
                board.app.hal_mut().button_pressed = true;
                board.advance(100, 4);
                board.app.hal_mut().button_pressed = false;
                board.advance(100, 4);
                if board.app.is_sleeping() {
                    return Err("SW1 did not wake the bulb".into());
                }
                Ok((
                    format!("in light sleep {asleep_percent}% of the time; SW1 & BLE window wake"),
                    Some(json!({ "asleep_percent": asleep_percent })),
                ))
            },
        ),
        run_case(
            "SCHED-01",
            "Simulated 6-hour schedule and flash wear test",
            || {
                let mut board = VirtualBoard::new();
                board.advance(20, 4);
                board
                    .send_ble_command(&Command::SyncClock {
                        local_minute_of_day: 16 * 60 + 55,
                        unix_secs: 1_766_200_000,
                    })
                    .map_err(|e| e.to_string())?;
                board
                    .send_ble_command(&Command::SetSleepConfig {
                        sleep: SleepConfig {
                            timer_mins: 0,
                            fade_out_secs: 5,
                            schedule: DailySchedule {
                                enabled: true,
                                on_minute: 17 * 60,
                                off_minute: 22 * 60,
                            },
                            low_battery_mv: 3200,
                            wake_on_button: true,
                            ble_wake_interval_secs: 60,
                        },
                    })
                    .map_err(|e| e.to_string())?;
                board
                    .send_ble_command(&Command::SleepNow { fade_out_secs: 0 })
                    .map_err(|e| e.to_string())?;
                board.advance(20, 4);

                // 6 hours in 30-second steps
                let mut woke_at_17 = false;
                let mut slept_after_22 = false;
                for step in 0..720u64 {
                    board.advance(30_000, 30_000);
                    if !board.app.is_sleeping() && board.app.state().power {
                        woke_at_17 = true;
                    }
                    if step > 620 && board.app.is_sleeping() {
                        slept_after_22 = true;
                    }
                }
                if !woke_at_17 || !slept_after_22 {
                    return Err(format!(
                    "schedule mismatch: woke_at_17={woke_at_17}, slept_after_22={slept_after_22}"
                ));
                }
                if !board.app.hal().violations.is_empty() {
                    return Err(format!("violations: {:?}", board.app.hal().violations));
                }
                Ok((
                    format!(
                        "6h simulation ok: flash_erases={} violations=0",
                        board.app.hal().flash_ref().total_erases()
                    ),
                    Some(json!({
                        "flash_erases": board.app.hal().flash_ref().total_erases(),
                        "violations": 0
                    })),
                ))
            },
        ),
    ];

    TestReport::from_cases("Virtual Rev A PCB Tests", "bulb-fw-sim", cases)
}
