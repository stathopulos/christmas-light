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
use serde_json::{json, Value};

use crate::build_id;
use crate::perf_check;
use crate::production_boot;
use crate::report::{TestCaseResult, TestReport};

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

/// Extract and parse the JSON payload following a `DIAG_JSON ` marker line.
pub fn parse_diag_json_line(output: &str) -> Result<Value, String> {
    let line = output
        .lines()
        .find_map(|l| l.trim().strip_prefix("DIAG_JSON "))
        .ok_or_else(|| format!("missing `DIAG_JSON` line in response: {output:?}"))?;
    serde_json::from_str(line).map_err(|e| format!("invalid DIAG_JSON payload ({e}): {line}"))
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
        let t0 = Instant::now();
        let res = production_boot::run(qemu_bin, firmware);
        cases.push(TestCaseResult {
            id: "QEMU-01".into(),
            name: "Production image runs its main loop".into(),
            passed: res.is_ok(),
            duration_ms: t0.elapsed().as_millis() as u64,
            detail: match res {
                Ok(d) => d,
                Err(e) => e,
            },
            metrics: Some(json!({ "image": firmware.join("merged.bin").display().to_string() })),
        });
    }

    // Launch the interactive QEMU runtime image (same RV32IMC esp-hal + esp-rtos + EspFlashStore + FirmwareApp).
    let mut session = match QemuSession::spawn(qemu_bin, qemu_merged_bin, "runtime", &[]) {
        Ok(s) => s,
        Err(err) => {
            cases.push(TestCaseResult {
                id: "QEMU-02".into(),
                name: "QEMU runtime boot & UART0 banner".into(),
                passed: false,
                duration_ms: 0,
                detail: err,
                metrics: None,
            });
            return Ok(TestReport::from_cases(
                "ESP32-C3 QEMU Emulation Test",
                qemu_bin.display().to_string(),
                cases,
            ));
        }
    };

    // QEMU-02: Bootloader + partition table + Rust FirmwareApp ready banner
    let t0 = Instant::now();
    let boot_res = session
        .read_until(BOOT_BANNER, Duration::from_secs(8))
        .and_then(|log| {
            validate_bootloader_log(&log)?;
            Ok(
                "ROM + bootloader + bulb_cfg partition + Rust firmware UART0 console ready"
                    .to_string(),
            )
        });
    let booted = boot_res.is_ok();
    cases.push(TestCaseResult {
        id: "QEMU-02".into(),
        name: "QEMU runtime boot & UART0 banner".into(),
        passed: booted,
        duration_ms: t0.elapsed().as_millis() as u64,
        detail: match boot_res {
            Ok(d) => d,
            Err(e) => e,
        },
        metrics: Some(json!({ "image": qemu_merged_bin.display().to_string() })),
    });

    if !booted {
        return Ok(TestReport::from_cases(
            "ESP32-C3 QEMU Emulation Test",
            qemu_bin.display().to_string(),
            cases,
        ));
    }

    // QEMU-03: `info` + `diag selfcheck` executing on RV32IMC machine code, and the ID of this image
    let t0 = Instant::now();
    let sc_res = (|| -> Result<(String, Value), String> {
        let info = session.exec_until("info", "Christmas Bulb [ON]", Duration::from_secs(4))?;
        if !info.contains("bri=78% (200)") {
            return Err(format!("unexpected default info output: {info:?}"));
        }
        let raw = session.exec_until("diag selfcheck", "DIAG_JSON ", Duration::from_secs(4))?;
        let val = parse_diag_json_line(&raw)?;
        let ok = val["pass"].as_bool() == Some(true)
            && val["hw_rev"].as_u64() == Some(1)
            && val["boot_count"].as_u64() == Some(1)
            && val["reset"].as_str() == Some("power_on")
            && val["led_encoder_ok"].as_bool() == Some(true)
            && val["protocol_ok"].as_bool() == Some(true)
            && val["power_limit_ok"].as_bool() == Some(true)
            && val["storage_ok"].as_bool() == Some(true)
            && val["adv_packet_ok"].as_bool() == Some(true);
        if !ok {
            return Err(format!("selfcheck did not pass: {val}"));
        }
        let hw_info = session.exec_until("hw info", "PINS ", Duration::from_secs(4))?;
        let image = fs::read(qemu_merged_bin).map_err(|e| e.to_string())?;
        let expected = build_id::in_app(image.get(0x10000..).unwrap_or_default())?;
        build_id::check(val["build_id"].as_str(), Some(&expected))?;
        build_id::check(build_id::reported(&hw_info), Some(&expected))?;
        Ok((
            format!(
                "fw={} hw_rev={} boot_count={} reset={} all checks passed, build_id={expected} (this QEMU image only, not the release)",
                val["fw"].as_str().unwrap_or("?"),
                val["hw_rev"],
                val["boot_count"],
                val["reset"].as_str().unwrap_or("?"),
            ),
            val,
        ))
    })();
    cases.push(TestCaseResult {
        id: "QEMU-03".into(),
        name: "RV32IMC firmware selfcheck & info".into(),
        passed: sc_res.is_ok(),
        duration_ms: t0.elapsed().as_millis() as u64,
        detail: match &sc_res {
            Ok((d, _)) => d.clone(),
            Err(e) => e.clone(),
        },
        metrics: sc_res.ok().map(|(_, v)| v),
    });

    // QEMU-04: Mutate bulb state + `hw flash save` + `hw flash verify` on emulated GD25Q32 NOR flash
    let t0 = Instant::now();
    let flash_res = (|| -> Result<String, String> {
        let b = session.exec_until("brightness 175", "bri=69% (175)", Duration::from_secs(4))?;
        let c = session.exec_until(
            "color 200 40 10 0",
            "mode=solid(#c8280a w=0)",
            Duration::from_secs(4),
        )?;
        let save = session.exec_until(
            "hw flash save",
            "OK flash_saved seq=",
            Duration::from_secs(5),
        )?;
        let verify = session.exec_until(
            "hw flash verify",
            "OK flash_verify seq=",
            Duration::from_secs(5),
        )?;
        let _ = (b, c);
        Ok(format!("{} | {}", save.trim(), verify.trim()))
    })();
    cases.push(TestCaseResult {
        id: "QEMU-04".into(),
        name: "GD25Q32 SPI NOR flash save & verify".into(),
        passed: flash_res.is_ok(),
        duration_ms: t0.elapsed().as_millis() as u64,
        detail: match flash_res {
            Ok(d) => d,
            Err(e) => e,
        },
        metrics: None,
    });

    // QEMU-05: Heap and main stack use of the commands above, before a reboot clears the peaks.
    // QEMU's timing means nothing.
    let t0 = Instant::now();
    let perf = session.exec_until("hw perf", "OK frames=", Duration::from_secs(4));
    cases.push(perf_check::case(
        "QEMU-05",
        perf,
        &perf_check::EMULATOR,
        t0.elapsed().as_millis() as u64,
    ));

    // QEMU-06: Software reset (`reboot`) and verified NOR flash recovery across reset
    let t0 = Instant::now();
    let reboot_res = (|| -> Result<(String, Value), String> {
        let reboot_log = session.exec_until("reboot", BOOT_BANNER, Duration::from_secs(8))?;
        if !reboot_log.contains("OK rebooting") {
            return Err("deferred `OK rebooting` banner missing before reset".into());
        }
        if !reboot_log.contains("RTC_SW_SYS_RST") {
            return Err("ESP-ROM did not report RTC_SW_SYS_RST after reboot".into());
        }
        let info = session.exec_until("info", "Christmas Bulb [ON]", Duration::from_secs(4))?;
        if !info.contains("bri=69% (175)") || !info.contains("mode=solid(#c8280a w=0)") {
            return Err(format!(
                "state did not persist across QEMU software reset: {info:?}"
            ));
        }
        let raw = session.exec_until("diag selfcheck", "DIAG_JSON ", Duration::from_secs(4))?;
        let val = parse_diag_json_line(&raw)?;
        if val["boot_count"].as_u64() != Some(2) || val["reset"].as_str() != Some("software") {
            return Err(format!("unexpected post-reboot metadata: {val}"));
        }
        Ok((
            "deferred reboot flushed OK; RTC_SW_SYS_RST -> boot_count=2, bri=175 & solid(#c8280a w=0) recovered from bulb_cfg".to_string(),
            val,
        ))
    })();
    cases.push(TestCaseResult {
        id: "QEMU-06".into(),
        name: "Software reboot & NOR persistence".into(),
        passed: reboot_res.is_ok(),
        duration_ms: t0.elapsed().as_millis() as u64,
        detail: match &reboot_res {
            Ok((d, _)) => d.clone(),
            Err(e) => e.clone(),
        },
        metrics: reboot_res.ok().map(|(_, v)| v),
    });
    drop(session);

    cases.extend(crate::reboot_suite::run_reboot_tests(
        qemu_bin,
        qemu_merged_bin,
    ));

    Ok(TestReport::from_cases(
        "ESP32-C3 QEMU Emulation Test",
        qemu_bin.display().to_string(),
        cases,
    ))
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
    fn parses_diag_json_selfcheck_line() {
        let raw = "noise\nDIAG_JSON {\"pass\":true,\"boot_count\":2,\"reset\":\"software\"}\n";
        let v = parse_diag_json_line(raw).unwrap();
        assert_eq!(v["pass"].as_bool(), Some(true));
        assert_eq!(v["boot_count"].as_u64(), Some(2));
        assert_eq!(v["reset"].as_str(), Some("software"));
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
