//! Automated ESP32-C3 QEMU emulation test suite (`bulb-fw-test qemu`).
//!
//! Runs the compiled `riscv32imc-unknown-none-elf` firmware inside Espressif's open-source
//! QEMU fork (`espressif/qemu`, `qemu-system-riscv32 -M esp32c3`) against a real 4 MiB
//! emulated SPI NOR flash image (`gd25q32`), exercising:
//! - ESP32-C3 ROM bootloader & ESP-IDF 2nd-stage bootloader
//! - Custom `partitions.csv` (`bulb_cfg` at `0x3f0000`, `64 KiB`)
//! - Real `esp-hal` + `esp-rtos` + `TIMG1` WDT + `esp_hal::flash::Flash` NOR flash persistence
//! - Live interactive `bulb-fw-core` diagnostic console over emulated `UART0`
//! - Software reset (`reboot`) and verified NOR flash recovery across reset
//! - Clock and daily schedule across restarts (`reboot_suite`)

use std::env;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use bulb_client::Console;
use bulb_fw_core::crash::RESTART_NOTICE;

use crate::build_id;
use crate::perf_check;
use crate::production_boot;
use crate::report::{diag_json, TestCaseResult, TestReport};

/// Required SPI flash image size for `qemu-system-riscv32 -M esp32c3` (4 MiB).
pub const QEMU_FLASH_SIZE_BYTES: usize = 4 * 1024 * 1024;

pub const BOOT_BANNER: &str = "[christmas-bulb] ESP32-C3 Rev A (QEMU) ready";

/// Discover an Espressif `qemu-system-riscv32` binary that supports `-M esp32c3`.
pub fn find_esp_qemu(explicit: Option<&Path>) -> Result<PathBuf, String> {
    let candidate = explicit
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("ESP_QEMU_BIN")
                .filter(|p| !p.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from("qemu-system-riscv32"));
    let out = Command::new(&candidate)
        .args(["-M", "help"])
        .output()
        .map_err(|err| format!("failed to run {}: {err}", candidate.display()))?;
    if !out.status.success() || !supports_esp32c3_machine(&String::from_utf8_lossy(&out.stdout)) {
        return Err(format!(
            "{} does not report an esp32c3 machine. Use Espressif QEMU with `--qemu-bin` or ESP_QEMU_BIN.",
            candidate.display()
        ));
    }
    Ok(candidate)
}

#[test]
fn explicit_qemu_path_never_falls_back_to_another_emulator() {
    let missing = Path::new("missing-dir/missing-qemu");
    let err = find_esp_qemu(Some(missing)).unwrap_err();
    assert!(err.contains("missing-qemu"));
}

/// Returns `true` if `qemu-system-riscv32 -M help` output includes the `esp32c3` machine.
pub fn supports_esp32c3_machine(machine_help_output: &str) -> bool {
    machine_help_output.lines().any(|line| {
        line.split_whitespace()
            .next()
            .is_some_and(|name| name == "esp32c3")
    })
}

/// Validate ESP32-C3 ROM + 2nd-stage bootloader output for our `bulb_cfg` partition and app load.
pub fn validate_bootloader_log(log: &str) -> Result<(), String> {
    let required = [
        ("ESP-ROM:esp32c3", "ESP32-C3 ROM banner"),
        ("2nd stage bootloader", "ESP-IDF 2nd-stage bootloader"),
        (
            "Loaded app from partition at offset 0x10000",
            "factory app load at 0x10000",
        ),
    ];
    for (needle, desc) in required {
        if !log.contains(needle) {
            return Err(format!("missing {desc} ({needle:?}) in bootloader log"));
        }
    }

    // Require name, data/undefined type+subtype, offset, and size on the same partition row.
    let has_bulb_cfg_row = log.lines().any(|line| {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let Some(name_pos) = tokens.iter().position(|&t| t == "bulb_cfg") else {
            return false;
        };
        tokens[name_pos + 1..]
            .windows(4)
            .any(|w| w == ["01", "06", "003f0000", "00010000"])
    });
    if !has_bulb_cfg_row {
        return Err(
            "missing `bulb_cfg` partition row (01 06 003f0000 00010000) in bootloader log".into(),
        );
    }

    Ok(())
}

