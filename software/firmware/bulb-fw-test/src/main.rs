//! `bulb-fw-test` — Firmware test runner for simulator, QEMU, USB, and BLE checks.

mod bench_suite;
mod ble_suite;
mod build_id;
mod crash_report;
mod crash_suite;
mod elf_audit;
mod flash_and_test;
mod perf_check;
mod production_boot;
mod qemu_suite;
mod reboot_suite;
mod report;
mod sleep_discovery;
mod sleep_drift;
mod update_suite;
mod usb_suite;
mod verify;
mod virtual_suite;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "bulb-fw-test",
    version,
    about = "Simulator, QEMU, USB, and BLE test runner for the ESP32-C3 Christmas bulb"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[test]
fn require_explicit_images_for_verification_and_flashing() {
    assert!(Cli::try_parse_from(["fw", "verify", "release"]).is_err());
    assert!(Cli::try_parse_from(["fw", "verify", "release", "--qemu-image", "uart.bin"]).is_ok());
    assert!(Cli::try_parse_from(["fw", "flash-and-test"]).is_err());
    assert!(Cli::try_parse_from(["fw", "flash-and-test", "release"]).is_ok());
    assert!(Cli::try_parse_from(["fw", "flash-and-test", "--skip-flash"]).is_ok());
    assert!(Cli::try_parse_from(["fw", "flash-and-test", "release", "--skip-flash"]).is_ok());
}

fn parse_ble_id(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("provide a nonempty BLE device ID".into());
    }
    Ok(value.to_owned())
}

#[test]
fn flash_ble_device_requires_ble_and_a_nonempty_id() {
    let parse = |args: &[&str]| {
        Cli::try_parse_from(
            ["fw", "flash-and-test", "release"]
                .into_iter()
                .chain(args.iter().copied()),
        )
    };
    assert!(parse(&["--ble-device", "AB-12"]).is_err());
    assert!(parse(&["--ble", "--ble-device", "  "]).is_err());
    assert!(matches!(
        parse(&["--ble"]).unwrap().command,
        Commands::FlashAndTest {
            ble: true,
            ble_device: None,
            ..
        }
    ));
    assert!(
        matches!(parse(&["--ble", "--ble-device", " AB-12  "]).unwrap().command, Commands::FlashAndTest { ble: true, ble_device: Some(id), .. } if id == "AB-12")
    );
}

