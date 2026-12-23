//! Crashes the emulated firmware on purpose and checks what it remembers after the reset.
//!
//! The `crash-test` command only exists in the QEMU image, which the last case confirms.

use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

use crate::{
    crash_report::{decode, is_idle, Crash, Frame},
    qemu_suite::{parse_diag_json_line, QemuSession, BOOT_BANNER},
    report::{TestCaseResult, TestReport},
};

/// Covers the 10 s until the watchdog acts and the wait after repeated crashes.
const RESTART: Duration = Duration::from_secs(30);
const REPLY: Duration = Duration::from_secs(4);
const COMMAND: &[u8] = b"crash-test";

struct Images<'a> {
    qemu: &'a Path,
    image: &'a Path,
    elf: &'a Path,
}

type Outcome = Result<String, String>;
type Case = fn(&Images) -> Outcome;

impl Images<'_> {
    fn boot(&self) -> Result<QemuSession, String> {
        let mut session = QemuSession::spawn(self.qemu, self.image, "crash", &[])?;
        session.read_until(BOOT_BANNER, Duration::from_secs(8))?;
        Ok(session)
    }

    /// Crash with `cause` and check the record that the next start has.
    fn crash(&self, session: &mut QemuSession, cause: &str, kind: &str) -> Result<Crash, String> {
        let log = session.crash(&format!("crash-test {cause}"), RESTART)?;
        let printed = Crash::parse(&log)?.ok_or("the start after the crash printed no record")?;
        let crash = last_crash(session)?.ok_or("`hw crash` has no record")?;
        if printed != crash {
            return Err(format!(
                "the start printed {printed:?}, and `hw crash` {crash:?}"
            ));
        }
        if crash.kind != kind {
            return Err(format!("expected {kind}, got {crash:?}"));
        }
        let selfcheck = session.exec_until("diag selfcheck", "DIAG_JSON ", REPLY)?;
        if parse_diag_json_line(&selfcheck)?["last_crash"] != kind {
            return Err(format!("the self-check does not report it: {selfcheck}"));
        }
        let info = session.exec_until("hw info", "PINS ", REPLY)?;
        let reset = if kind == "hang" { "watchdog" } else { "crash" };
        if !info.contains(&format!("reset={reset} ")) {
            return Err(format!("expected reset={reset}: {info}"));
        }
        Ok(crash)
    }

    /// Check that `function` is where it happened, called from the console task.
    fn check_place(&self, crash: &Crash, function: &str) -> Outcome {
        let frames = decode(crash, self.elf)?;
        let first = frames.first().ok_or("no backtrace")?.address;
        let place = frames
            .iter()
            .take_while(|frame| frame.address == first)
            .find(|frame| frame.function.ends_with(function))
            .ok_or_else(|| format!("{function} is not where it happened: {frames:#?}"))?;
        let called_by = |name: &str| frames.iter().any(|Frame { function, .. }| function == name);
        if function != "use_up_the_stack" && !called_by("main") {
            return Err(format!("the backtrace does not reach main: {frames:#?}"));
        }
        Ok(format!(
            "{} at {}: {}",
            crash.kind,
            place.place.as_deref().unwrap_or("?"),
            crash.text
        ))
    }
}

fn last_crash(session: &mut QemuSession) -> Result<Option<Crash>, String> {
    // The last line of a record, or the only one without.
    session.send("hw crash")?;
    let reply = session.read_until_any(&["CRASH pc", "crash=none"], REPLY)?;
    Crash::parse(&reply)
}

fn panic(images: &Images) -> Outcome {
    let mut session = images.boot()?;
    if let Some(crash) = last_crash(&mut session)? {
        return Err(format!("a new bulb already has a record: {crash:?}"));
    }
    session.exec_until("brightness 175", "bri=69% (175)", REPLY)?;
    session.exec_until("hw flash save", "OK flash_saved", REPLY)?;

    let started = Instant::now();
    let crash = images.crash(&mut session, "panic", "panic")?;
    let restarted = started.elapsed();
    if restarted > Duration::from_secs(5) {
        return Err(format!("the restart took {restarted:?}"));
    }
    session.exec_until("info", "bri=69% (175)", REPLY)?;
    if !crash.text.starts_with("src/crash_test.rs:") || !crash.text.contains("index out of bounds")
    {
        return Err(format!("wrong location or message: {:?}", crash.text));
    }
    if !(1..60_000).contains(&crash.uptime_ms) || crash.in_a_row != 1 {
        return Err(format!("wrong uptime or count: {crash:?}"));
    }
    images.check_place(&crash, "panic_on_purpose")
}

fn exception(images: &Images) -> Outcome {
    let crash = images.crash(&mut images.boot()?, "exception", "exception")?;
    if !crash.text.contains("Load access fault") || !crash.text.contains("mtval=0x00000010") {
        return Err(format!("wrong message: {:?}", crash.text));
    }
    images.check_place(&crash, "read_bad_address")
}

fn hang(images: &Images) -> Outcome {
    let crash = images.crash(&mut images.boot()?, "hang", "hang")?;
    if crash.uptime_ms < 10_000 {
        return Err(format!("the watchdog was early: {crash:?}"));
    }
    images.check_place(&crash, "hang_on_purpose")
}