/// Returns `true` when `text` contains a complete `\n`-terminated line matching `needle`.
fn contains_complete_line(text: &str, needle: &str) -> bool {
    text.split_inclusive('\n')
        .any(|line| line.ends_with('\n') && line.contains(needle))
}

/// Copy a merged ESP32-C3 image into a 4 MiB raw flash file padded with erased `0xFF` bytes.
pub fn prepare_4mb_flash_image(src: &Path, dst: &Path) -> Result<(), String> {
    let mut data = fs::read(src)
        .map_err(|e| format!("failed to read merged flash image {}: {e}", src.display()))?;
    if data.len() > QEMU_FLASH_SIZE_BYTES {
        return Err(format!(
            "flash image {} is {} bytes (> 4 MiB QEMU flash size)",
            src.display(),
            data.len()
        ));
    }
    if data.len() < QEMU_FLASH_SIZE_BYTES {
        data.resize(QEMU_FLASH_SIZE_BYTES, 0xFF);
    }
    fs::write(dst, &data)
        .map_err(|e| format!("failed to write temp QEMU flash {}: {e}", dst.display()))
}

pub struct TempFileGuard(pub PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub struct QemuSession {
    child: Child,
    stream: TcpStream,
    flash: Option<TempFileGuard>,
}

impl Drop for QemuSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl QemuSession {
    pub fn spawn(
        qemu_bin: &Path,
        merged_bin: &Path,
        tag: &str,
        extra_args: &[&str],
    ) -> Result<Self, String> {
        let temp_flash = env::temp_dir().join(format!(
            "bulb-fw-test-qemu-{}-{}.bin",
            std::process::id(),
            tag
        ));
        prepare_4mb_flash_image(merged_bin, &temp_flash)?;
        let flash = TempFileGuard(temp_flash);
        let mut session = Self::start(qemu_bin, &flash.0, extra_args)?;
        session.flash = Some(flash);
        Ok(session)
    }

    /// Cut the power and turn it on again. Only flash keeps its content.
    pub fn power_cycle(&mut self, qemu_bin: &Path) -> Result<(), String> {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let flash = self
            .flash
            .take()
            .ok_or("this session does not own its flash")?;
        *self = Self::start(qemu_bin, &flash.0, &[])?;
        self.flash = Some(flash);
        Ok(())
    }

    /// Power on a chip with this 4 MiB flash, which keeps what the chip writes. Dropping the
    /// session cuts the power.
    pub fn start(qemu_bin: &Path, flash: &Path, extra_args: &[&str]) -> Result<Self, String> {
        // Reserve an ephemeral loopback port for QEMU's UART0 TCP serial server.
        let port = {
            let listener = TcpListener::bind("127.0.0.1:0")
                .map_err(|e| format!("failed to allocate loopback port: {e}"))?;
            listener
                .local_addr()
                .map_err(|e| format!("failed to read local port: {e}"))?
                .port()
        };

        let drive_arg = format!("file={},if=mtd,format=raw", flash.display());
        // QEMU sends a few bytes at a time. Without `nodelay`, Linux holds them back until it gets
        // an acknowledgment, which adds 40 ms to every reply.
        let serial_arg = format!("tcp:127.0.0.1:{port},server=on,wait=on,nodelay=on");

        let mut child = Command::new(qemu_bin)
            .args([
                "-nographic",
                "-M",
                "esp32c3",
                "-drive",
                &drive_arg,
                "-serial",
                &serial_arg,
                "-monitor",
                "none",
            ])
            .args(extra_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to launch {}: {e}", qemu_bin.display()))?;

        let deadline = Instant::now() + Duration::from_secs(6);
        let stream = loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => {
                    if let Ok(Some(status)) = child.try_wait() {
                        let mut stderr = String::new();
                        if let Some(mut err) = child.stderr.take() {
                            let _ = err.read_to_string(&mut stderr);
                        }
                        return Err(format!(
                            "QEMU exited early with {status} before opening serial port: {}",
                            stderr.trim()
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(30));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "timed out connecting to QEMU serial port 127.0.0.1:{port}: {err}"
                    ));
                }
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_millis(120)))
            .map_err(|e| format!("failed to set read timeout: {e}"))?;
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .map_err(|e| format!("failed to set write timeout: {e}"))?;

        Ok(Self {
            child,
            stream,
            flash: None,
        })
    }

    /// The same serial port as `bulb owner` and `bulb update` use it.
    pub fn console(&self) -> Result<Console<TcpStream>, String> {
        self.stream().map(Console::new)
    }

    pub fn stream(&self) -> Result<TcpStream, String> {
        self.stream.try_clone().map_err(|e| e.to_string())
    }

    /// Read until a line contains `needle`. A crash of the firmware is an error.
    pub fn read_until(&mut self, needle: &str, timeout: Duration) -> Result<String, String> {
        self.read_until_any(&[needle], timeout)
    }

    pub fn read_until_any(
        &mut self,
        needles: &[&str],
        timeout: Duration,
    ) -> Result<String, String> {
        self.read(needles, Some(RESTART_NOTICE), timeout)
    }

    fn read(
        &mut self,
        needles: &[&str],
        failure: Option<&str>,
        timeout: Duration,
    ) -> Result<String, String> {
        let deadline = Instant::now() + timeout;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        while Instant::now() < deadline {
            match self.stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf);
                    if needles
                        .iter()
                        .any(|line| contains_complete_line(&text, line))
                    {
                        // Drain any trailing bytes on the same burst briefly.
                        let drain_end = Instant::now() + Duration::from_millis(60);
                        while Instant::now() < drain_end {
                            match self.stream.read(&mut chunk) {
                                Ok(m) if m > 0 => buf.extend_from_slice(&chunk[..m]),
                                _ => break,
                            }
                        }
                        return Ok(String::from_utf8_lossy(&buf).into_owned());
                    }
                    if failure.is_some_and(|line| contains_complete_line(&text, line)) {
                        // The record follows.
                        while let Ok(n @ 1..) = self.stream.read(&mut chunk) {
                            buf.extend_from_slice(&chunk[..n]);
                        }
                        let text = String::from_utf8_lossy(&buf);
                        return Err(format!("the firmware crashed: {}", text.trim()));
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(e) => return Err(format!("QEMU serial read error: {e}")),
            }
        }
        Err(format!(
            "timed out waiting for {needles:?}; captured {} bytes: {:?}",
            buf.len(),
            String::from_utf8_lossy(&buf)
        ))
    }

    pub fn exec_until(
        &mut self,
        cmd: &str,
        expected_needle: &str,
        timeout: Duration,
    ) -> Result<String, String> {
        self.send(cmd)?;
        self.read_until(expected_needle, timeout)
    }

    /// Run a command that crashes the firmware, and read until it is ready again.
    pub fn crash(&mut self, cmd: &str, timeout: Duration) -> Result<String, String> {
        self.send(cmd)?;
        self.wait_after_crash(timeout)
    }

    /// Read until firmware that starts after a crash is ready.
    pub fn wait_after_crash(&mut self, timeout: Duration) -> Result<String, String> {
        self.read(&[BOOT_BANNER], None, timeout)
    }

    pub fn send(&mut self, cmd: &str) -> Result<(), String> {
        let line = format!("{cmd}\n");
        self.stream
            .write_all(line.as_bytes())
            .map_err(|e| format!("QEMU serial write `{cmd}` failed: {e}"))?;
        self.stream
            .flush()
            .map_err(|e| format!("QEMU serial flush `{cmd}` failed: {e}"))
    }
}

