//! `bulb-dvt` — Pre-silicon & Post-silicon Hardware Bringup and DVT Test Runner.

mod ble_suite;
mod elf_audit;
mod report;
mod usb_suite;
mod virtual_suite;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "bulb-dvt",
    version,
    about = "Pre-silicon simulator, bringup, and DVT test runner for the ESP32-C3 Christmas Bulb"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the 12-case automated pre-silicon DVT suite against the Virtual Rev A PCB.
    Virtual {
        /// Optional path to write structured JSON report.
        #[arg(long)]
        json_report: Option<PathBuf>,
        /// Optional path to write Markdown DVT report.
        #[arg(long)]
        md_report: Option<PathBuf>,
    },

    /// Run live USB Serial/JTAG bringup & DVT tests against a physical Rev A board.
    Usb {
        /// Serial port device path (e.g., /dev/cu.usbmodem1101 or /dev/ttyACM0).
        #[arg(long)]
        port: String,
        /// Baud rate (ESP32-C3 USB Serial/JTAG ignores baud, defaults to 115200).
        #[arg(long, default_value_t = 115_200)]
        baud: u32,
        /// Enable guided interactive prompts for DMM + LED visual + button checks.
        #[arg(long)]
        interactive: bool,
        #[arg(long)]
        json_report: Option<PathBuf>,
        #[arg(long)]
        md_report: Option<PathBuf>,
    },

    /// Run automated BLE GATT conformance DVT (real BLE or `--ws-url` against virtual firmware).
    Ble {
        /// Optional BLE device name or ID filter.
        #[arg(long)]
        device: Option<String>,
        /// Optional WebSocket bridge URL (dry-run against `bulb-dvt sim-server` without BLE hardware).
        #[arg(long)]
        ws_url: Option<String>,
        /// BLE scan timeout in seconds.
        #[arg(long, default_value_t = 6)]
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

    /// Start the live physics-simulated Rev A Firmware Bridge (compatible with `bulb --transport ws`).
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
        Commands::Virtual {
            json_report,
            md_report,
        } => {
            let report = virtual_suite::run_virtual_dvt();
            report.print_table();
            report.write_outputs(json_report.as_deref(), md_report.as_deref())?;
            Ok(report.passed)
        }
        Commands::Usb {
            port,
            baud,
            interactive,
            json_report,
            md_report,
        } => {
            let report = usb_suite::run_usb_dvt(&port, baud, interactive)?;
            report.print_table();
            report.write_outputs(json_report.as_deref(), md_report.as_deref())?;
            Ok(report.passed)
        }
        Commands::Ble {
            device,
            ws_url,
            timeout,
            json_report,
            md_report,
        } => {
            let report =
                ble_suite::run_ble_dvt(device.as_deref(), ws_url.as_deref(), timeout).await?;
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
        Commands::Ports => {
            usb_suite::list_serial_ports()?;
            Ok(true)
        }
    }
}
