//! Compare the running clock (including awake windows) with a monotonic host clock.
use std::io::{BufRead, BufReader, Read};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serialport::SerialPort;

const DAY: u32 = 86_400_000;

#[derive(Debug, Deserialize)]
struct State {
    kind: String,
    clock_ms: u32,
    uptime_s: u32,
    boot_count: u32,
    ble_connected: bool,
    ble_cmds: u32,
    sleeping: bool,
}

impl State {
    fn parse(line: &str) -> Result<Self, String> {
        let json = line
            .strip_prefix("DIAG_JSON ")
            .ok_or_else(|| format!("unexpected reply: {line}"))?;
        let state: Self = serde_json::from_str(json)
            .map_err(|e| format!("invalid diag state (is the clock set?): {e}"))?;
        if state.kind != "state" || state.clock_ms >= DAY || !state.sleeping || state.ble_connected
        {
            return Err(format!(
                "need a sleeping bulb with a valid clock and BLE disconnected: {state:?}"
            ));
        }
        Ok(state)
    }

    fn elapsed(&self, before: &Self) -> Result<u32, String> {
        let ms = (self.clock_ms + DAY - before.clock_ms) % DAY;
        // Both advance on the same tick. Uptime is rounded down at each end.
        let uptime = i64::from(self.uptime_s) - i64::from(before.uptime_s);
        if self.boot_count != before.boot_count
            || self.ble_cmds != before.ble_cmds
            || (uptime * 1000 - i64::from(ms)).abs() >= 1000
        {
            return Err("possible restart, BLE command or clock resync".into());
        }
        Ok(ms)
    }
}

#[derive(Debug)]
struct Sample {
    start: Instant,
    end: Instant,
    state: State,
    sleeps: u32,
    asleep_s: u64,
}

fn estimate(a: &Sample, b: &Sample) -> Result<(f64, f64, f64), String> {
    let ms = f64::from(b.state.elapsed(&a.state)?);
    let asleep = b
        .asleep_s
        .checked_sub(a.asleep_s)
        .ok_or("sleep counter decreased")?;
    if b.sleeps <= a.sleeps || asleep == 0 || asleep as f64 > (ms / 1000.).ceil() {
        return Err("missing or inconsistent light sleep".into());
    }
    // Include a millisecond for clock quantization.
    let min = b.start.duration_since(a.end).as_secs_f64() * 1000. - 1.;
    let max = b.end.duration_since(a.start).as_secs_f64() * 1000. + 1.;
    if min <= 0. || max >= f64::from(DAY) || ms < min * 0.9 || ms > max * 1.1 {
        return Err("implausible host or clock interval".into());
    }
    Ok((ms, min, max))
}

fn reply(port: &mut dyn SerialPort, command: &str) -> Result<String, String> {
    port.write_all(format!("{command}\n").as_bytes())
        .map_err(|e| e.to_string())?;
    let mut input = BufReader::new(port.take(bulb_fw_core::CONSOLE_RESPONSE_BYTES as u64 + 2));
    // USB may prepend CRLF on its first response.
    for _ in 0..2 {
        let mut line = String::new();
        input
            .read_line(&mut line)
            .map_err(|e| format!("{command}: {e}"))?;
        if !line.ends_with('\n') || line.starts_with("ERR") {
            return Err(format!("{command}: incomplete or failed response {line:?}"));
        }
        if !line.trim().is_empty() {
            return Ok(line.trim().to_owned());
        }
    }
    Err(format!("{command}: empty response"))
}

fn stats(line: &str) -> Result<(u32, u64), String> {
    let field = |key: &str| line.split_whitespace().find_map(|s| s.strip_prefix(key));
    match (
        field("light_sleeps=").and_then(|v| v.parse().ok()),
        field("asleep_s=").and_then(|v| v.parse().ok()),
    ) {
        (Some(n), Some(s))
            if line.starts_with("OK is_sleeping=true ") && field("planned=") == Some("Light") =>
        {
            Ok((n, s))
        }
        _ => Err(format!("invalid sleep status: {line}")),
    }
}

fn sample(port: &mut dyn SerialPort) -> Result<Sample, String> {
    let (sleeps, asleep_s) = stats(&reply(port, "hw sleep")?)?;
    bracket_tick(|| {
        let start = Instant::now();
        let line = reply(port, "diag state")?;
        let end = Instant::now();
        Ok(Sample {
            start,
            end,
            state: State::parse(&line)?,
            sleeps,
            asleep_s,
        })
    })
}