/// Run the full automated ESP32-C3 QEMU emulation test suite. `production` is the directory of the
/// release image, which only the first case needs.
pub fn run_qemu_tests(
    qemu_bin: &Path,
    qemu_merged_bin: &Path,
    production: Option<&Path>,
) -> Result<TestReport, Box<dyn std::error::Error>> {
    let mut cases = Vec::new();

    // QEMU-01: Boot the unmodified production image until its main loop is running.
    if let Some(firmware) = production {
        cases.push(TestCaseResult::new(
            "QEMU-01",
            "Production image runs its main loop",
            Instant::now(),
            production_boot::run(qemu_bin, firmware),
        ));
    }

    // QEMU-02: Bootloader + partition table + Rust FirmwareApp ready banner. This image has the same
    // RV32IMC esp-hal + esp-rtos + EspFlashStore + FirmwareApp, and a console on UART0.
    let start = Instant::now();
    let booted =
        QemuSession::spawn(qemu_bin, qemu_merged_bin, "runtime", &[]).and_then(|mut qemu| {
            let log = qemu.read_until(BOOT_BANNER, Duration::from_secs(8))?;
            validate_bootloader_log(&log)?;
            Ok(qemu)
        });
    let (session, result) = match booted {
        Ok(session) => (
            Some(session),
            Ok("ROM + bootloader + bulb_cfg partition + Rust firmware UART0 console ready".into()),
        ),
        Err(err) => (None, Err(err)),
    };
    cases.push(TestCaseResult::new(
        "QEMU-02",
        "QEMU runtime boot & UART0 banner",
        start,
        result,
    ));
    if let Some(session) = session {
        run_console_tests(session, qemu_merged_bin, &mut cases);
        cases.extend(crate::reboot_suite::run_reboot_tests(
            qemu_bin,
            qemu_merged_bin,
        ));
    }

    Ok(TestReport::from_cases(
        "ESP32-C3 QEMU Emulation Test",
        qemu_bin.display().to_string(),
        cases,
    ))
}

