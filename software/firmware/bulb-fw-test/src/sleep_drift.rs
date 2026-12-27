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
    // clock_ms is cached. Bracket an actual firmware tick with two different readings.
    let start = Instant::now();
    let first = State::parse(&reply(port, "diag state")?)?;
    sleep(Duration::from_millis(
        2 * bulb_fw_core::STANDBY_POLL_INTERVAL_MS,
    ));
    let state = State::parse(&reply(port, "diag state")?)?;
    let end = Instant::now();
    let advance = u64::from(state.elapsed(&first)?);
    let window = end.duration_since(start);
    // The first cached value may predate the request by a standby tick.
    if advance == 0
        || window > Duration::from_secs(1)
        || advance > window.as_millis() as u64 + 2 * bulb_fw_core::STANDBY_POLL_INTERVAL_MS
    {
        return Err("clock stalled, jumped or slow USB response".into());
    }
    Ok(Sample {
        start,
        end,
        state,
        sleeps,
        asleep_s,
    })
}

fn open(path: &str, baud: u32) -> Result<Box<dyn SerialPort>, String> {
    serialport::new(path, baud)
        .preserve_dtr_on_open()
        .timeout(Duration::from_secs(2))
        .open()
        .map_err(|e| format!("{path}: {e}"))
}

pub fn run(path: &str, seconds: u64) -> Result<(), String> {
    run_with_baud(path, seconds, 115_200)
}

fn run_with_baud(path: &str, seconds: u64, baud: u32) -> Result<(), String> {
    let mut port = open(path, baud)?;
    let a = sample(&mut *port)?;
    let ack = reply(&mut *port, &format!("hw sleep light {seconds}"))?;
    if ack != format!("OK sleep_scheduled=light ignore_usb_s={seconds}") {
        return Err(format!("unexpected sleep acknowledgement: {ack}"));
    }
    drop(port);
    println!("Waiting {seconds} s for light sleep, then reopening {path}...");
    sleep(Duration::from_secs(seconds + 2));
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut port = loop {
        match open(path, baud) {
            Ok(port) => break port,
            Err(_) if Instant::now() < deadline => sleep(Duration::from_secs(1)),
            Err(e) => return Err(e),
        }
    };
    let b = sample(&mut *port)?;
    let (ms, min, max) = estimate(&a, &b)?;
    let host = (min + max) / 2.;
    let ppm = |elapsed| (ms / elapsed - 1.) * 1e6;
    println!(
        "light_sleeps={}, ~{} s asleep, bulb {ms} ms, host {min:.2}..{max:.2} ms",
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        use std::io::Write;

        let (mut master, slave) = serialport::TTYPort::pair().unwrap();
        master.set_timeout(Duration::from_secs(16)).unwrap();
        let path = slave.name().unwrap();
        // macOS pseudo terminals reject the IOSSIOSPEED ioctl.
        let baud = if cfg!(target_os = "macos") {
            0
        } else {
            115_200
        };
        let client = std::thread::spawn(move || run_with_baud(&path, 10, baud).unwrap());
        let mut console = BufReader::new(master);
        let mut board = bulb_fw_sim::VirtualBoard::new();
        board.app.hal_mut().usb_vbus_present = true;
        board.app.hal_mut().usb_host_attached = true;
        assert!(board.console_cmd("clock 23:59").0);
        assert!(board.console_cmd("sleep now fade=0").0);
        board.advance(55_000, 20);

        let mut last = Instant::now();
        let mut scheduled = false;
        let reads = ["hw sleep", "diag state", "diag state"];
        for expected in reads.into_iter().chain(["hw sleep light 10"]).chain(reads) {
            let mut line = String::new();
            console.read_line(&mut line).unwrap();
            assert_eq!(line.trim(), expected);
            let now = Instant::now();
            let elapsed = now.duration_since(last);
            if scheduled {
                assert!(elapsed >= Duration::from_secs(10));
            }
            board.advance(elapsed.as_millis() as u64, 20);
            scheduled = expected == "hw sleep light 10";
            last = now;
            assert!(!board.is_light_sleeping());
            let (ok, response) = board.console_cmd(expected);
            assert!(ok, "{response}");
            if expected == "hw sleep" {
                console.get_mut().write_all(b"\r\n").unwrap();
            }
            console.get_mut().write_all(response.as_bytes()).unwrap();
            if scheduled {
                sleep(Duration::from_secs(1));
                // An exclusive open succeeds only after the client has closed.
                drop(open(&slave.name().unwrap(), baud).unwrap());
            }
        }
        client.join().unwrap();
    }
}