fn bracket_tick(mut read: impl FnMut() -> Result<Sample, String>) -> Result<Sample, String> {
    let mut previous = read()?;
    let deadline = previous.start + Duration::from_secs(1);
    while previous.end < deadline {
        // Leave the console idle between requests. The pause only controls load.
        sleep(Duration::from_millis(1));
        let mut next = read()?;
        if next.end > deadline {
            break;
        }
        // diag state reads the cached clock without stepping it. A change places
        // the latest step between the previous request and this reply. Neither
        // reply time nor the nominal standby interval predicts the tick time.
        let advance = u64::from(next.state.elapsed(&previous.state)?);
        if advance != 0 {
            let window = next.end.duration_since(previous.start);
            // The old value may already have been cached for a standby tick.
            if advance > window.as_millis() as u64 + 2 * bulb_fw_core::STANDBY_POLL_INTERVAL_MS {
                return Err("clock jumped".into());
            }
            next.start = previous.start;
            return Ok(next);
        }
        previous = next;
    }
    Err("clock stalled or slow USB response".into())
}

fn open(path: &str, baud: u32) -> Result<Box<dyn SerialPort>, String> {
    serialport::new(path, baud)
        .preserve_dtr_on_open()
        .timeout(Duration::from_secs(2))
        .open()
        .map_err(|e| format!("{path}: {e}"))
}

fn advertising(line: &str) -> Result<bool, String> {
    // The quoted bulb name can itself contain spaces, quotes and field names.
    let fields = line
        .strip_prefix("OK name=\"")
        .and_then(|s| s.rsplit_once("\" "))
        .map(|(_, fields)| fields);
    let invalid = || format!("invalid hw ble response: {line}");
    let mut fields = fields.ok_or_else(invalid)?.split_whitespace();
    let connected = fields.next();
    let adv = fields.next();
    if fields.any(|s| s.starts_with("connected=") || s.starts_with("adv=")) {
        return Err(invalid());
    }
    match (connected, adv) {
        (Some("connected=false"), Some("adv=true")) => Ok(true),
        (Some("connected=false"), Some("adv=false")) => Ok(false),
        (Some("connected=true"), _) => Err("BLE connected during heap check".into()),
        _ => Err(invalid()),
    }
}

fn heap_used(line: &str) -> Result<u32, String> {
    let invalid = || format!("invalid hw perf response: {line}");
    let fields = line.strip_prefix("OK ").ok_or_else(invalid)?;
    let number = |key: &str| {
        let mut values = fields
            .split_whitespace()
            .filter_map(|s| s.strip_prefix(key));
        let value = values.next().ok_or_else(|| {
            format!("--check-heap requires firmware reporting {key} in hw perf: {line}")
        })?;
        if values.next().is_some() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        value.parse::<u32>().map_err(|_| invalid())
    };
    number("frames=").map_err(|_| invalid())?;
    let used = number("heap_used=")?;
    let peak = number("heap_peak=")?;
    let size = number("heap_size=")?;
    if used > peak || peak > size || size == 0 {
        return Err(invalid());
    }
    Ok(used)
}

// Wait for the radio allocations after USB reconnect. Require the same current
// usage on consecutive polls with advertising active across both reads.
fn stable_heap(
    mut command: impl FnMut(&str) -> Result<String, String>,
    timeout: Duration,
) -> Result<u32, String> {
    let deadline = Instant::now() + timeout;
    let mut poll = |cmd: &str| {
        const TIMEOUT: &str =
            "no stable heap_used with BLE advertising; check ble_wake_s and radio availability";
        if Instant::now() >= deadline {
            return Err(TIMEOUT.to_owned());
        }
        let line = command(cmd)?;
        if Instant::now() >= deadline {
            return Err(TIMEOUT.to_owned());
        }
        Ok(line)
    };
    let mut previous = None;
    loop {
        if !advertising(&poll("hw ble")?)? {
            previous = None;
        } else {
            let used = heap_used(&poll("hw perf")?)?;
            if previous != Some(used) {
                previous = Some(used);
            } else if advertising(&poll("hw ble")?)? {
                return Ok(used);
            } else {
                previous = None;
            }
        }
        sleep(Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())));
    }
}

fn check_growth(before: u32, after: u32) -> Result<(), String> {
    let delta = i64::from(after) - i64::from(before);
    println!("heap_used={before} -> {after} bytes ({delta:+})");
    if delta > 0 {
        return Err(format!("heap_used grew by {delta} B"));
    }
    Ok(())
}

