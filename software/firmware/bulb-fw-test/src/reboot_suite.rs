//! Restarts the emulated bulb and checks its clock and daily schedule afterwards.
//!
//! QEMU can only restart the chip through the `reboot` command and the watchdog. It has no RTC
//! timer, so the QEMU image uses another timer that counts on through a reset.

use std::path::Path;
use std::time::{Duration, Instant};

use crate::qemu_suite::{parse_diag_json_line, QemuSession, BOOT_BANNER};
use crate::report::TestCaseResult;

const REPLY: Duration = Duration::from_secs(4);
/// The watchdog resets the chip 10 seconds after it hangs.
const RESTART: Duration = Duration::from_secs(30);
/// Includes the time that the emulator and the serial port take to answer.
const TOLERANCE_MS: i64 = 300;
const REBOOTS: usize = 5;

/// The clock of an emulated bulb and the clock of this computer.
struct Bulb {
    session: QemuSession,
    set: (u64, Instant),
}

impl Bulb {
    fn cold_start(qemu: &Path, image: &Path) -> Result<Self, String> {
        let mut session = QemuSession::spawn(qemu, image, "restart", &[])?;
        session.read_until(BOOT_BANNER, RESTART)?;
        let set = (0, Instant::now());
        let mut bulb = Self { session, set };
        match bulb.clock_ms()? {
            None => Ok(bulb),
            Some(ms) => Err(format!("it is {ms} ms after midnight at a cold start")),
        }
    }

    fn clock_ms(&mut self) -> Result<Option<i64>, String> {
        let reply = self.session.exec_until("diag state", "DIAG_JSON ", REPLY)?;
        Ok(parse_diag_json_line(&reply)?["clock_ms"].as_i64())
    }

    fn run(&mut self, commands: &[&str]) -> Result<(), String> {
        for command in commands {
            self.session
                .exec_until(command, "Christmas Bulb [", REPLY)?;
        }
        Ok(())
    }

    /// `clock` only takes whole minutes.
    fn set_clock(&mut self, hour: u64, minute: u64, second: u64) -> Result<(), String> {
        let secs = (hour * 60 + minute) * 60 + second;
        self.run(&[&format!("clock-secs {secs}")])?;
        self.set = (secs * 1000, Instant::now());
        Ok(())
    }

    fn restart(&mut self, command: &str, cause: &str) -> Result<(), String> {
        let log = self.session.crash(command, RESTART)?;
        if log.contains(cause) {
            Ok(())
        } else {
            Err(format!("no {cause} after {command}: {log:?}"))
        }
    }

    /// How far the clock is ahead, in milliseconds.
    fn clock_error_ms(&mut self) -> Result<i64, String> {
        let clock = self.clock_ms()?.ok_or("the time is unknown")?;
        let error = clock - self.set.0 as i64 - self.set.1.elapsed().as_millis() as i64;
        if error.abs() <= TOLERANCE_MS {
            Ok(error)
        } else {
            Err(format!("the clock is off by {error} ms"))
        }
    }

    fn expect(&mut self, state: &str) -> Result<(), String> {
        let status = self.session.exec_until("info", "Christmas Bulb [", REPLY)?;
        if status.contains(state) {
            Ok(())
        } else {
            Err(format!("no {state} in {status:?}"))
        }
    }
}

fn keeps_time(qemu: &Path, image: &Path) -> Result<String, String> {
    let mut bulb = Bulb::cold_start(qemu, image)?;
    bulb.set_clock(12, 0, 0)?;
    for _ in 0..REBOOTS {
        bulb.restart("reboot", "RTC_SW_SYS_RST")?;
    }
    let error = bulb.clock_error_ms()?;
    Ok(format!(
        "unknown after a cold start, off by {error} ms after {REBOOTS} reboots"
    ))
}

fn keeps_the_schedule(qemu: &Path, image: &Path) -> Result<String, String> {
    let mut bulb = Bulb::cold_start(qemu, image)?;
    bulb.run(&["sleep schedule 17:00 23:00", "off"])?;
    bulb.session
        .exec_until("hw flash save", "OK flash_saved", REPLY)?;
    bulb.set_clock(16, 59, 55)?;
    bulb.restart("crash-test hang-locked", "TG1WDT_SYS_RST")?;
    bulb.expect("[ON]")?;
    let error = bulb.clock_error_ms()?;

    // The bulb fades out at 23:00. Flash still has it as lit.
    bulb.set_clock(22, 59, 59)?;
    std::thread::sleep(Duration::from_secs(2));
    bulb.expect("sleep_in=")?;
    bulb.restart("crash-test panic", "RTC_SW_SYS_RST")?;
    bulb.expect("[SLEEP]")?;
    Ok(format!(
        "came on at 17:00 during a hang and stayed asleep after a crash past 23:00, off by {error} ms"
    ))
}

pub fn run_reboot_tests(qemu: &Path, image: &Path) -> Vec<TestCaseResult> {
    type Case = fn(&Path, &Path) -> Result<String, String>;
    let cases: [(&str, &str, Case); 2] = [
        ("RESTART-01", "Reboots keep the time", keeps_time),
        (
            "RESTART-02",
            "The schedule goes on after a hang and a crash",
            keeps_the_schedule,
        ),
    ];
    cases
        .into_iter()
        .map(|(id, name, case)| {
            let start = Instant::now();
            let result = case(qemu, image);
            TestCaseResult {
                id: id.into(),
                name: name.into(),
                passed: result.is_ok(),
                duration_ms: start.elapsed().as_millis() as u64,
                detail: result.unwrap_or_else(|err| err),
                metrics: None,
            }
        })
        .collect()
}
