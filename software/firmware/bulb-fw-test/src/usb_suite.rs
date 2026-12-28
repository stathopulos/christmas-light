//! Live USB Serial/JTAG hardware test runner (`bulb-fw-test usb --port ...`).
//!
//! Talks directly to the ESP32-C3 Rev A native USB Serial/JTAG console (`IO18`/`IO19`)
//! to execute automated hardware self-checks, rail checks, ADC validation, LED walk tests,
//! flash persistence verification, and optional interactive visual/DMM sign-offs.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::build_id;
use crate::perf_check;
use crate::report::{TestCaseResult, TestReport};

struct SerialConsole {
    port: Box<dyn serialport::SerialPort>,
}

impl SerialConsole {
    fn open(path: &str, baud: u32) -> Result<Self, String> {
        let port = serialport::new(path, baud)
            .timeout(Duration::from_millis(250))
            .open()
            .map_err(|e| format!("failed to open serial port {path}: {e}"))?;
        Ok(Self { port })
    }

    fn drain(&mut self) {
        let mut trash = [0u8; 256];
        for _ in 0..4 {
            match self.port.read(&mut trash) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    }

    fn exec(&mut self, cmd: &str, wait_ms: u64) -> Result<String, String> {
        self.drain();
        let line = format!("{cmd}\r\n");
        self.port
            .write_all(line.as_bytes())
            .map_err(|e| format!("serial write failed: {e}"))?;
        let _ = self.port.flush();

        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        let mut buf = Vec::new();
        let mut chunk = [0u8; 256];
        while Instant::now() < deadline {
            match self.port.read(&mut chunk) {
                Ok(n) if n > 0 => {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.ends_with(b"\n") {
                        // Give one short poll in case multi-line response continues
                        std::thread::sleep(Duration::from_millis(40));
                    }
                }
                Ok(_) => {
                    if !buf.is_empty() {
                        break;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    if !buf.is_empty() {
                        break;
                    }
                }
                Err(e) => return Err(format!("serial read failed: {e}")),
            }
        }
        String::from_utf8(buf).map_err(|e| format!("non-UTF8 serial response: {e}"))
    }
}

/// Send one console command to the board on `port`.
pub fn query(port: &str, cmd: &str) -> Result<String, String> {
    SerialConsole::open(port, 115_200)?.exec(cmd, 1_200)
}

fn parse_button_response(resp: &str) -> Option<(bool, u32)> {
    let line = resp.lines().find(|l| l.trim_start().starts_with("OK "))?;
    let mut raw_pressed = None;
    let mut press_count = None;
    for tok in line.split_whitespace() {
        if let Some(v) = tok.strip_prefix("raw_pressed=") {
            raw_pressed = v.parse::<bool>().ok();
        } else if let Some(v) = tok.strip_prefix("press_count=") {
            press_count = v.parse::<u32>().ok();
        }
    }
    Some((raw_pressed?, press_count?))
}

fn prompt_yes_no(question: &str) -> bool {
    print!("[INTERACTIVE] {question} [y/N]: ");
    let _ = io::stdout().flush();
    let mut line = String::new();
    let mut stdin = BufReader::new(io::stdin());
    if stdin.read_line(&mut line).is_ok() {
        matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    } else {
        false
    }
}

/// List available host serial ports for quick board test discovery.
pub fn list_serial_ports() -> Result<(), Box<dyn std::error::Error>> {
    let ports = serialport::available_ports()?;
    if ports.is_empty() {
        println!("No serial ports detected.");
        return Ok(());
    }
    println!("{:<36} TYPE", "PORT");
    for p in ports {
        println!("{:<36} {:?}", p.port_name, p.port_type);
    }
    Ok(())
}

/// Run live USB Serial/JTAG test checks against a physical Rev A board. Stop after the first if
/// the board does not run the `expected_build`.
pub fn run_usb_tests(
    port_path: &str,
    baud: u32,
    interactive: bool,
    expected_build: Option<&str>,
) -> Result<TestReport, String> {
    let mut console = SerialConsole::open(port_path, baud)?;
    Ok(run_checks(
        port_path,
        interactive,
        expected_build,
        |command, ms| console.exec(command, ms),
    ))
}

fn run_checks(
    port_path: &str,
    interactive: bool,
    expected_build: Option<&str>,
    mut execute: impl FnMut(&str, u64) -> Result<String, String>,
) -> TestReport {
    let mut cases = Vec::new();
    let suite = "USB Serial/JTAG Hardware Test";

    // 1. Hardware info and firmware build
    let t0 = Instant::now();
    let info = execute("hw info", 1_200);
    let build = info
        .as_deref()
        .ok()
        .and_then(build_id::reported)
        .map(str::to_string);
    let identity = match info {
        Ok(resp) if resp.contains("OK fw=") && resp.contains("ESP32-C3-MINI-1-N4") => {
            build_id::check(build.as_deref(), expected_build)
                .map(|()| resp.lines().next().unwrap_or("").trim().to_string())
        }
        other => Err(format!("unexpected response: {other:?}")),
    };
    let identity_ok = identity.is_ok();
    cases.push(TestCaseResult {
        id: "USB-01".into(),
        name: "USB Serial/JTAG identity & build".into(),
        passed: identity_ok,
        duration_ms: t0.elapsed().as_millis() as u64,
        detail: identity.unwrap_or_else(|err| err),
        metrics: None,
    });
    if !identity_ok {
        return TestReport::from_cases(suite, port_path, cases).with_build_id(build);
    }

    // 2. Built-in firmware selfcheck
    let t0 = Instant::now();
    let (selfcheck_case, selfcheck_identity_ok) = evaluate_selfcheck_response(
        execute("diag selfcheck", 1_500),
        build.as_deref(),
        t0.elapsed().as_millis() as u64,
    );
    cases.push(selfcheck_case);
    if !selfcheck_identity_ok {
        return TestReport::from_cases(suite, port_path, cases).with_build_id(build);
    }

    let report = |cases| {
        TestReport::from_cases(suite, port_path, cases)
            .with_build_id(build)
            .with_identity_verified(true)
    };

    // 3. TPS61023 5V boost enable toggle (+ optional DMM check at J3)
    let t0 = Instant::now();
    let boost_res = execute("hw boost on", 800).and_then(|on_resp| {
        if !on_resp.contains("OK boost=force_on io6=1") {
            return Err(format!("missing boost confirmation: {on_resp:?}"));
        }
        let dmm_on_ok = if interactive {
            prompt_yes_no("Measure J3 (+5V) vs J5 (GND): is rail within 4.85 V - 5.05 V?")
        } else {
            true
        };
        let off_resp = execute("hw boost off", 800)?;
        // Allow BOOST_SHUTDOWN_DWELL_MS + one firmware tick for IO6 to reach Off.
        std::thread::sleep(Duration::from_millis(40));
        let off_status = execute("hw boost", 800)?;
        if !off_resp.contains("OK boost=force_off")
            || !off_status.contains("io6=0")
            || !off_status.contains("rail=Off")
        {
            return Err(format!("unexpected shutdown: {off_resp:?} {off_status:?}"));
        }
        let dmm_off_ok = if interactive {
            prompt_yes_no("Measure J3 (+5V) vs J5 (GND): did rail drop below 0.2 V?")
        } else {
            true
        };
        if !dmm_on_ok || !dmm_off_ok {
            return Err("J3 voltage check failed".to_string());
        }
        Ok(())
    });
    // A missing reply can mean the command took effect. Always clear the override.
    let automatic = release(&mut execute, "hw boost auto", "boost=auto");
    let mut boost = TestCaseResult {
        id: "USB-03".into(),
        name: "TPS61023 5V boost control (IO6)".into(),
        passed: boost_res.is_ok(),
        duration_ms: t0.elapsed().as_millis() as u64,
        detail: if let Err(error) = boost_res {
            format!("boost check failed: {error}")
        } else if interactive {
            "IO6 force_on -> force_off and J3 +5V DMM checks confirmed".into()
        } else {
            "IO6 force_on -> force_off (io6=0, rail=Off) confirmed".into()
        },
        metrics: None,
    };
    let restored = record_release(&mut boost, automatic);
    cases.push(boost);
    if !restored {
        return report(cases);
    }

    // 4. LED channels & serpentine walk
    let t0 = Instant::now();
    let mut led_ok = true;
    for step in [
        "hw led red",
        "hw led green",
        "hw led blue",
        "hw led white",
        "hw led walk",
    ] {
        match execute(step, 800) {
            Ok(r) if r.contains("OK led_override=") => {
                if interactive {
                    std::thread::sleep(Duration::from_millis(600));
                }
            }
            _ => {
                led_ok = false;
                break;
            }
        }
    }
    if interactive && led_ok {
        led_ok = prompt_yes_no(
            "Did all 9 LEDs show clean R/G/B/W and walk LED9 (bottom-right) -> LED1 (top-left)?",
        );
    }
    let resumed = release(&mut execute, "hw led resume", "led_override=none");
    let mut leds = TestCaseResult {
        id: "USB-04".into(),
        name: "SKC6812RGBW channels & serpentine walk".into(),
        passed: led_ok,
        duration_ms: t0.elapsed().as_millis() as u64,
        detail: if !led_ok {
            "LED test command or visual confirmation failed".into()
        } else if interactive {
            "R/G/B/W + LED9..LED1 serpentine walk visual check passed".into()
        } else {
            "LED commands accepted; visual verification skipped (non-interactive mode)".into()
        },
        metrics: Some(json!({
            "commands_acked": led_ok,
            "visual_verified": interactive && led_ok
        })),
    };
    let restored = record_release(&mut leds, resumed);
    cases.push(leds);
    if !restored {
        return report(cases);
    }

    // 5. SW1 button test (automated idle check; interactive press count increment)
    let t0 = Instant::now();
    let btn_res = execute("hw button", 800).and_then(|before| {
        if interactive {
            println!("[INTERACTIVE] Press and release SW1 (IO9) once, then press Enter...");
            let mut dummy = String::new();
            let _ = io::stdin().read_line(&mut dummy);
            let after = execute("hw button", 800)?;
            Ok((before, Some(after)))
        } else {
            Ok((before, None))
        }
    });
    match btn_res {
        Ok((before, Some(after))) => {
            let passed = matches!(
                (parse_button_response(&before), parse_button_response(&after)),
                (Some((_, c0)), Some((false, c1))) if c1 > c0
            );
            cases.push(TestCaseResult {
                id: "USB-05".into(),
                name: "SW1 tactile switch (IO9)".into(),
                passed,
                duration_ms: t0.elapsed().as_millis() as u64,
                detail: format!("before='{}' after='{}'", before.trim(), after.trim()),
                metrics: None,
            });
        }
        Ok((before, None)) if matches!(parse_button_response(&before), Some((false, _))) => {
            cases.push(TestCaseResult {
                id: "USB-05".into(),
                name: "SW1 tactile switch (IO9)".into(),
                passed: true,
                duration_ms: t0.elapsed().as_millis() as u64,
                detail: format!(
                    "{} (idle unpressed verified; actuation skipped in non-interactive mode)",
                    before.trim()
                ),
                metrics: Some(json!({"raw_pressed": false, "actuation_verified": false})),
            });
        }
        other => cases.push(TestCaseResult {
            id: "USB-05".into(),
            name: "SW1 tactile switch (IO9)".into(),
            passed: false,
            duration_ms: t0.elapsed().as_millis() as u64,
            detail: format!("button check failed (expected raw_pressed=false): {other:?}"),
            metrics: None,
        }),
    }

    // 6. NOR flash persistence verify
    let t0 = Instant::now();
    match execute("hw flash verify", 1_500) {
        Ok(r) if r.contains("OK flash_verify") => cases.push(TestCaseResult {
            id: "USB-06".into(),
            name: "Internal NOR flash A/B CRC32 verify".into(),
            passed: true,
            duration_ms: t0.elapsed().as_millis() as u64,
            detail: r.trim().to_string(),
            metrics: None,
        }),
        other => cases.push(TestCaseResult {
            id: "USB-06".into(),
            name: "Internal NOR flash A/B CRC32 verify".into(),
            passed: false,
            duration_ms: t0.elapsed().as_millis() as u64,
            detail: format!("flash verify failed: {other:?}"),
            metrics: None,
        }),
    }

    // 7. Capture final test state JSON
    let t0 = Instant::now();
    match execute("diag state", 1_000) {
        Ok(resp) => {
            let metrics = resp
                .lines()
                .find(|l| l.starts_with("DIAG_JSON "))
                .and_then(|l| {
                    serde_json::from_str::<serde_json::Value>(l.trim_start_matches("DIAG_JSON "))
                        .ok()
                });
            cases.push(TestCaseResult {
                id: "USB-07".into(),
                name: "Live test state telemetry capture".into(),
                passed: metrics.is_some(),
                duration_ms: t0.elapsed().as_millis() as u64,
                detail: metrics
                    .as_ref()
                    .map(|m| format!("batt={}mV frames_tx={}", m["battery_mv"], m["frames_tx"]))
                    .unwrap_or_else(|| format!("unparseable response: {resp}")),
                metrics: metrics.or_else(|| Some(json!({"raw": resp}))),
            });
        }
        Err(e) => cases.push(TestCaseResult {
            id: "USB-07".into(),
            name: "Live test state telemetry capture".into(),
            passed: false,
            duration_ms: t0.elapsed().as_millis() as u64,
            detail: e,
            metrics: None,
        }),
    }

    // 8. Frame times and memory use. The walk lights a bulb that is off or asleep, as after the
    //    button check. Save first, because a flash erase holds up a frame.
    let t0 = Instant::now();
    let perf = (|| {
        for command in ["hw led walk", "hw flash save", "hw perf"] {
            let response = execute(command, 1_500)?;
            if !response.contains("OK ") {
                return Err(format!("`{command}` failed: {response:?}"));
            }
        }
        std::thread::sleep(Duration::from_secs(3));
        execute("hw perf", 800)
    })();
    let resumed = release(&mut execute, "hw led resume", "led_override=none");
    let mut case = perf_check::case(
        "USB-08",
        perf,
        &perf_check::BOARD,
        t0.elapsed().as_millis() as u64,
    );
    record_release(&mut case, resumed);
    cases.push(case);
    report(cases)
}

// Both reset commands are idempotent. Retry once if the port lost the reply.
// Do not accept an echo, the previous command's OK, or a truncated value.
fn release(
    execute: &mut impl FnMut(&str, u64) -> Result<String, String>,
    command: &str,
    expected: &str,
) -> Result<(), String> {
    let mut attempt = || {
        let response = execute(command, 800)?;
        if response
            .lines()
            .any(|line| line.split_whitespace().take(2).eq(["OK", expected]))
        {
            Ok(())
        } else {
            Err(format!("unexpected reply {response:?}"))
        }
    };
    attempt().or_else(|_| attempt()).map_err(|error| {
        format!("Could not confirm `{command}` after two attempts. Check the USB connection and run `{command}` manually. {error}")
    })
}

fn record_release(case: &mut TestCaseResult, release: Result<(), String>) -> bool {
    if let Err(error) = release {
        case.passed = false;
        case.detail += &format!(". {error}");
        return false;
    }
    true
}

fn evaluate_selfcheck_response(
    response: Result<String, String>,
    expected_build: Option<&str>,
    duration_ms: u64,
) -> (TestCaseResult, bool) {
    match response {
        Ok(resp) => {
            let parsed = resp
                .lines()
                .find(|l| l.starts_with("DIAG_JSON "))
                .and_then(|l| {
                    serde_json::from_str::<serde_json::Value>(l.trim_start_matches("DIAG_JSON "))
                        .ok()
                });
            match parsed {
                Some(val) => match validate_selfcheck(&val, expected_build) {
                    Ok(detail) => (
                        TestCaseResult {
                            id: "USB-02".into(),
                            name: "Firmware built-in selfcheck".into(),
                            passed: true,
                            duration_ms,
                            detail,
                            metrics: Some(val),
                        },
                        true,
                    ),
                    Err((detail, identity_mismatch)) => (
                        TestCaseResult {
                            id: "USB-02".into(),
                            name: "Firmware built-in selfcheck".into(),
                            passed: false,
                            duration_ms,
                            detail,
                            metrics: Some(val),
                        },
                        !identity_mismatch,
                    ),
                },
                None => (
                    TestCaseResult {
                        id: "USB-02".into(),
                        name: "Firmware built-in selfcheck".into(),
                        passed: false,
                        duration_ms,
                        detail: format!("selfcheck failed or malformed: {resp:?}"),
                        metrics: None,
                    },
                    false,
                ),
            }
        }
        Err(e) => (
            TestCaseResult {
                id: "USB-02".into(),
                name: "Firmware built-in selfcheck".into(),
                passed: false,
                duration_ms,
                detail: e,
                metrics: None,
            },
            false,
        ),
    }
}

fn validate_selfcheck(
    val: &serde_json::Value,
    expected_build: Option<&str>,
) -> Result<String, (String, bool)> {
    let reported = val["build_id"]
        .as_str()
        .filter(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()));
    if let Err(err) = build_id::check(reported, expected_build) {
        return Err((format!("selfcheck build_id mismatch: {err}"), true));
    }
    if val["pass"] == true {
        Ok(format!(
            "all checks passed (batt={}mV adc={}mV)",
            val["battery_mv"], val["adc_mv"]
        ))
    } else {
        Err((format!("selfcheck failed or malformed: {val}"), false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The virtual board has no physical ELF. Supply only its build ID here and
    // let the real console handle the test commands, including the overrides.
    fn board_reply(board: &mut bulb_fw_sim::VirtualBoard, command: &str) -> String {
        board.advance(50, 5);
        let (_, response) = board.console_cmd(command);
        match command {
            "hw info" | "diag selfcheck" => response.replacen("none", &"a".repeat(64), 1),
            _ => response,
        }
    }

    #[test]
    fn an_unconfirmed_boost_reset_stops_before_the_leds() {
        let mut board = bulb_fw_sim::VirtualBoard::new();
        let mut attempts = 0;
        let report = run_checks("sim", false, None, |cmd, _| {
            assert!(!cmd.starts_with("hw led"));
            if cmd == "hw boost auto" {
                attempts += 1;
                // Neither an unrelated acknowledgment nor a partial response should pass.
                return Ok("OK led_override=none\r\nOK boost=automatic\r\n".into());
            }
            Ok(board_reply(&mut board, cmd))
        });
        assert_eq!(attempts, 2);
        assert!(report.identity_verified);
        assert_eq!(report.total_cases, 3);
        assert!(!report.passed);
        assert!(report.cases[2].detail.contains("hw boost auto"));
    }

    #[test]
    fn lost_replies_do_not_leave_the_boost_or_leds_under_test_control() {
        for dropped in ["hw boost on", "hw boost off", "hw boost", "hw led blue"] {
            let mut board = bulb_fw_sim::VirtualBoard::new();
            let mut retried = false;
            let mut lost = false;
            let report = run_checks("sim", false, None, |cmd, _| {
                if cmd == "hw boost auto" && !retried {
                    retried = true;
                    return Err("write failed".into());
                }
                // Stop at the start of the performance test without waiting three seconds.
                if cmd == "hw perf" {
                    return Err("no hardware counters".into());
                }
                let reply = board_reply(&mut board, cmd);
                if cmd == dropped {
                    lost = true;
                    return Err("read failed".into());
                }
                Ok(reply)
            });
            assert!(lost && retried, "{report:?}");
            assert_eq!(report.total_cases, 8);
            assert_eq!(
                report.cases[2].passed,
                dropped == "hw led blue",
                "{report:?}"
            );
            assert_eq!(
                report.cases[3].passed,
                dropped != "hw led blue",
                "{report:?}"
            );
            assert_eq!(
                board.app.boost_override(),
                bulb_fw_core::BoostOverride::Auto
            );
            assert!(board.app.test_led_override().is_none());
        }
    }

    #[test]
    fn failed_led_release_stops_before_the_button_and_flash() {
        let mut board = bulb_fw_sim::VirtualBoard::new();
        let mut attempts = 0;
        let report = run_checks("sim", false, None, |cmd, _| {
            if cmd == "hw led resume" {
                attempts += 1;
                return Err("disconnected".into());
            }
            Ok(board_reply(&mut board, cmd))
        });
        assert_eq!(attempts, 2);
        assert_eq!(report.total_cases, 4);
        assert!(!report.passed);
        assert!(report.cases[3].detail.contains("hw led resume"));
        assert!(report.cases[3].detail.contains("disconnected"));
    }

    #[test]
    fn mismatched_board_receives_no_override_or_cleanup() {
        let report = run_checks("sim", false, Some(&"b".repeat(64)), |cmd, _| {
            assert_eq!(cmd, "hw info");
            Ok(board_reply(&mut bulb_fw_sim::VirtualBoard::new(), cmd))
        });
        assert_eq!(report.total_cases, 1);
        assert!(!report.passed && !report.identity_verified);
    }

    #[test]
    fn selfcheck_requires_matching_build_id() {
        let id = "a".repeat(64);
        let other = "b".repeat(64);
        let ok =
            serde_json::json!({"pass": true, "build_id": id, "battery_mv": 4000, "adc_mv": 2000});
        assert!(validate_selfcheck(&ok, Some(&id)).is_ok());

        let mismatch = serde_json::json!({"pass": true, "build_id": other, "battery_mv": 4000, "adc_mv": 2000});
        assert!(matches!(
            validate_selfcheck(&mismatch, Some(&id)),
            Err((_, true))
        ));

        let none = serde_json::json!({"pass": true, "build_id": "none", "battery_mv": 4000, "adc_mv": 2000});
        assert!(matches!(
            validate_selfcheck(&none, Some(&id)),
            Err((_, true))
        ));

        let failed =
            serde_json::json!({"pass": false, "build_id": id, "battery_mv": 4000, "adc_mv": 2000});
        assert!(matches!(
            validate_selfcheck(&failed, Some(&id)),
            Err((_, false))
        ));

        // Missing JSON, invalid JSON, and serial errors must fail closed on identity verification.
        let (case, id_ok) = evaluate_selfcheck_response(Ok("OK\n".into()), Some(&id), 1);
        assert!(!case.passed && !id_ok);
        let (case, id_ok) =
            evaluate_selfcheck_response(Ok("DIAG_JSON {not json}\n".into()), Some(&id), 1);
        assert!(!case.passed && !id_ok);
        let (case, id_ok) = evaluate_selfcheck_response(Err("timeout".into()), Some(&id), 1);
        assert!(!case.passed && !id_ok);
        let (case, id_ok) =
            evaluate_selfcheck_response(Ok(format!("DIAG_JSON {mismatch}\n")), Some(&id), 1);
        assert!(!case.passed && !id_ok);
        let (case, id_ok) =
            evaluate_selfcheck_response(Ok(format!("DIAG_JSON {failed}\n")), Some(&id), 1);
        assert!(!case.passed && id_ok);
        let (case, id_ok) =
            evaluate_selfcheck_response(Ok(format!("DIAG_JSON {ok}\n")), Some(&id), 1);
        assert!(case.passed && id_ok);
    }

    #[test]
    fn parses_hw_button_response_fields() {
        assert_eq!(
            parse_button_response("OK raw_pressed=false debounced_pressed=false press_count=3\n"),
            Some((false, 3))
        );
        assert_eq!(
            parse_button_response("OK raw_pressed=true debounced_pressed=true press_count=4\n"),
            Some((true, 4))
        );
        assert_eq!(parse_button_response("ERR bad"), None);
    }
}