fn reconnect<T>(
    path: &str,
    timeout: Duration,
    mut reopen: impl FnMut() -> Result<T, String>,
    read: impl FnOnce(&mut T) -> Result<Sample, String>,
) -> Result<(T, Sample), String> {
    let deadline = Instant::now() + timeout;
    let mut port = loop {
        match reopen() {
            Ok(port) => break port,
            Err(_) if Instant::now() < deadline => sleep(Duration::from_secs(1)),
            Err(e) => {
                return Err(format!(
                    "could not reopen USB after sleep within {} s (last error: {e}). \
                    Keep the bulb powered and check the port path and USB hub",
                    timeout.as_secs()
                ));
            }
        }
    };
    // Once open, never retry a failed sample or discard evidence of a disturbance.
    let sample = read(&mut port).map_err(|e| {
        format!("reopened {path} after sleep but readback failed: {e}. Keep the bulb powered for inspection")
    })?;
    Ok((port, sample))
}

pub fn run(path: &str, seconds: u64, check_heap: bool) -> Result<(), String> {
    run_with_baud(path, seconds, 115_200, check_heap)
}

fn run_with_baud(path: &str, seconds: u64, baud: u32, check_heap: bool) -> Result<(), String> {
    let mut port = open(path, baud)?;
    let heap =
        |port: &mut dyn SerialPort| stable_heap(|cmd| reply(port, cmd), Duration::from_secs(4));
    let before = check_heap.then(|| heap(&mut *port)).transpose()?;
    let a = sample(&mut *port)?;
    println!(
        "Before sleep: boot_count={} light_sleeps={} asleep_s={}",
        a.state.boot_count, a.sleeps, a.asleep_s
    );
    if let Some(used) = before {
        println!("Before sleep: heap_used={used} bytes");
    }
    let ack = reply(&mut *port, &format!("hw sleep light {seconds}"))?;
    if ack != format!("OK sleep_scheduled=light ignore_usb_s={seconds}") {
        return Err(format!("unexpected sleep acknowledgement: {ack}"));
    }
    drop(port);
    println!("Waiting {seconds} s for light sleep, then reopening {path}...");
    sleep(Duration::from_secs(seconds + 2));
    println!("Reopening {path} after sleep (up to 60 s)...");
    let (mut port, b) = reconnect(
        path,
        Duration::from_secs(60),
        || open(path, baud),
        |port| sample(&mut **port),
    )?;
    println!(
        "After sleep: boot_count={} light_sleeps={} asleep_s={}",
        b.state.boot_count, b.sleeps, b.asleep_s
    );
    let (ms, min, max) = estimate(&a, &b)?;
    let host = (min + max) / 2.;
    let ppm = |elapsed| (ms / elapsed - 1.) * 1e6;
    println!(
        "During run: light_sleeps={}, ~{} s asleep, bulb {ms} ms, host {min:.2}..{max:.2} ms",
        b.sleeps - a.sleeps,
        b.asleep_s - a.asleep_s
    );
    println!(
        "Estimated drift {:+.1} ms, {:+.2} ppm ({:+.2}..{:+.2}), {:+.3} s/day",
        ms - host,
        ppm(host),
        ppm(max),
        ppm(min),
        ppm(host) * 0.0864
    );
    if let Some(before) = before {
        check_growth(before, heap(&mut *port)?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_usb_never_attempts_readback() {
        let err = reconnect(
            "tty",
            Duration::ZERO,
            || Err::<(), _>("tty: no such device".into()),
            |_| panic!("no open port"),
        )
        .unwrap_err();
        assert!(err.contains("could not reopen USB after sleep"), "{err}");
        assert!(err.contains("tty: no such device"), "{err}");
        assert!(err.contains("Keep the bulb powered"), "{err}");
    }

    #[test]
    fn damaged_readback_is_fatal_after_first_open() {
        let mut opens = 0;
        let err = reconnect(
            "tty",
            Duration::from_secs(60),
            || {
                opens += 1;
                assert_eq!(opens, 1);
                Ok(())
            },
            |_| Err(State::parse("DIAG_JSON {").unwrap_err()),
        )
        .unwrap_err();
        assert!(
            err.contains("reopened tty after sleep but readback failed"),
            "{err}"
        );
        assert!(err.contains("invalid diag state"), "{err}");
    }

    #[test]
    fn console_format_and_preconditions() {
        let mut board = bulb_fw_sim::VirtualBoard::new();
        let state =
            |b: &mut bulb_fw_sim::VirtualBoard| State::parse(&b.console_cmd("diag state").1);
        assert!(state(&mut board).is_err());
        assert!(board.console_cmd("clock 23:59").0);
        assert!(state(&mut board).is_err());
        assert!(board.console_cmd("sleep now fade=0").0);
        assert_eq!(state(&mut board).unwrap().clock_ms, DAY - 60_000);
        assert_eq!(stats(&board.console_cmd("hw sleep").1), Ok((0, 0)));
        assert!(stats("OK is_sleeping=true planned=Light light_sleeps=2 asleep_s=?").is_err());
    }

    #[test]
    fn current_heap_requires_unambiguous_board_stats() {
        let mut board = bulb_fw_sim::VirtualBoard::new();
        let unsupported = board.console_cmd("hw perf").1;
        assert!(heap_used(&unsupported).unwrap_err().contains("heap_used"));
        let perf = "OK frames=0 frame_avg_us=0 frame_max_us=0 heap_peak=90 heap_size=100";
        assert_eq!(heap_used(&format!("{perf} heap_used=43")), Ok(43));
        for bad in [
            "heap_used=",
            "heap_used=+1",
            "heap_used=-1",
            "heap_used=4294967296",
            "heap_used=91",
            "heap_used=7 heap_used=?",
            "other_heap_used=7",
            "heap_used=3 heap_size=100",
        ] {
            assert!(heap_used(&format!("{perf} {bad}")).is_err(), "{bad}");
        }
        assert!(heap_used("ERR frames=0 heap_used=1 heap_peak=2 heap_size=3").is_err());
        assert!(heap_used("OK heap_used=1 heap_peak=2 heap_size=3")
            .unwrap_err()
            .starts_with("invalid hw perf response"));
    }

    #[test]
    fn heap_waits_for_advertising_and_settled_usage() {
        let mut board = bulb_fw_sim::VirtualBoard::new();
        board.app.set_ble_connection_state(false, true);
        let ready = board.console_cmd("hw ble").1;
        let offline = r#"OK name="lamp adv=true" connected=false adv=false"#;
        let mut radio = [
            offline, &ready, &ready, &ready, offline, &ready, &ready, &ready,
        ]
        .into_iter();
        let mut readings = [10, 30, 30, 40, 40].into_iter();
        let result = stable_heap(
            |cmd| match cmd {
                "hw ble" => Ok(radio.next().unwrap().to_owned()),
                "hw perf" => Ok(format!(
                    "OK frames=0 heap_used={} heap_peak=80 heap_size=100",
                    readings.next().unwrap()
                )),
                _ => panic!("unexpected command {cmd}"),
            },
            Duration::from_secs(4),
        );
        assert_eq!(result, Ok(40));
        assert!(stable_heap(
            |cmd| {
                assert_eq!(cmd, "hw ble");
                Ok(offline.to_owned())
            },
            Duration::from_millis(10)
        )
        .is_err());
        for bad in [
            r#"OK name="lamp" connected=true adv=false"#,
            r#"OK name="lamp" connected=false adv=true adv=false"#,
            r#"OK name="lamp" connected=false adv=?"#,
        ] {
            assert!(advertising(bad).is_err());
        }
    }

    #[test]
    fn only_positive_growth_fails() {
        assert!(check_growth(50, 50).is_ok());
        assert!(check_growth(50, 49).is_ok());
        assert_eq!(check_growth(50, 51).unwrap_err(), "heap_used grew by 1 B");
    }

    fn sample_at(start: Instant, clock_ms: u32, uptime_s: u32) -> Sample {
        Sample {
            start,
            end: start + Duration::from_millis(40),
            state: State {
                kind: "state".into(),
                clock_ms,
                uptime_s,
                boot_count: 3,
                ble_connected: false,
                ble_cmds: 1,
                sleeping: true,
            },
            sleeps: uptime_s / 35,
            asleep_s: u64::from(uptime_s / 35) * 30,
        }
    }

    #[test]
    fn brackets_last_unchanged_request_through_changed_reply() {
        let t = Instant::now();
        let read = |start, end, clock| {
            let mut s = sample_at(t + Duration::from_millis(start), clock, 100);
            s.end = t + Duration::from_millis(end);
            s
        };
        let mut reads = [
            read(0, 1, DAY - 5),
            read(4, 5, DAY - 5),
            read(7, 10, DAY - 5),
            // A delayed caller and a slow reply must both widen the bounds.
            read(32, 44, 35),
        ]
        .into_iter();
        let tick = bracket_tick(|| Ok(reads.next().unwrap())).unwrap();
        assert_eq!(tick.start, t + Duration::from_millis(7));
        assert_eq!(tick.end, t + Duration::from_millis(44));
        assert_eq!(tick.state.clock_ms, 35);
    }

    #[test]
    fn rejects_disturbances_and_limits_total_poll_time() {
        let t = Instant::now();
        let disturbed = "possible restart, BLE command or clock resync";
        let stalled = "clock stalled or slow USB response";
        let check = |change: fn(&mut Sample), expected: &str| {
            let mut last = sample_at(t + Duration::from_millis(960), 20, 100);
            change(&mut last);
            let mut reads = [
                sample_at(t, 0, 100),
                sample_at(t + Duration::from_millis(900), 0, 100),
                last,
            ]
            .into_iter();
            assert_eq!(
                bracket_tick(|| Ok(reads.next().unwrap())).unwrap_err(),
                expected
            );
        };
        check(|s| s.state.boot_count += 1, disturbed);
        check(|s| s.state.ble_cmds += 1, disturbed);
        check(|s| s.state.uptime_s += 2, disturbed);
        check(|s| s.state.clock_ms += 500, "clock jumped");
        check(|s| s.end += Duration::from_secs(1), stalled);
        check(|s| s.state.clock_ms = 0, stalled);
    }

    #[test]
    fn stops_polling_on_disconnection_or_an_overdue_first_reply() {
        let t = Instant::now();
        let mut reads = [Ok(sample_at(t, 0, 100)), Err("disconnected".into())].into_iter();
        assert_eq!(
            bracket_tick(|| reads.next().unwrap()).unwrap_err(),
            "disconnected"
        );

        let mut slow = sample_at(t, 0, 100);
        slow.end = t + Duration::from_secs(1);
        let mut only = Some(slow);
        assert_eq!(
            bracket_tick(|| Ok(only.take().unwrap())).unwrap_err(),
            "clock stalled or slow USB response"
        );
    }

    #[test]
    fn fast_and_slow_across_midnight() {
        let t = Instant::now();
        let a = sample_at(t, DAY - 100_000, 100);
        for error in [-500, 500] {
            let b = sample_at(
                t + Duration::from_secs(1000),
                (900_000 + error) as u32,
                1100,
            );
            let (ms, min, max) = estimate(&a, &b).unwrap();
            assert_eq!((min, max), (999_959., 1_000_041.));
            assert_eq!(ms - (min + max) / 2., f64::from(error));
        }
    }

    #[test]
    fn rejects_disturbed_runs() {
        let t = Instant::now();
        let a = sample_at(t, 0, 100);
        let good = || sample_at(t + Duration::from_secs(100), 100_000, 200);
        assert!(estimate(&a, &good()).is_ok());
        let changes: [fn(&mut Sample); 9] = [
            |b: &mut Sample| b.state.boot_count += 1,
            |b| b.state.uptime_s = 9,
            |b| b.state.clock_ms += 2000,
            |b| b.state.ble_cmds += 1,
            |b| b.sleeps = 2,
            |b| b.asleep_s = 60,
            |b| b.asleep_s = 200,
            |b| b.asleep_s = 0,
            |b| b.start += Duration::from_secs(100),
        ];
        for change in changes {
            let mut b = good();
            change(&mut b);
            assert!(estimate(&a, &b).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "waits for the real 10 s USB ignore interval and reconnect grace"]
    fn standby_over_pty() {
        run_standby_pty(false);
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "waits for the real 10 s USB ignore interval and reconnect grace"]
    fn standby_with_heap_over_pty() {
        run_standby_pty(true);
    }

    #[cfg(unix)]
    fn with_pty(
        check_heap: bool,
        serve: impl FnOnce(&mut BufReader<serialport::TTYPort>, &str, u32),
    ) -> Result<(), String> {
        let (mut master, slave) = serialport::TTYPort::pair().unwrap();
        master.set_timeout(Duration::from_secs(16)).unwrap();
        let path = slave.name().unwrap();
        // macOS pseudo terminals reject the IOSSIOSPEED ioctl.
        let baud = if cfg!(target_os = "macos") {
            0
        } else {
            115_200
        };
        let client_path = path.clone();
        let client = std::thread::spawn(move || run_with_baud(&client_path, 10, baud, check_heap));
        let mut console = BufReader::new(master);
        serve(&mut console, &path, baud);
        client.join().unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn heap_preconditions_over_pty() {
        use std::io::Write;

        for (connected, expected) in [
            (true, "BLE connected"),
            (false, "requires firmware reporting heap_used"),
        ] {
            let error = with_pty(true, |console, _, _| {
                let mut board = bulb_fw_sim::VirtualBoard::new();
                board.app.set_ble_connection_state(connected, !connected);
                let mut respond = |cmd: &str| {
                    let mut line = String::new();
                    console.read_line(&mut line).unwrap();
                    assert_eq!(line.trim(), cmd);
                    console
                        .get_mut()
                        .write_all(board.console_cmd(cmd).1.as_bytes())
                        .unwrap();
                };
                respond("hw ble");
                if !connected {
                    // The simulator has no heap stats.
                    respond("hw perf");
                }
            })
            .unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[cfg(unix)]
    fn run_standby_pty(check_heap: bool) {
        with_pty(check_heap, |console, path, baud| {
            serve_standby(console, path, baud, check_heap);
        })
        .unwrap();
    }

    #[cfg(unix)]
    fn serve_standby(
        console: &mut BufReader<serialport::TTYPort>,
        path: &str,
        baud: u32,
        check_heap: bool,
    ) {
        use std::io::Write;

        let mut board = bulb_fw_sim::VirtualBoard::new();
        board.app.hal_mut().usb_vbus_present = true;
        board.app.hal_mut().usb_host_attached = true;
        assert!(board.console_cmd("clock 23:59").0);
        assert!(board.console_cmd("sleep now fade=0").0);
        board.advance(55_000, 20);

        let tick = bulb_fw_core::STANDBY_POLL_INTERVAL_MS;
        let mut last_tick = Instant::now();
        let mut scheduled = false;
        // Simulate radio startup taking longer than the old 20 poll limit.
        const STARTUP_POLLS: usize = 28;
        let mut offline = 0;
        let mut serve = |expected: &str, cached: bool| {
            let mut line = String::new();
            console.read_line(&mut line).unwrap();
            assert_eq!(line.trim(), expected);
            let elapsed_ms = last_tick.elapsed().as_millis() as u64;
            if scheduled {
                assert!(elapsed_ms >= 10_000);
            }
            // Only whole standby ticks update the cached clock. Keep sub-tick
            // time so repeated 1 ms polls eventually see the same tick advance.
            if !cached && elapsed_ms >= tick {
                let step = elapsed_ms / tick * tick;
                board.advance(step, tick);
                last_tick += Duration::from_millis(step);
            }
            scheduled = expected == "hw sleep light 10";
            assert!(!board.is_light_sleeping());
            let (ok, response) = match expected {
                "hw ble" if offline > 0 => {
                    offline -= 1;
                    (
                        true,
                        "OK name=\"lamp\" connected=false adv=false\n".to_owned(),
                    )
                }
                "hw ble" => (
                    true,
                    "OK name=\"lamp\" connected=false adv=true\n".to_owned(),
                ),
                "hw perf" => (
                    true,
                    "OK frames=0 heap_used=35724 heap_peak=40000 heap_size=64000\n".to_owned(),
                ),
                _ => board.console_cmd(expected),
            };
            assert!(ok, "{response}");
            if expected == "hw sleep" {
                console.get_mut().write_all(b"\r\n").unwrap();
            }
            console.get_mut().write_all(response.as_bytes()).unwrap();
            if scheduled {
                offline = STARTUP_POLLS;
                sleep(Duration::from_secs(1));
                // An exclusive open succeeds only after the client has closed.
                drop(open(path, baud).unwrap());
            }
            response
        };
        let heap_commands = ["hw ble", "hw perf", "hw ble", "hw perf", "hw ble"];
        if check_heap {
            for cmd in heap_commands {
                serve(cmd, false);
            }
        }
        for endpoint in 0..2 {
            if endpoint == 1 {
                serve("hw sleep light 10", false);
            }
            serve("hw sleep", false);
            let mut clock = |cached| State::parse(&serve("diag state", cached)).unwrap().clock_ms;
            let initial = clock(false);
            // Guarantee one unchanged reply, then follow the actual poll cadence.
            assert_eq!(clock(true), initial);
            while clock(false) == initial {}
        }
        if check_heap {
            for _ in 0..STARTUP_POLLS {
                serve("hw ble", false);
            }
            for cmd in heap_commands {
                serve(cmd, false);
            }
        }
    }
}
