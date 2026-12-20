//! Typed, testable Rust hardware bench board test orchestrator (`bulb-fw-test flash-and-test`).
//!
//! Replaces shell board test scripts with a reproducible Rust command:
//! 1. Build ESP32-C3-MINI-1-N4 production release ELF
//! 2. Audit ELF flash & SRAM footprint before flashing
//! 3. Flash via `espflash` over native USB-C Serial/JTAG (`IO18`/`IO19`)
//! 4. Auto-detect ESP32-C3 USB Serial/JTAG port (preferring Espressif VID `0x303A`)
//! 5. Run USB Serial/JTAG board test test and optional live BLE GATT tests

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use chrono::Utc;
use serialport::{SerialPortInfo, SerialPortType};

use crate::verify::FirmwarePaths;
use crate::{ble_suite, elf_audit, usb_suite};

/// Espressif Systems USB Vendor ID.
pub const ESPRESSIF_USB_VID: u16 = 0x303A;
/// ESP32-C3 native USB Serial/JTAG Product ID.
pub const ESP32C3_USB_JTAG_PID: u16 = 0x1001;

/// Configuration options for `bulb-fw-test flash-and-test`.
#[derive(Debug, Clone)]
pub struct FlashAndTestOptions {
    pub firmware_dir: Option<PathBuf>,
    pub report_dir: Option<PathBuf>,
    pub port: Option<String>,
    pub skip_flash: bool,
    pub interactive: bool,
    pub run_ble: bool,
}

/// Build the argument vector for `espflash flash`.
pub fn build_espflash_args(partitions_csv: &Path, elf: &Path, port: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "flash".to_string(),
        "--chip".to_string(),
        "esp32c3".to_string(),
        "--partition-table".to_string(),
        partitions_csv.to_string_lossy().into_owned(),
    ];
    if let Some(p) = port {
        args.push("--port".to_string());
        args.push(p.to_string());
    }
    args.push(elf.to_string_lossy().into_owned());
    args
}

/// Select the most likely ESP32-C3 native USB Serial/JTAG serial port from host ports.
pub fn select_esp32c3_port(ports: &[SerialPortInfo]) -> Option<String> {
    // 1. Exact Espressif USB Serial/JTAG VID:PID match
    if let Some(p) = ports.iter().find(|p| {
        matches!(
            &p.port_type,
            SerialPortType::UsbPort(u) if u.vid == ESPRESSIF_USB_VID && u.pid == ESP32C3_USB_JTAG_PID
        )
    }) {
        return Some(p.port_name.clone());
    }
    // 2. Any Espressif USB VID match
    if let Some(p) = ports.iter().find(|p| {
        matches!(
            &p.port_type,
            SerialPortType::UsbPort(u) if u.vid == ESPRESSIF_USB_VID
        )
    }) {
        return Some(p.port_name.clone());
    }
    // 3. Common macOS / Linux CDC-ACM names
    ports
        .iter()
        .find(|p| p.port_name.contains("cu.usbmodem") || p.port_name.contains("ttyACM"))
        .map(|p| p.port_name.clone())
}

