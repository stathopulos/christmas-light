//! Audit a supplied firmware bundle before writing it to a physical board and testing USB and BLE.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use jiff::Timestamp;
use serialport::{SerialPortInfo, SerialPortType};

use crate::{ble_suite, build_id, elf_audit, usb_suite};

/// Espressif Systems USB Vendor ID.
pub const ESPRESSIF_USB_VID: u16 = 0x303A;
/// ESP32-C3 native USB Serial/JTAG Product ID.
pub const ESP32C3_USB_JTAG_PID: u16 = 0x1001;

/// Configuration options for `bulb-fw-test flash-and-test`.
#[derive(Debug, Clone)]
pub struct FlashAndTestOptions {
    pub firmware: Option<PathBuf>,
    pub skip_flash: bool,
    pub report_dir: PathBuf,
    pub port: Option<String>,
    pub interactive: bool,
    pub run_ble: bool,
    pub ble_device: Option<String>,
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

/// Select the most likely ESP32-C3 native USB Serial/JTAG serial port from host ports. Several
/// equally likely ones are an error, because flashing overwrites the board.
pub fn select_esp32c3_port(ports: &[SerialPortInfo]) -> Result<Option<String>, String> {
    let kinds: [fn(&SerialPortInfo) -> bool; 3] = [
        // 1. Exact Espressif USB Serial/JTAG VID:PID match
        |p| {
            matches!(
                &p.port_type,
                SerialPortType::UsbPort(u) if u.vid == ESPRESSIF_USB_VID && u.pid == ESP32C3_USB_JTAG_PID
            )
        },
        // 2. Any Espressif USB VID match
        |p| matches!(&p.port_type, SerialPortType::UsbPort(u) if u.vid == ESPRESSIF_USB_VID),
        // 3. Common macOS / Linux CDC-ACM names, unless USB says that it is another device
        |p| {
            !matches!(&p.port_type, SerialPortType::UsbPort(_))
                && (p.port_name.contains("cu.usbmodem") || p.port_name.contains("ttyACM"))
        },
    ];
    for kind in kinds {
        let names: Vec<_> = ports
            .iter()
            // macOS lists every port a second time under this name.
            .filter(|p| !p.port_name.starts_with("/dev/tty.") && kind(p))
            .map(|p| p.port_name.as_str())
            .collect();
        match names[..] {
            [] => {}
            [name] => return Ok(Some(name.to_string())),
            _ => {
                return Err(format!(
                    "several boards are connected. Choose one with --port: {}",
                    names.join(", ")
                ))
            }
        }
    }
    Ok(None)
}

/// Look for a connected board.
pub fn find_port() -> Result<Option<String>, String> {
    select_esp32c3_port(&serialport::available_ports().unwrap_or_default())
}

/// Run the full physical board test flow (ELF audit -> flash -> USB test -> optional BLE test).
pub async fn run_flash_and_test(
    opts: &FlashAndTestOptions,
) -> Result<bool, Box<dyn std::error::Error>> {
    fs::create_dir_all(&opts.report_dir)?;
    let stamp = Timestamp::now().strftime("%Y%m%dT%H%M%SZ").to_string();

    let firmware = opts.firmware.as_deref();
    let expected_build = match firmware {
        Some(dir) if !opts.skip_flash => Some(build_id::for_flash(dir)?),
        Some(dir) => Some(build_id::of_bundle(dir)?),
        None => None,
    };
    // Flash and test the same board.
    let port = match &opts.port {
        Some(p) => Some(p.clone()),
        None => find_port()?,
    };
    if port.is_none() && expected_build.is_some() {
        return Err("no ESP32-C3 found on USB. Run `bulb-fw-test ports` and pass --port".into());
    }

    if let Some(firmware) = firmware.filter(|_| !opts.skip_flash) {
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
        let flash_args = build_espflash_args(firmware, port.as_deref());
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

    if let Some(port_name) = port {
        println!("==> Running USB Serial/JTAG board tests on {port_name}...");
        let usb_report = usb_suite::run_usb_tests(
            &port_name,
            115_200,
            opts.interactive,
            expected_build.as_deref(),
        )?;
        usb_report.print_table();
        usb_report.write_outputs(
            Some(&opts.report_dir.join(format!("usb-test-{stamp}.json"))),
            Some(&opts.report_dir.join(format!("usb-test-{stamp}.md"))),
        )?;
        // A failed USB test can leave a hardware override active. Stop before BLE changes the light.
        if !ready_for_ble(Some(&usb_report), expected_build.as_deref()) {
            return Ok(false);
        }
    } else {
        println!(
            "warn: no ESP32-C3 USB Serial/JTAG port auto-detected; run `bulb-fw-test ports` and `bulb-fw-test usb --port <PORT>`"
        );
        return Ok(false);
    }

    if opts.run_ble {
        // Bluetooth cannot verify the USB board or its build ID.
        let ble_report = if let Some(id) = opts.ble_device.as_deref() {
            println!("==> Running live BLE GATT tests on device ID {id}...");
            ble_suite::run_ble_tests_by_id(id, 40).await?
        } else {
            println!(
                "==> Running live BLE GATT tests on the bulb with the strongest signal. Keep others off..."
            );
            ble_suite::run_ble_tests(None, None, 40).await?
        };
        ble_report.print_table();
        ble_report.write_outputs(
            Some(&opts.report_dir.join(format!("ble-test-{stamp}.json"))),
            Some(&opts.report_dir.join(format!("ble-test-{stamp}.md"))),
        )?;
        return Ok(ble_report.passed);
    }

    Ok(true)
}

fn ready_for_ble(report: Option<&crate::report::TestReport>, expected_build: Option<&str>) -> bool {
    let Some(report) = report else {
        return false;
    };
    report.passed
        && report.identity_verified
        && (expected_build.is_none() || report.build_id.as_deref() == expected_build)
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
            usb_port(
                "/dev/tty.usbmodem202",
                ESPRESSIF_USB_VID,
                ESP32C3_USB_JTAG_PID,
            ),
        ];
        assert_eq!(
            select_esp32c3_port(&ports),
            Ok(Some("/dev/cu.usbmodem202".into()))
        );
        assert_eq!(select_esp32c3_port(&ports[..1]), Ok(None));
    }