#[test]
fn exact_ble_id_cannot_be_mixed_with_a_filter_or_simulator() {
    let parse = |extra: &[&str]| {
        Cli::try_parse_from(
            ["fw", "ble", "--ble-device", " ab-12 "]
                .into_iter()
                .chain(extra.iter().copied()),
        )
    };
    assert!(
        matches!(parse(&[]).unwrap().command, Commands::Ble { ble_device: Some(id), .. } if id == "ab-12")
    );
    assert!(parse(&["--device", "Lamp"]).is_err());
    assert!(parse(&["--ws-url", "ws://localhost"]).is_err());
    assert!(Cli::try_parse_from(["fw", "ble", "--ble-device", " "]).is_err());
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Audit and boot a production bundle, run the simulator and exercise the UART image.
    Verify {
        /// Directory from `nix build .#firmware` or the extracted CI download.
        firmware: PathBuf,
        /// Merged image built with the QEMU feature, for the UART runtime tests.
        #[arg(long)]
        qemu_image: PathBuf,
        /// Espressif QEMU executable (also accepts ESP_QEMU_BIN or PATH).
        #[arg(long)]
        qemu_bin: Option<PathBuf>,
        /// Destination for JSON and Markdown reports.
        #[arg(long, default_value = "test-reports")]
        report_dir: PathBuf,
    },

    /// Compare instruction counts, memory and image size with the recorded benchmarks.
    Bench {
        /// Merged image built with the QEMU feature. Built from this checkout by default.
        #[arg(long)]
        qemu_image: Option<PathBuf>,
        /// Production bundle to measure as well. Without it, image size is skipped.
        #[arg(long)]
        firmware: Option<PathBuf>,
        /// Espressif QEMU executable (also accepts ESP_QEMU_BIN or PATH).
        #[arg(long)]
        qemu_bin: Option<PathBuf>,
        /// Destination for the reports and new measurements.
        #[arg(long, default_value = "test-reports")]
        report_dir: PathBuf,
    },

    /// Audit and flash an existing firmware bundle, then test a physical Rev A board.
    FlashAndTest {
        /// Directory containing firmware.elf, bootloader.bin and partitions.csv. The board must report
        /// its build ID.
        #[arg(required_unless_present = "skip_flash")]
        firmware: Option<PathBuf>,
        /// Destination for JSON and Markdown reports.
        #[arg(long, default_value = "test-reports")]
        report_dir: PathBuf,
        /// Optional explicit serial port path (auto-detects Espressif VID 0x303A if omitted).
        #[arg(long)]
        port: Option<String>,
        /// Test the installed firmware instead of flashing. The tests still save settings.
        #[arg(long)]
        skip_flash: bool,
        /// Enable guided interactive prompts for DMM, LED visual, and SW1 checks.
        #[arg(long)]
        interactive: bool,
        /// Run BLE checks after USB. Without --ble-device, keep other bulbs off (strongest signal wins).
        #[arg(long)]
        ble: bool,
        /// Exact ID from `bulb --transport ble devices` (requires --ble). USB identity is independent.
        #[arg(long, requires = "ble", value_name = "ID", value_parser = parse_ble_id)]
        ble_device: Option<String>,
    },

    /// Run the 12-case automated test suite against the simulated Rev A board.
    Virtual {
        /// Optional path to write structured JSON report.
        #[arg(long)]
        json_report: Option<PathBuf>,
        /// Optional path to write Markdown test report.
        #[arg(long)]
        md_report: Option<PathBuf>,
    },

    /// Run automated RV32IMC emulation test in Espressif's open-source QEMU (`-M esp32c3`).
    Qemu {
        /// Path to the 4 MiB merged flash image built with the QEMU feature.
        #[arg(long)]
        merged_bin: PathBuf,
        /// Directory with the production `firmware.elf` and `merged.bin`, to also boot that image.
        #[arg(long)]
        firmware: Option<PathBuf>,
        /// The ELF file that the QEMU image was made from, to also run the crash tests.
        #[arg(long)]
        elf: Option<PathBuf>,
        /// Explicit path to Espressif's `qemu-system-riscv32` binary (or set `ESP_QEMU_BIN`).
        #[arg(long)]
        qemu_bin: Option<PathBuf>,
        #[arg(long)]
        json_report: Option<PathBuf>,
        #[arg(long)]
        md_report: Option<PathBuf>,
    },

    /// Update an emulated ESP32-C3 with good, bad and interrupted images.
    UpdateTest {
        /// Merged image built with the QEMU feature. Built from this checkout by default.
        #[arg(long)]
        qemu_image: Option<PathBuf>,
        /// Espressif QEMU executable (also accepts ESP_QEMU_BIN or PATH).
        #[arg(long)]
        qemu_bin: Option<PathBuf>,
        /// Cut the power at more moments than `verify` does.
        #[arg(long)]
        every_cut: bool,
    },

    /// Time BLE connection and standby reads without syncing the clock or writing commands.
    SleepDiscovery {
        /// Exact BLE peripheral ID from `bulb --transport ble devices`.
        #[arg(long)]
        device: String,
        /// Deadline through both reads, in seconds.
        #[arg(long, default_value_t = 40, value_parser = clap::value_parser!(u32).range(1..))]
        timeout: u32,
    },

    /// Estimate clock drift on an already sleeping, clock-synced Rev A bulb over USB.
    SleepDrift {
        /// Stable serial path that will reappear after light sleep.
        #[arg(long)]
        port: String,
        /// Time to ignore USB, in seconds (10 seconds to 12 hours).
        #[arg(long, default_value_t = 10800, value_parser = clap::value_parser!(u64).range(10..=43200))]
        seconds: u64,
        /// Fail if heap_used grows while comparing two BLE advertising windows.
        #[arg(long)]
        check_heap: bool,
    },

    /// Run live USB Serial/JTAG tests against a physical Rev A board.
    Usb {
        /// Serial port device path (e.g., /dev/cu.usbmodem1101 or /dev/ttyACM0).
        #[arg(long)]
        port: String,
        /// Baud rate (ESP32-C3 USB Serial/JTAG ignores baud, defaults to 115200).
        #[arg(long, default_value_t = 115_200)]
        baud: u32,
        /// Directory containing the firmware.elf that the board should run.
        #[arg(long)]
        firmware: Option<PathBuf>,
        /// Enable guided interactive prompts for DMM + LED visual + button checks.
        #[arg(long)]
        interactive: bool,
        #[arg(long)]
        json_report: Option<PathBuf>,
        #[arg(long)]
        md_report: Option<PathBuf>,
    },

    /// Show what last crashed a bulb, with function names from the firmware it was running.
    Crash {
        /// Directory containing the firmware.elf that crashed. Another build is refused.
        firmware: PathBuf,
        /// Serial port of the bulb (auto-detected if omitted).
        #[arg(long)]
        port: Option<String>,
        /// Read saved `hw crash` output from this file instead of a bulb.
        #[arg(long, conflicts_with = "port")]
        log: Option<PathBuf>,
    },

    /// Run automated BLE GATT tests (real BLE or `--ws-url` against virtual firmware).
    Ble {
        /// Match an exact device ID or all or part of a device name.
        #[arg(long)]
        device: Option<String>,
        /// Only test a fresh connection to this exact Bluetooth peripheral ID.
        #[arg(long, conflicts_with_all = ["device", "ws_url"], value_name = "ID", value_parser = parse_ble_id)]
        ble_device: Option<String>,
        /// Optional WebSocket bridge URL (dry-run against `bulb-fw-test sim-server` without BLE hardware).
        #[arg(long)]
        ws_url: Option<String>,
        /// BLE scan timeout in seconds. A bulb that is off or asleep can take 35.
        #[arg(long, default_value_t = 40)]
        timeout: u64,
        #[arg(long)]
        json_report: Option<PathBuf>,
        #[arg(long)]
        md_report: Option<PathBuf>,
    },

    /// Audit a compiled ESP32-C3 RISC-V ELF binary against 4 MiB flash and 400 KiB SRAM budgets.
    ElfAudit {
        /// Path to the compiled `bulb-fw-esp32c3` ELF file.
        elf: PathBuf,
        #[arg(long)]
        json_report: Option<PathBuf>,
        #[arg(long)]
        md_report: Option<PathBuf>,
    },

    /// Start the live simulated Rev A firmware bridge (compatible with `bulb --transport ws`).
    SimServer {
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 9754)]
        port: u16,
    },

    /// List available host USB serial ports.
    Ports,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli).await {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<bool, Box<dyn std::error::Error>> {
    match cli.command {
        Commands::Verify {
            firmware,
            qemu_image,
            qemu_bin,
            report_dir,
        } => verify::run_verify(&firmware, &qemu_image, qemu_bin.as_deref(), &report_dir).await,
        Commands::Bench {
            qemu_image,
            firmware,
            qemu_bin,
            report_dir,
        } => {
            let qemu_image = match qemu_image {
                Some(image) => image,
                None => bench_suite::build_qemu_image()?,
            };
            verify::run_benchmarks(
                firmware.as_deref(),
                &qemu_image,
                qemu_bin.as_deref(),
                &report_dir,
            )
        }
        Commands::FlashAndTest {
            firmware,
            report_dir,
            port,
            skip_flash,
            interactive,
            ble,
            ble_device,
        } => {
            flash_and_test::run_flash_and_test(&flash_and_test::FlashAndTestOptions {
                firmware,
                skip_flash,
                report_dir,
                port,
                interactive,
                run_ble: ble,
                ble_device,
            })
            .await
        }
        Commands::Virtual {
            json_report,
            md_report,
        } => {
            let report = virtual_suite::run_virtual_tests();
            report.print_table();
            report.write_outputs(json_report.as_deref(), md_report.as_deref())?;
            Ok(report.passed)
        }
        Commands::Qemu {
            merged_bin,
            firmware,
            elf,
            qemu_bin,
            json_report,
            md_report,
        } => {
            let bin = qemu_suite::find_esp_qemu(qemu_bin.as_deref())?;
            let report = qemu_suite::run_qemu_tests(&bin, &merged_bin, firmware.as_deref())?;
            report.print_table();
            report.write_outputs(json_report.as_deref(), md_report.as_deref())?;
            let mut passed = report.passed;
            if let Some(elf) = elf {
                let report = crash_suite::run_crash_tests(&bin, &merged_bin, &elf);
                report.print_table();
                passed &= report.passed;
            }
            Ok(passed)
        }
        Commands::UpdateTest {
            qemu_image,
            qemu_bin,
            every_cut,
        } => {
            let bin = qemu_suite::find_esp_qemu(qemu_bin.as_deref())?;
            let image = match qemu_image {
                Some(image) => image,
                None => bench_suite::build_qemu_image()?,
            };
            let report = update_suite::run(&bin, &image, every_cut).await?;
            report.print_table();
            Ok(report.passed)
        }
        Commands::Usb {
            port,
            baud,
            firmware,
            interactive,
            json_report,
            md_report,
        } => {
            let expected = firmware.as_deref().map(build_id::of_bundle).transpose()?;
            let report = usb_suite::run_usb_tests(&port, baud, interactive, expected.as_deref())?;
            report.print_table();
            report.write_outputs(json_report.as_deref(), md_report.as_deref())?;
            Ok(report.passed)
        }
        Commands::Crash {
            firmware,
            port,
            log,
        } => {
            let output = match (log, port) {
                (Some(log), _) => std::fs::read_to_string(log)?,
                (None, Some(port)) => usb_suite::query(&port, "hw crash")?,
                (None, None) => {
                    let port = flash_and_test::find_port()?.ok_or("no bulb found on USB")?;
                    usb_suite::query(&port, "hw crash")?
                }
            };
            crash_report::print(&output, &firmware)?;
            Ok(true)
        }
        Commands::Ble {
            device,
            ble_device,
            ws_url,
            timeout,
            json_report,
            md_report,
        } => {
            let report = if let Some(id) = ble_device {
                ble_suite::run_ble_tests_by_id(&id, timeout).await?
            } else {
                ble_suite::run_ble_tests(device.as_deref(), ws_url.as_deref(), timeout).await?
            };
            report.print_table();
            report.write_outputs(json_report.as_deref(), md_report.as_deref())?;
            Ok(report.passed)
        }
        Commands::ElfAudit {
            elf,
            json_report,
            md_report,
        } => {
            let report = elf_audit::run_elf_audit(&elf)?;
            report.print_table();
            report.write_outputs(json_report.as_deref(), md_report.as_deref())?;
            Ok(report.passed)
        }
        Commands::SimServer { host, port } => {
            bulb_fw_sim::run_firmware_sim_server(&host, port).await?;
            Ok(true)
        }
        Commands::SleepDiscovery { device, timeout } => {
            println!("{}", sleep_discovery::run(&device, timeout).await?);
            Ok(true)
        }
        Commands::SleepDrift {
            port,
            seconds,
            check_heap,
        } => {
            sleep_drift::run(&port, seconds, check_heap)?;
            Ok(true)
        }
        Commands::Ports => {
            usb_suite::list_serial_ports()?;
            Ok(true)
        }
    }
}