fn run_console_tests(mut session: QemuSession, image: &Path, cases: &mut Vec<TestCaseResult>) {
    const REPLY: Duration = Duration::from_secs(5);

    // QEMU-03: `info` + `diag selfcheck` executing on RV32IMC machine code, and the ID of this image
    let start = Instant::now();
    let result = (|| {
        let info = session.exec_until("info", "Christmas Bulb [ON]", REPLY)?;
        if !info.contains("bri=78% (200)") {
            return Err(format!("unexpected default info output: {info:?}"));
        }
        let val = diag_json(&session.exec_until("diag selfcheck", "DIAG_JSON ", REPLY)?)?;
        if val["pass"] != true
            || val["hw_rev"] != 1
            || val["boot_count"] != 1
            || val["reset"] != "power_on"
        {
            return Err(format!("selfcheck did not pass: {val}"));
        }
        let hw_info = session.exec_until("hw info", "PINS ", REPLY)?;
        let image = fs::read(image).map_err(|e| e.to_string())?;
        let expected = build_id::in_app(image.get(0x10000..).unwrap_or_default())?;
        build_id::check(val["build_id"].as_str(), Some(&expected))?;
        build_id::check(build_id::reported(&hw_info), Some(&expected))?;
        Ok((
            format!(
                "fw={} all checks passed on the first start, build_id={expected} (this QEMU image only, not the release)",
                val["fw"].as_str().unwrap_or("?"),
            ),
            Some(val),
        ))
    })();
    cases.push(TestCaseResult::measured(
        "QEMU-03",
        "RV32IMC firmware selfcheck & info",
        start,
        result,
    ));

    // QEMU-04: Mutate bulb state + `hw flash save` + `hw flash verify` on emulated GD25Q32 NOR flash
    let start = Instant::now();
    let result = (|| {
        session.exec_until("brightness 175", "bri=69% (175)", REPLY)?;
        session.exec_until("color 200 40 10 0", "mode=solid(#c8280a w=0)", REPLY)?;
        let save = session.exec_until("hw flash save", "OK flash_saved seq=", REPLY)?;
        let verify = session.exec_until("hw flash verify", "OK flash_verify seq=", REPLY)?;
        Ok(format!("{} | {}", save.trim(), verify.trim()))
    })();
    cases.push(TestCaseResult::new(
        "QEMU-04",
        "GD25Q32 SPI NOR flash save & verify",
        start,
        result,
    ));

    // QEMU-05: Heap and main stack use of the commands above, before a reboot clears the peaks.
    // QEMU's timing means nothing.
    let start = Instant::now();
    let perf = session.exec_until("hw perf", "OK frames=", REPLY);
    cases.push(perf_check::case(
        "QEMU-05",
        perf,
        &perf_check::EMULATOR,
        start,
    ));

    // QEMU-06: Software reset (`reboot`) and verified NOR flash recovery across reset
    let start = Instant::now();
    let result = (|| {
        let log = session.exec_until("reboot", BOOT_BANNER, Duration::from_secs(8))?;
        if !log.contains("OK rebooting") {
            return Err("deferred `OK rebooting` banner missing before reset".into());
        }
        if !log.contains("RTC_SW_SYS_RST") {
            return Err("ESP-ROM did not report RTC_SW_SYS_RST after reboot".into());
        }
        let info = session.exec_until("info", "Christmas Bulb [ON]", REPLY)?;
        if !info.contains("bri=69% (175)") || !info.contains("mode=solid(#c8280a w=0)") {
            return Err(format!(
                "state did not persist across QEMU software reset: {info:?}"
            ));
        }
        let val = diag_json(&session.exec_until("diag selfcheck", "DIAG_JSON ", REPLY)?)?;
        if val["boot_count"] != 2 || val["reset"] != "software" {
            return Err(format!("unexpected post-reboot metadata: {val}"));
        }
        Ok((
            "deferred reboot flushed OK; RTC_SW_SYS_RST -> boot_count=2, bri=175 & solid(#c8280a w=0) recovered from bulb_cfg".into(),
            Some(val),
        ))
    })();
    cases.push(TestCaseResult::measured(
        "QEMU-06",
        "Software reboot & NOR persistence",
        start,
        result,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_espressif_esp32c3_machine_support() {
        let espressif_help = "\
Supported machines are:
esp32c3              Espressif ESP32-C3 machine
esp32c6              Espressif ESP32-C6 machine
virt                 RISC-V VirtIO board
";
        let upstream_help = "\
Supported machines are:
sifive_e             RISC-V Board compatible with SiFive E SDK
virt                 RISC-V VirtIO board
";
        assert!(supports_esp32c3_machine(espressif_help));
        assert!(!supports_esp32c3_machine(upstream_help));
    }

    #[test]
    fn validates_esp32c3_bootloader_and_bulb_cfg_partition() {
        let sample = "\
ESP-ROM:esp32c3-api1-20210207
I (0) boot: ESP-IDF v5.5.1 2nd stage bootloader
I (12) boot:  3 bulb_cfg         Unknown data     01 06 003f0000 00010000
I (40) boot: Loaded app from partition at offset 0x10000
";
        assert!(validate_bootloader_log(sample).is_ok());
        assert!(validate_bootloader_log("ESP-ROM:esp32c3 only").is_err());

        // Independent substrings on different rows must fail validation.
        let split_rows = "\
ESP-ROM:esp32c3-api1-20210207
I (0) boot: ESP-IDF v5.5.1 2nd stage bootloader
I (11) boot:  2 other            Unknown data     01 06 003f0000 00010000
I (12) boot:  3 bulb_cfg         Unknown data     01 06 003e0000 00008000
I (40) boot: Loaded app from partition at offset 0x10000
";
        assert!(validate_bootloader_log(split_rows).is_err());
    }

    #[test]
    fn requires_newline_terminated_line_for_needle_match() {
        assert!(!contains_complete_line(
            "DIAG_JSON {\"pass\":true}",
            "DIAG_JSON "
        ));
        assert!(contains_complete_line(
            "DIAG_JSON {\"pass\":true}\n",
            "DIAG_JSON "
        ));
        assert!(contains_complete_line(
            "noise\nDIAG_JSON {\"pass\":true}\r\n",
            "DIAG_JSON "
        ));
    }

    #[test]
    fn pads_smaller_flash_image_to_exact_4mb() {
        let base = env::temp_dir().join(format!("bulb-fw-test-pad-test-{}", std::process::id()));
        let src = base.with_extension("src.bin");
        let dst = base.with_extension("dst.bin");
        fs::write(&src, [0x11u8, 0x22, 0x33]).unwrap();
        prepare_4mb_flash_image(&src, &dst).unwrap();
        let out = fs::read(&dst).unwrap();
        assert_eq!(out.len(), QEMU_FLASH_SIZE_BYTES);
        assert_eq!(&out[..3], &[0x11, 0x22, 0x33]);
        assert!(out[3..].iter().all(|&b| b == 0xFF));
        let _ = fs::remove_file(&src);
        let _ = fs::remove_file(&dst);
    }
}