/// Run the full physical board board test flow (build -> ELF audit -> flash -> USB test -> optional BLE test).
pub async fn run_flash_and_test(
    opts: &FlashAndTestOptions,
) -> Result<bool, Box<dyn std::error::Error>> {
    let paths = FirmwarePaths::discover(opts.firmware_dir.as_deref(), opts.report_dir.as_deref())?;
    fs::create_dir_all(&paths.report_dir)?;
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();

    if !opts.skip_flash {
        println!("==> Building ESP32-C3-MINI-1-N4 release firmware...");
        let status = Command::new("cargo")
            .args(["build", "--release"])
            .current_dir(&paths.esp_dir)
            .status()?;
        if !status.success() {
            return Err(format!("cargo build --release failed with {status}").into());
        }

        println!("==> Auditing ELF footprint before flashing...");
        let elf_report = elf_audit::run_elf_audit(&paths.prod_elf)?;
        elf_report.print_table();
        if !elf_report.passed {
            return Ok(false);
        }

        println!(
            "==> Flashing ESP32-C3 via USB-C (hold SW1 + tap SW2 if board does not auto-enter bootloader)..."
        );
        let flash_args =
            build_espflash_args(&paths.partitions_csv, &paths.prod_elf, opts.port.as_deref());
        let status = Command::new("espflash")
            .args(&flash_args)
            .current_dir(&paths.esp_dir)
            .status()?;
        if !status.success() {
            return Err(format!("espflash flash failed with {status}").into());
        }

        // Allow native USB Serial/JTAG CDC device to re-enumerate after reset.
        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    let port = match &opts.port {
        Some(p) => Some(p.clone()),
        None => {
            let ports = serialport::available_ports().unwrap_or_default();
            select_esp32c3_port(&ports)
        }
    };

    let mut all_passed = true;
    if let Some(port_name) = port {
        println!("==> Running USB Serial/JTAG board test test on {port_name}...");
        let usb_report = usb_suite::run_usb_tests(&port_name, 115_200, opts.interactive)?;
        usb_report.print_table();
        usb_report.write_outputs(
            Some(&paths.report_dir.join(format!("usb-test-{stamp}.json"))),
            Some(&paths.report_dir.join(format!("usb-test-{stamp}.md"))),
        )?;
        all_passed &= usb_report.passed;
    } else {
        println!(
            "warn: no ESP32-C3 USB Serial/JTAG port auto-detected; run `bulb-fw-test ports` and `bulb-fw-test usb --port <PORT>`"
        );
        all_passed = false;
    }

    if opts.run_ble {
        println!("==> Running live BLE GATT tests...");
        let ble_report = ble_suite::run_ble_tests(None, None, 6).await?;
        ble_report.print_table();
        ble_report.write_outputs(
            Some(&paths.report_dir.join(format!("ble-test-{stamp}.json"))),
            Some(&paths.report_dir.join(format!("ble-test-{stamp}.md"))),
        )?;
        all_passed &= ble_report.passed;
    }

    Ok(all_passed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serialport::UsbPortInfo;

    fn usb_port(name: &str, vid: u16, pid: u16) -> SerialPortInfo {
        SerialPortInfo {
            port_name: name.to_string(),
            port_type: SerialPortType::UsbPort(UsbPortInfo {
                vid,
                pid,
                serial_number: None,
                manufacturer: None,
                product: None,
            }),
        }
    }

    #[test]
    fn prefers_espressif_usb_serial_jtag_vid_pid() {
        let ports = vec![
            usb_port("/dev/cu.usbmodem101", 0x2341, 0x0043),
            usb_port(
                "/dev/cu.usbmodem202",
                ESPRESSIF_USB_VID,
                ESP32C3_USB_JTAG_PID,
            ),
        ];
        assert_eq!(
            select_esp32c3_port(&ports).as_deref(),
            Some("/dev/cu.usbmodem202")
        );
    }

    #[test]
    fn falls_back_to_cdc_acm_when_vid_absent() {
        let ports = vec![
            SerialPortInfo {
                port_name: "/dev/ttyS0".to_string(),
                port_type: SerialPortType::Unknown,
            },
            SerialPortInfo {
                port_name: "/dev/ttyACM0".to_string(),
                port_type: SerialPortType::Unknown,
            },
        ];
        assert_eq!(select_esp32c3_port(&ports).as_deref(), Some("/dev/ttyACM0"));
    }

    #[test]
    fn builds_expected_espflash_args() {
        let args = build_espflash_args(
            Path::new("partitions.csv"),
            Path::new("bulb-fw-esp32c3"),
            Some("/dev/cu.usbmodem1101"),
        );
        assert_eq!(
            args,
            vec![
                "flash",
                "--chip",
                "esp32c3",
                "--partition-table",
                "partitions.csv",
                "--port",
                "/dev/cu.usbmodem1101",
                "bulb-fw-esp32c3"
            ]
        );
    }
}