/// The main loop waits forever, but the processor is free.
fn stall(images: &Images) -> Outcome {
    let crash = images.crash(&mut images.boot()?, "stall", "hang")?;
    let frames = decode(&crash, images.elf)?;
    if !is_idle(&frames) {
        return Err(format!("expected an idle processor: {frames:#?}"));
    }
    Ok("recorded, but not what the main loop waited for".into())
}

fn hang_without_interrupts(images: &Images) -> Outcome {
    let crash = images.crash(&mut images.boot()?, "hang-locked", "hang")?;
    if !crash.addresses.is_empty() {
        return Err(format!("the record should have no backtrace: {crash:?}"));
    }
    Ok(crash.text)
}

fn second_panic(images: &Images) -> Outcome {
    let crash = images.crash(&mut images.boot()?, "panic-twice", "panic")?;
    if !crash.text.starts_with("src/crash_test.rs:") {
        return Err(format!("the first location is lost: {:?}", crash.text));
    }
    images.check_place(&crash, "run")
}

fn full_stack(images: &Images) -> Outcome {
    let crash = images.crash(&mut images.boot()?, "overflow", "exception")?;
    images.check_place(&crash, "use_up_the_stack")
}

/// Two crashes restart at once, the third waits. A normal restart ends the series.
fn repeated_crashes(images: &Images) -> Outcome {
    let mut session = images.boot()?;
    let mut waits = Vec::new();
    for in_a_row in 1..=3 {
        let started = Instant::now();
        let crash = images.crash(&mut session, "panic", "panic")?;
        waits.push(started.elapsed().as_secs());
        if crash.in_a_row != in_a_row {
            return Err(format!("expected crash {in_a_row} in a row: {crash:?}"));
        }
    }
    if waits[0] > 5 || waits[1] > 5 || waits[2] < 10 {
        return Err(format!("the restarts took {waits:?} s"));
    }
    session.exec_until("reboot", BOOT_BANNER, REPLY)?;
    let info = session.exec_until("hw info", "PINS ", REPLY)?;
    if !info.contains("reset=software ") {
        return Err(format!("an old record changed the reset reason: {info}"));
    }
    let crash = images.crash(&mut session, "panic", "panic")?;
    if crash.in_a_row != 1 {
        return Err(format!(
            "a normal restart did not end the series: {crash:?}"
        ));
    }
    Ok(format!("restarts took {waits:?} s"))
}

/// The record stays until it is cleared, also without power.
fn power_loss(images: &Images) -> Outcome {
    let mut session = images.boot()?;
    let crash = images.crash(&mut session, "exception", "exception")?;
    session.power_cycle(images.qemu)?;
    session.read_until(BOOT_BANNER, Duration::from_secs(8))?;
    let kept = last_crash(&mut session)?;
    if kept.as_ref() != Some(&crash) {
        return Err(format!("expected {crash:?}, got {kept:?}"));
    }
    session.exec_until("hw crash clear", "OK crash_cleared", REPLY)?;
    for restart in ["none", "reboot", "power cycle"] {
        match restart {
            "reboot" => {
                session.exec_until("reboot", BOOT_BANNER, REPLY)?;
            }
            "power cycle" => {
                session.power_cycle(images.qemu)?;
                session.read_until(BOOT_BANNER, Duration::from_secs(8))?;
            }
            _ => {}
        }
        if let Some(crash) = last_crash(&mut session)? {
            return Err(format!("cleared, but back after {restart}: {crash:?}"));
        }
    }
    Ok("kept without power, and gone for good once cleared".into())
}

fn contains(path: &Path, needle: &[u8]) -> Result<bool, String> {
    let bytes = fs::read(path).map_err(|err| format!("{}: {err}", path.display()))?;
    Ok(bytes.windows(needle.len()).any(|window| window == needle))
}

fn no_command_in_production(images: &Images, production: &Path) -> Outcome {
    if !contains(images.image, COMMAND)? {
        return Err("the QEMU image has no crash-test command, so this proves nothing".into());
    }
    if contains(production, COMMAND)? {
        return Err(format!(
            "{} has the crash-test command",
            production.display()
        ));
    }
    Ok("the crash-test command is only in the QEMU image".into())
}

/// Run every case on `image`, which was built from `elf`.
pub fn run_crash_tests(
    qemu: &Path,
    image: &Path,
    elf: &Path,
    production: Option<&Path>,
) -> TestReport {
    let images = Images { qemu, image, elf };
    let cases: [(&str, Case); 9] = [
        ("Panic", panic),
        ("Processor exception", exception),
        ("Hang", hang),
        ("Hang while the processor is idle", stall),
        ("Hang with interrupts off", hang_without_interrupts),
        ("Panic while handling a panic", second_panic),
        ("Crash with a full stack", full_stack),
        ("Repeated crashes", repeated_crashes),
        ("Power loss and clearing", power_loss),
    ];
    let mut results = Vec::new();
    let mut add = |name: &str, run: &dyn Fn() -> Outcome| {
        let started = Instant::now();
        let outcome = run();
        results.push(TestCaseResult {
            id: format!("CRASH-{:02}", results.len() + 1),
            name: name.into(),
            passed: outcome.is_ok(),
            duration_ms: started.elapsed().as_millis() as u64,
            detail: outcome.unwrap_or_else(|err| err),
            metrics: None,
        });
    };
    for (name, run) in cases {
        add(name, &|| run(&images));
    }
    if let Some(production) = production {
        add("No crash command in production", &|| {
            no_command_in_production(&images, production)
        });
    }
    TestReport::from_cases("Crash Records", image.display().to_string(), results)
}