    #[test]
    fn never_picks_one_of_two_boards() {
        let ports = ["/dev/ttyACM0", "/dev/ttyACM1"]
            .map(|name| usb_port(name, ESPRESSIF_USB_VID, ESP32C3_USB_JTAG_PID));
        let err = select_esp32c3_port(&ports).unwrap_err();
        assert!(err.contains("/dev/ttyACM0, /dev/ttyACM1"));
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
        assert_eq!(select_esp32c3_port(&ports), Ok(Some("/dev/ttyACM0".into())));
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

    #[test]
    fn ble_requires_a_passing_usb_report_and_verified_identity() {
        let id = "a".repeat(64);
        assert!(!ready_for_ble(None, Some(&id)));
        assert!(!ready_for_ble(None, None));

        let unverified = crate::report::TestReport::from_cases("usb", "/dev/tty", vec![])
            .with_build_id(Some(id.clone()));
        assert!(!ready_for_ble(Some(&unverified), Some(&id)));
        assert!(!ready_for_ble(Some(&unverified), None));

        let verified = unverified.with_identity_verified(true);
        assert!(ready_for_ble(Some(&verified), Some(&id)));
        assert!(ready_for_ble(Some(&verified), None));
        let failed = crate::report::TestReport {
            passed: false,
            ..verified.clone()
        };
        assert!(!ready_for_ble(Some(&failed), Some(&id)));
        assert!(!ready_for_ble(Some(&verified), Some(&"b".repeat(64))));
    }
}
