//! Live USB Serial/JTAG hardware test runner (`bulb-fw-test usb --port ...`).
//!
//! Talks directly to the ESP32-C3 Rev A native USB Serial/JTAG console (`IO18`/`IO19`)
//! to execute automated hardware self-checks, rail checks, ADC validation, LED walk tests,
//! flash persistence verification, and optional interactive visual/DMM sign-offs.

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::build_id;
use crate::perf_check;
use crate::report::{diag_json, TestCaseResult, TestReport};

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

/// The next line that the user types.
fn read_answer() -> String {
    let _ = io::stdout().flush();
    let mut line = String::new();
    let _ = io::stdin().read_line(&mut line);
    line
}

fn prompt_yes_no(question: &str) -> bool {
    print!("[INTERACTIVE] {question} [y/N]: ");
    matches!(
        read_answer().trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    )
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
    let start = Instant::now();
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
    cases.push(TestCaseResult::new(
        "USB-01",
        "USB Serial/JTAG identity & build",
        start,
        identity,
    ));
    if !identity_ok {
        return TestReport::from_cases(suite, port_path, cases).with_build_id(build);
    }

    // 2. Built-in firmware selfcheck
    let start = Instant::now();
    let selfcheck = execute("diag selfcheck", 1_500)
        .and_then(|reply| selfcheck_of_build(&reply, build.as_deref()));
    let identity_ok = selfcheck.is_ok();
    cases.push(TestCaseResult::measured(
        "USB-02",
        "Firmware built-in selfcheck",
        start,
        selfcheck.and_then(selfcheck_result),
    ));
    if !identity_ok {
        return TestReport::from_cases(suite, port_path, cases).with_build_id(build);
    }

    let report = |cases| {
        TestReport::from_cases(suite, port_path, cases)
            .with_build_id(build)
            .with_identity_verified(true)
    };

    // 3. TPS61023 5V boost enable toggle (+ optional DMM check at J3)
    let start = Instant::now();
    let result = execute("hw boost on", 800).and_then(|on_resp| {
        if !on_resp.contains("OK boost=force_on io6=1") {
            return Err(format!("missing boost confirmation: {on_resp:?}"));
        }
        let dmm_on_ok = !interactive
            || prompt_yes_no("Measure J3 (+5V) vs J5 (GND): is rail within 4.85 V - 5.05 V?");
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
        let dmm_off_ok = !interactive
            || prompt_yes_no("Measure J3 (+5V) vs J5 (GND): did rail drop below 0.2 V?");
        if !dmm_on_ok || !dmm_off_ok {
            return Err("J3 voltage check failed".into());
        }
        Ok(if interactive {
            "IO6 force_on -> force_off and J3 +5V DMM checks confirmed".into()
        } else {
            "IO6 force_on -> force_off (io6=0, rail=Off) confirmed".into()
        })
    });
    // A missing reply can mean the command took effect. Always clear the override.
    let automatic = release(&mut execute, "hw boost auto", "boost=auto");
    let mut boost = TestCaseResult::new("USB-03", "TPS61023 5V boost control (IO6)", start, result);
    let restored = record_release(&mut boost, automatic);
    cases.push(boost);
    if !restored {
        return report(cases);
    }

    // 4. LED channels & serpentine walk
    let start = Instant::now();
    let result = (|| {
        for step in ["red", "green", "blue", "white", "walk"] {
            let reply = execute(&format!("hw led {step}"), 800)?;
            if !reply.contains("OK led_override=") {
                return Err(format!("`hw led {step}` failed: {reply:?}"));
            }
            if interactive {
                std::thread::sleep(Duration::from_millis(600));
            }
        }
        if !interactive {
            return Ok(
                "LED commands accepted; visual verification skipped (non-interactive mode)".into(),
            );
        }
        if !prompt_yes_no(
            "Did all 9 LEDs show clean R/G/B/W and walk LED9 (bottom-right) -> LED1 (top-left)?",
        ) {
            return Err("visual confirmation failed".into());
        }
        Ok("R/G/B/W + LED9..LED1 serpentine walk visual check passed".into())
    })();
    let resumed = release(&mut execute, "hw led resume", "led_override=none");
    let mut leds = TestCaseResult::new(
        "USB-04",
        "SKC6812RGBW channels & serpentine walk",
        start,
        result,
    );
    let restored = record_release(&mut leds, resumed);
    cases.push(leds);
    if !restored {
        return report(cases);
    }

    // 5. SW1 button test (automated idle check; interactive press count increment)
    let start = Instant::now();
    let result = execute("hw button", 800).and_then(|before| {
        let unexpected = |reply: &str| format!("unexpected SW1 state: {reply:?}");
        let (pressed, count) = parse_button_response(&before).ok_or_else(|| unexpected(&before))?;
        if !interactive {
            return if pressed {
                Err(unexpected(&before))
            } else {
                Ok(format!(
                    "{} (idle unpressed verified; actuation skipped in non-interactive mode)",
                    before.trim()
                ))
            };
        }
        println!("[INTERACTIVE] Press and release SW1 (IO9) once, then press Enter...");
        read_answer();
        let after = execute("hw button", 800)?;
        let detail = format!("before='{}' after='{}'", before.trim(), after.trim());
        match parse_button_response(&after) {
            Some((false, presses)) if presses > count => Ok(detail),
            _ => Err(detail),
        }
    });
    cases.push(TestCaseResult::new(
        "USB-05",
        "SW1 tactile switch (IO9)",
        start,
        result,
    ));

    // 6. NOR flash persistence verify
    let start = Instant::now();
    let result = match execute("hw flash verify", 1_500) {
        Ok(reply) if reply.contains("OK flash_verify") => Ok(reply.trim().to_string()),
        other => Err(format!("flash verify failed: {other:?}")),
    };
    cases.push(TestCaseResult::new(
        "USB-06",
        "Internal NOR flash A/B CRC32 verify",
        start,
        result,
    ));

    // 7. Capture final test state JSON
    let start = Instant::now();
    let result = execute("diag state", 1_000)
        .and_then(|reply| diag_json(&reply))
        .map(|val| {
            (
                format!(
                    "batt={}mV frames_tx={}",
                    val["battery_mv"], val["frames_tx"]
                ),
                Some(val),
            )
        });
    cases.push(TestCaseResult::measured(
        "USB-07",
        "Live test state telemetry capture",
        start,
        result,
    ));

    // 8. Frame times and memory use. The walk lights a bulb that is off or asleep, as after the
    //    button check. Save first, because a flash erase holds up a frame.
    let start = Instant::now();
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
    let mut case = perf_check::case("USB-08", perf, &perf_check::BOARD, start);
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

/// The self-check in `reply`, if it is from the expected build.
fn selfcheck_of_build(reply: &str, expected_build: Option<&str>) -> Result<Value, String> {
    let val = diag_json(reply)?;
    let reported = val["build_id"].as_str().filter(|id| build_id::is_valid(id));
    build_id::check(reported, expected_build)?;
    Ok(val)
}

fn selfcheck_result(val: Value) -> Result<(String, Option<Value>), String> {
    if val["pass"] != true {
        return Err(format!("selfcheck failed: {val}"));
    }
    Ok((
        format!(
            "all checks passed (batt={}mV adc={}mV)",
            val["battery_mv"], val["adc_mv"]
        ),
        Some(val),
    ))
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
        let reply = |build: &str| {
            format!("noise\nDIAG_JSON {{\"pass\":false,\"build_id\":\"{build}\"}}\r\n")
        };
        // Another build, a build without an ID, and replies without a readable result.
        for reply in [
            reply(&"b".repeat(64)),
            reply("none"),
            "OK\n".into(),
            "DIAG_JSON {not json}\n".into(),
        ] {
            assert!(selfcheck_of_build(&reply, Some(&id)).is_err(), "{reply}");
        }
        // A failed check of the right build still identifies the board.
        let mut val = selfcheck_of_build(&reply(&id), Some(&id)).unwrap();
        assert!(selfcheck_result(val.clone()).is_err());
        val["pass"] = true.into();
        assert!(selfcheck_result(val).is_ok());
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
