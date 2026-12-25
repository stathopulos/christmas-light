//! Audit a supplied firmware bundle before writing it to a physical board and testing USB and BLE.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use jiff::Timestamp;
use serialport::{SerialPortInfo, SerialPortType};

use crate::{ble_suite, elf_audit, usb_suite};

/// Espressif Systems USB Vendor ID.
pub const ESPRESSIF_USB_VID: u16 = 0x303A;
/// ESP32-C3 native USB Serial/JTAG Product ID.
pub const ESP32C3_USB_JTAG_PID: u16 = 0x1001;

/// Configuration options for `bulb-fw-test flash-and-test`.
#[derive(Debug, Clone)]
pub struct FlashAndTestOptions {
    pub firmware: Option<PathBuf>,
    pub report_dir: PathBuf,
    pub port: Option<String>,
    pub interactive: bool,
    pub run_ble: bool,
}

/// Build the argument vector for `espflash flash`. Erasing `otadata` starts the app that this
/// writes, even if the bulb last updated itself into the other slot.
pub fn build_espflash_args(firmware: &Path, port: Option<&str>) -> Vec<String> {
    let file = |name| firmware.join(name).to_string_lossy().into_owned();
    let mut args = vec![
        "flash".to_string(),
        "--chip".to_string(),
        "esp32c3".to_string(),
        "--flash-size".to_string(),
        "4mb".to_string(),
        "--bootloader".to_string(),
        file("bootloader.bin"),
        "--partition-table".to_string(),
        file("partitions.csv"),
        "--erase-parts".to_string(),
        "otadata".to_string(),
    ];
    if let Some(p) = port {
        args.push("--port".to_string());
        args.push(p.to_string());
    }
    args.push(file("firmware.elf"));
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

/// Look for a connected board.
pub fn find_port() -> Option<String> {
    select_esp32c3_port(&serialport::available_ports().unwrap_or_default())
}

/// Run the full physical board test flow (ELF audit -> flash -> USB test -> optional BLE test).
pub async fn run_flash_and_test(
    opts: &FlashAndTestOptions,
) -> Result<bool, Box<dyn std::error::Error>> {
    fs::create_dir_all(&opts.report_dir)?;
    let stamp = Timestamp::now().strftime("%Y%m%dT%H%M%SZ").to_string();

    if let Some(firmware) = &opts.firmware {
        let elf = firmware.join("firmware.elf");
        println!("==> Auditing ELF footprint before flashing...");
        let elf_report = elf_audit::run_elf_audit(&elf)?;
        elf_report.print_table();
        if !elf_report.passed {
            return Ok(false);
        }

        println!(
            "==> Flashing ESP32-C3 via USB-C (hold SW1 + tap SW2 if board does not auto-enter bootloader)..."
        );
        let flash_args = build_espflash_args(firmware, opts.port.as_deref());
        let status = Command::new("espflash")
            .args(&flash_args)
            .env("ESPFLASH_SKIP_UPDATE_CHECK", "true")
            .status()?;
        if !status.success() {
            return Err(format!("espflash flash failed with {status}").into());
        }

        // Allow native USB Serial/JTAG CDC device to re-enumerate after reset.
        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    let port = match &opts.port {
        Some(p) => Some(p.clone()),
        None => find_port(),
    };

    let mut all_passed = true;
    if let Some(port_name) = port {
        println!("==> Running USB Serial/JTAG board tests on {port_name}...");
        let usb_report = usb_suite::run_usb_tests(&port_name, 115_200, opts.interactive)?;
        usb_report.print_table();
        usb_report.write_outputs(
            Some(&opts.report_dir.join(format!("usb-test-{stamp}.json"))),
            Some(&opts.report_dir.join(format!("usb-test-{stamp}.md"))),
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
        let ble_report = ble_suite::run_ble_tests(None, None, 40).await?;
        ble_report.print_table();
        ble_report.write_outputs(
            Some(&opts.report_dir.join(format!("ble-test-{stamp}.json"))),
            Some(&opts.report_dir.join(format!("ble-test-{stamp}.md"))),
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
        let args = build_espflash_args(Path::new("release"), Some("/dev/cu.usbmodem1101"));
        assert_eq!(
            args,
            vec![
                "flash",
                "--chip",
                "esp32c3",
                "--flash-size",
                "4mb",
                "--bootloader",
                "release/bootloader.bin",
                "--partition-table",
                "release/partitions.csv",
                "--erase-parts",
                "otadata",
                "--port",
                "/dev/cu.usbmodem1101",
                "release/firmware.elf"
            ]
        );
    }
}
