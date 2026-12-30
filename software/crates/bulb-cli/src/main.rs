//! `bulb` — CLI, line-oriented REPL, ANSI terminal visualizer, and local Virtual Bulb Hub
//! for the Rechargeable RGB Christmas Bulb.

mod owner;
mod sim_server;
mod update;
mod watch;

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
#[cfg(feature = "ble")]
use std::time::Duration;

use bulb_client::{
    list_sim_devices, list_ws_devices, BulbController, BulbDeviceInfo, BulbError, BulbTransport,
    SimTransport, WsSimTransport,
};
#[cfg(feature = "ble")]
use bulb_client::{scan_ble, BtleplugTransport};
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::json;

use crate::watch::WatchOptions;

#[cfg(feature = "ble")]
const BLE_HINT_AFTER: Duration = Duration::from_secs(4);
#[cfg(feature = "ble")]
fn ble_hint(flag: &str, timeout: Duration) -> String {
    let mut hint = String::new();
    if timeout.as_secs() < 40 {
        hint.push_str(&format!("Try {flag} 40 for the default 35-second cycle. "));
    }
    if timeout.as_secs() < 320 {
        hint.push_str(&format!("For 5-minute sleep, use {flag} 320. "));
    }
    if timeout.as_secs() < 620 {
        hint.push_str(&format!("For 10-minute sleep, use {flag} 620. "));
    }
    hint.push_str(
        "With Bluetooth wake off, a sleeping bulb won't appear. Press SW1 briefly if button wake is enabled, \
         or send 'wake' over the USB console when the port appears (up to about 10 minutes).",
    );
    hint
}

/// Selectable transport backend for the `bulb` CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum TransportArg {
    Sim,
    #[cfg(feature = "ble")]
    Ble,
    Ws,
}

#[derive(Debug, Parser)]
#[command(
    name = "bulb",
    version,
    about = "Control, simulate, and visualize Rechargeable RGB Christmas Bulbs"
)]
struct Cli {
    /// How to connect for control commands (defaults to sim). Omit for USB.
    #[arg(long, global = true, value_enum)]
    transport: Option<TransportArg>,

    /// Target bulb name or device ID (defaults to "Porch Left" in sim mode).
    #[arg(long, global = true)]
    device: Option<String>,

    /// Path to multi-bulb simulator state JSON (defaults to ~/.christmas-bulb-sim.json; use "none" for in-memory).
    #[arg(long, global = true)]
    state_file: Option<String>,

    /// WebSocket hub URL for `--transport ws`.
    #[arg(long, global = true, default_value = "ws://127.0.0.1:9753/ws")]
    ws_url: String,

    /// Seconds per BLE scan and separately for connection setup (default 40, update 5).
    /// The devices command scans for the full timeout (default 4). Allow 40 for an idle switched-off
    /// bulb or default sleep (5 seconds awake after 30 asleep). For 5-minute or 10-minute sleep
    /// intervals use --ble-timeout 320 or 620. With Bluetooth wake off, briefly press SW1
    /// if button wake is enabled or send 'wake' over the USB console.
    #[cfg(feature = "ble")]
    #[arg(long, global = true)]
    ble_timeout: Option<u64>,

    /// Emit structured JSON on stdout (NDJSON in `repl` and `watch`).
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Execute any `bulb_core::text_cmd` command directly.
    Cmd {
        #[arg(required = true)]
        args: Vec<String>,
    },

    /// List bulbs on the selected transport.
    #[command(visible_alias = "scan")]
    Devices {
        /// BLE scan timeout in seconds, overriding --ble-timeout.
        #[cfg(feature = "ble")]
        #[arg(long)]
        timeout: Option<u64>,
    },

    /// Interactive or piped line-oriented text REPL (NDJSON when combined with `--json`).
    Repl,

    /// Live animated terminal preview of the glowing bulb and 3x3 LED board.
    Watch {
        /// Plain ASCII-only output with zero ANSI escape sequences.
        #[arg(long)]
        plain: bool,

        /// Render a fixed number of frames and exit cleanly (for deterministic tests/scripts).
        #[arg(long)]
        frames: Option<usize>,

        /// Time step per frame in milliseconds (~67ms = 15fps).
        #[arg(long, default_value_t = 67)]
        step_ms: u64,
    },

    /// Start an in-memory Virtual Bulb Hub (WebSocket `/ws` + CORS HTTP `/api/*`).
    /// Hub edits disappear on exit. Omit --device, --transport and --state-file.
    SimServer {
        /// Host address to bind.
        #[arg(long, default_value = "127.0.0.1")]
        host: String,

        /// TCP port to listen on.
        #[arg(long, default_value_t = 9753)]
        port: u16,
    },

    /// Decide who can update a bulb over Bluetooth. Needs the bulb on a USB cable.
    Owner {
        #[command(subcommand)]
        command: owner::OwnerCommand,
        /// Serial port of the bulb, if more than one board is connected.
        #[arg(long, global = true)]
        port: Option<String>,
    },

    /// Read recovery status and the last crash over Bluetooth.
    Crash {
        /// Compare with the token from this bulb's previous crash report.
        #[arg(long)]
        since: Option<String>,
    },

    /// Install firmware on a bulb that you own, with `--transport ble` or over USB.
    Update {
        #[command(flatten)]
        args: update::UpdateArgs,
        /// Send the update over USB, to try it without Bluetooth.
        #[arg(long)]
        usb: bool,
        /// Serial port of the bulb. Implies `--usb`.
        #[arg(long)]
        port: Option<String>,
    },

    // --- Convenient top-level text command aliases ---
    /// Show current bulb state & battery telemetry.
    Status,
    /// Turn the bulb ON.
    On,
    /// Turn the bulb OFF.
    Off,
    /// Toggle bulb power.
    Toggle,
    /// Set brightness (`0-100%` or `0-255`).
    Brightness { args: Vec<String> },
    /// Set solid RGBW color (`#hex`, `r g b [w]`, `hsv H S V [W]`, `kelvin K`, or palette name).
    #[command(after_help = "\
Color formats:
  #rrggbb / #rrggbbww    Literal RGB / RGBW hex channels
  r g b [w]              Literal RGBW channel values (0-255)
  hsv H S V [W]          Bulb-calibrated HSV (H=0-359, S/V/W=0-255)
  kelvin K / 2700k       Color temperature (1800-6500K)
  <name>                 Shared palette swatch or alias:
                         candlelight, white, frost, red, orange, gold, green, mint,
                         ice, indigo, magenta, pink, blush, peach, butter, seafoam,
                         sky, lavender (aliases: warm, cool, candle, w, amber, yellow,
                         pine, cyan, blue, purple, black, off)

Examples:
  bulb color hsv 30 255 255 40
  bulb color lavender
  bulb color 255 128 0 12")]
    Color { args: Vec<String> },
    /// Activate a built-in pattern (`pattern fire speed=160 primary=peach secondary=sky`).
    #[command(after_help = "\
Options:
  speed=<0-255>          Animation speed
  intensity=<0-255>      Effect depth / spread
  primary=<color>        Primary color (palette name, pastel, #hex, or kelvin)
  secondary=<color>      Secondary color (palette name, pastel, #hex, or kelvin)

Examples:
  bulb pattern fire speed=160 intensity=220
  bulb pattern breathe primary=peach secondary=sky")]
    Pattern { args: Vec<String> },
    /// Configure custom sequence (with optional `color@ms` stop overrides) or 3x3 painted pattern.
    #[command(after_help = "\
Subcommands:
  sequence <snap|fade|ripple|sparkle> <ms> <c1[@ms]> [c2[@ms]..8] [speed=N]
  paint <static|breathe|shimmer|rotate> [speed=N] <all:C|x,y:C|idx:C ...>

Examples:
  bulb custom sequence fade 1200 red@400 blush lavender@2500 speed=160
  bulb custom paint static all:seafoam 1,1:butter")]
    Custom { args: Vec<String> },
    /// Configure sleep timer, fade-out, daily schedule, low-battery cutoff, or wake options.
    Sleep { args: Vec<String> },
    /// Wake the bulb from sleep.
    Wake,
    /// Save or load a favorite preset slot (`preset save 1` / `preset load 2`).
    Preset { args: Vec<String> },
    /// List stored preset slots.
    Presets,
    /// List available built-in patterns.
    Patterns,
    /// Flash the bulb to locate it physically.
    Identify,
    /// Rename the bulb.
    Name { args: Vec<String> },
    /// Inspect the live 3x3 SK6812RGBW LED grid values and current draw.
    Frame,
    /// Inspect the exact binary BLE GATT hex packet for a command without sending it.
    Ble { args: Vec<String> },
    /// Simulator-only controls (`sim tick 30s`, `sim battery 3250`, `sim charge on`, `sim button`).
    Sim { args: Vec<String> },
    /// Set maximum LED rail current cap in mA (`50-370`).
    Powerlimit { args: Vec<String> },
    /// Configure Li-ion battery capacity in mAh (`500-30000`).
    Batterycap { args: Vec<String> },
    /// Set the bulb's local wall clock (`HH:MM` or `sync`).
    Clock { args: Vec<String> },
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let json_mode = cli.json;

    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if json_mode {
                let payload = json!({
                    "ok": false,
                    "error": err.to_string(),
                });
                println!("{payload}");
            } else {
                eprintln!("error: {err}");
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(feature = "ble")]
impl Cli {
    fn ble_timeout(&self) -> Duration {
        let seconds = match self.command {
            Commands::Devices { timeout } => timeout.or(self.ble_timeout).unwrap_or(4),
            Commands::Update { .. } => self.ble_timeout.unwrap_or(5),
            _ => self.ble_timeout.unwrap_or(40),
        };
        Duration::from_secs(seconds)
    }
}

#[cfg(feature = "ble")]
async fn connect_ble(
    device: Option<&str>,
    timeout: Duration,
    show_hint: bool,
) -> Result<BtleplugTransport, BulbError> {
    let mut connecting = std::pin::pin!(bulb_client::connect_ble(device, timeout));
    let result = tokio::select! {
        result = &mut connecting => result,
        () = tokio::time::sleep(BLE_HINT_AFTER), if show_hint => {
            eprintln!("Still looking. By default, a dark bulb can take 35 seconds to appear.");
            connecting.await
        }
    };
    if let Some(hint) = connection_hint(result.as_ref().err(), timeout, show_hint) {
        eprintln!("{hint}");
    }
    result
}

#[cfg(feature = "ble")]
fn connection_hint(
    error: Option<&BulbError>,
    timeout: Duration,
    show_hint: bool,
) -> Option<String> {
    if show_hint
        && matches!(
            error,
            Some(BulbError::DeviceNotFound(_) | BulbError::BleSetupTimeout)
        )
    {
        Some(ble_hint("--ble-timeout", timeout))
    } else {
        None
    }
}

async fn run(cli: Cli) -> Result<(), BulbError> {
    match &cli.command {
        Commands::SimServer { host, port } => {
            if cli.device.is_some()
                || cli.transport.is_some()
                || cli
                    .state_file
                    .as_deref()
                    .is_some_and(|path| resolve_state_file(Some(path)).is_some())
            {
                return Err(BulbError::Command(
                    "sim-server runs in memory. Omit --state-file, --device and --transport".into(),
                ));
            }
            return sim_server::run_sim_server(host, *port, cli.json).await;
        }
        Commands::Devices { .. } => {
            let devices = match cli.transport.unwrap_or(TransportArg::Sim) {
                TransportArg::Sim => {
                    let path = resolve_state_file(cli.state_file.as_deref());
                    list_sim_devices(path.as_deref())?
                }
                #[cfg(feature = "ble")]
                TransportArg::Ble => scan_ble(cli.ble_timeout()).await?,
                TransportArg::Ws => list_ws_devices(&cli.ws_url).await?,
            };
            print_devices(&devices, cli.json)?;
            #[cfg(feature = "ble")]
            if cli.transport == Some(TransportArg::Ble) && devices.is_empty() && !cli.json {
                println!("{}", ble_hint("--timeout", cli.ble_timeout()));
            }
            return Ok(());
        }
        Commands::Repl => {
            let controller = connect_controller(&cli, true).await?;
            let res = tokio::select! {
                biased;
                Ok(()) = tokio::signal::ctrl_c() => {
                    if !cli.json && io::stdin().is_terminal() {
                        let _ = writeln!(io::stdout());
                    }
                    Ok(())
                }
                res = run_repl(&controller, cli.json) => res,
            };
            let _ = controller.disconnect().await;
            return res;
        }
        Commands::Watch {
            plain,
            frames,
            step_ms,
        } => {
            let controller = connect_controller(&cli, false).await?;
            let res = watch::run_watch(
                &controller,
                WatchOptions {
                    plain: *plain,
                    json: cli.json,
                    frames: *frames,
                    step_ms: *step_ms,
                },
            )
            .await;
            let _ = controller.disconnect().await;
            return res;
        }
        Commands::Owner { command, port } => {
            require_usb_target(&cli)?;
            print_done(&owner::run(command, port.as_deref())?, cli.json);
            return Ok(());
        }
        Commands::Crash { since } => {
            #[cfg(feature = "ble")]
            if cli.transport == Some(TransportArg::Ble) {
                let bulb = connect_ble(cli.device.as_deref(), cli.ble_timeout(), !cli.json).await?;
                let status = bulb.diagnostics().await;
                let _ = BulbTransport::disconnect(&bulb).await;
                let status = status?.ok_or_else(|| {
                    BulbError::Ble("this bulb does not expose crash diagnostics".into())
                })?;
                println!("{}", crash_output(&status, since.as_deref(), cli.json));
                return Ok(());
            }
            let _ = since;
            return Err(BulbError::Command(
                "crash requires --transport ble and a Bluetooth-enabled build".into(),
            ));
        }
        Commands::Update { args, usb, port } => {
            let target = match cli.transport {
                _ if *usb || port.is_some() => {
                    require_usb_target(&cli)?;
                    update::Target::Usb(port.clone())
                }
                #[cfg(feature = "ble")]
                Some(TransportArg::Ble) => update::Target::Bluetooth {
                    device: cli.device.clone(),
                    timeout: cli.ble_timeout(),
                    show_hint: !cli.json,
                },
                _ => {
                    return Err(BulbError::Command(
                        "only a real bulb takes updates. Add --transport ble or --usb".into(),
                    ))
                }
            };
            print_done(&update::run(args, target).await?, cli.json);
            return Ok(());
        }
        _ => {}
    }

    let line = command_to_text_line(&cli.command)
        .ok_or_else(|| BulbError::Command("no text command specified".into()))?;
    let controller = connect_controller(&cli, false).await?;
    let exec_res = controller.exec_text(&line).await;
    let _ = controller.disconnect().await;
    let result = exec_res?;

    if !result.ok {
        return Err(BulbError::Command(result.message));
    }

    if cli.json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        println!("{}", result.message);
    }
    Ok(())
}

fn require_usb_target(cli: &Cli) -> Result<(), BulbError> {
    if cli.device.is_some() || cli.transport.is_some() {
        return Err(BulbError::Command(
            "choose the USB bulb with --port, without --device or --transport".into(),
        ));
    }
    Ok(())
}

fn print_done(message: &str, json_mode: bool) {
    if json_mode {
        println!("{}", json!({ "ok": true, "message": message }));
    } else {
        println!("{message}");
    }
}

async fn connect_controller(cli: &Cli, sync_clock: bool) -> Result<BulbController, BulbError> {
    let transport: Box<dyn BulbTransport> = match cli.transport.unwrap_or(TransportArg::Sim) {
        TransportArg::Sim => {
            let path = resolve_state_file(cli.state_file.as_deref());
            Box::new(SimTransport::open(path, cli.device.as_deref())?)
        }
        #[cfg(feature = "ble")]
        TransportArg::Ble => {
            Box::new(connect_ble(cli.device.as_deref(), cli.ble_timeout(), !cli.json).await?)
        }
        TransportArg::Ws => {
            let t = WsSimTransport::connect(&cli.ws_url, cli.device.as_deref()).await?;
            Box::new(t)
        }
    };
    if sync_clock {
        BulbController::connect(transport).await
    } else {
        Ok(BulbController::from_transport(transport))
    }
}

fn resolve_state_file(flag: Option<&str>) -> Option<PathBuf> {
    match flag {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
                None
            } else if let Some(rest) = trimmed.strip_prefix("~/") {
                if let Some(home) = std::env::home_dir() {
                    Some(home.join(rest))
                } else {
                    Some(PathBuf::from(trimmed))
                }
            } else {
                Some(PathBuf::from(trimmed))
            }
        }
        None => Some(
            std::env::home_dir()
                .unwrap_or_default()
                .join(".christmas-bulb-sim.json"),
        ),
    }
}

fn join_subcmd(head: &str, args: &[String]) -> String {
    if args.is_empty() {
        head.to_string()
    } else {
        format!("{head} {}", args.join(" "))
    }
}

fn command_to_text_line(cmd: &Commands) -> Option<String> {
    Some(match cmd {
        Commands::Cmd { args } => args.join(" "),
        Commands::Status => "status".to_string(),
        Commands::On => "on".to_string(),
        Commands::Off => "off".to_string(),
        Commands::Toggle => "toggle".to_string(),
        Commands::Brightness { args } => join_subcmd("brightness", args),
        Commands::Color { args } => join_subcmd("color", args),
        Commands::Pattern { args } => join_subcmd("pattern", args),
        Commands::Custom { args } => join_subcmd("custom", args),
        Commands::Sleep { args } => join_subcmd("sleep", args),
        Commands::Wake => "wake".to_string(),
        Commands::Preset { args } => join_subcmd("preset", args),
        Commands::Presets => "presets".to_string(),
        Commands::Patterns => "patterns".to_string(),
        Commands::Identify => "identify".to_string(),
        Commands::Name { args } => join_subcmd("name", args),
        Commands::Frame => "frame".to_string(),
        Commands::Ble { args } => join_subcmd("ble", args),
        Commands::Sim { args } => join_subcmd("sim", args),
        Commands::Powerlimit { args } => join_subcmd("powerlimit", args),
        Commands::Batterycap { args } => join_subcmd("batterycap", args),
        Commands::Clock { args } => join_subcmd("clock", args),
        Commands::Devices { .. }
        | Commands::Repl
        | Commands::Watch { .. }
        | Commands::Owner { .. }
        | Commands::Crash { .. }
        | Commands::Update { .. }
        | Commands::SimServer { .. } => return None,
    })
}

fn print_devices(devices: &[BulbDeviceInfo], json_mode: bool) -> Result<(), BulbError> {
    if json_mode {
        println!("{}", serde_json::to_string_pretty(devices)?);
        return Ok(());
    }
    if devices.is_empty() {
        println!("No Christmas Bulbs found.");
        return Ok(());
    }
    let id_width = devices
        .iter()
        .map(|d| d.id.len())
        .max()
        .unwrap_or(0)
        .max(12);
    let name_width = devices
        .iter()
        .map(|d| d.name.chars().count())
        .max()
        .unwrap_or(0)
        .max(24);
    println!(
        "{:<id_width$} {:<name_width$} {:<8} RSSI",
        "ID", "NAME", "KIND"
    );
    for d in devices {
        let rssi = d
            .rssi
            .map(|r| format!("{r} dBm"))
            .unwrap_or_else(|| "-".to_string());
        println!(
            "{:<id_width$} {:<name_width$} {:<8} {rssi}",
            d.id, d.name, d.kind
        );
    }
    Ok(())
}

async fn run_repl(controller: &BulbController, json_mode: bool) -> Result<(), BulbError> {
    let is_tty = io::stdin().is_terminal();
    let interactive = is_tty && !json_mode;

    if interactive {
        let info = controller.info();
        println!(
            "Christmas Bulb REPL — connected to \"{}\" ({}, id={})",
            info.name, info.kind, info.id
        );
        println!("Type 'help' for commands, 'quit' or Ctrl-D to exit.");
    }

    // Tokio's stdin read blocks runtime shutdown on Ctrl-C until another line arrives.
    let (tx, mut lines) = tokio::sync::mpsc::channel(1);
    std::thread::spawn(move || {
        for line in io::stdin().lines() {
            if tx.blocking_send(line).is_err() {
                break;
            }
        }
    });

    loop {
        if interactive {
            let name = controller.info().name;
            let mut stdout = io::stdout();
            write!(stdout, "bulb[{name}]> ")?;
            stdout.flush()?;
        }

        let Some(raw_line) = lines.recv().await.transpose()? else {
            if interactive {
                println!();
            }
            break;
        };

        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "quit" | "exit" | ":q"
        ) {
            break;
        }

        match controller.exec_text(trimmed).await {
            Ok(result) => {
                if json_mode {
                    println!("{}", serde_json::to_string(&result)?);
                } else if result.ok {
                    println!("{}", result.message);
                } else {
                    eprintln!("error: {}", result.message);
                }
            }
            Err(err) => {
                if json_mode {
                    let payload = json!({
                        "ok": false,
                        "error": err.to_string(),
                        "line": trimmed,
                    });
                    println!("{payload}");
                } else {
                    eprintln!("error: {err}");
                }
            }
        }
    }

    Ok(())
}

#[cfg(feature = "ble")]
fn crash_output(
    status: &bulb_core::diagnostics::Diagnostics,
    since: Option<&str>,
    json_mode: bool,
) -> String {
    let token = status.token();
    let new = token.is_some() && token.as_deref() != since;
    let record = status.crash.as_ref().map(ToString::to_string);
    if json_mode {
        return json!({"recovery":status.recovery,"new":new,"token":token,"record":record})
            .to_string();
    }
    let mode = if status.recovery {
        "Recovery active. Changes are temporary. Restart to retry saved settings."
    } else {
        "Recovery inactive."
    };
    match (token, record) {
        (Some(token), Some(record)) => format!("{mode}\nnew={new} token={token}\n{record}"),
        _ => format!("{mode}\ncrash=none"),
    }
}

#[cfg(all(test, feature = "ble"))]
#[test]
fn crash_comparison_ignores_recovery_and_keeps_the_copyable_record() {
    use bulb_core::diagnostics::Diagnostics;
    let mut bytes = [0; 53];
    bytes[..5].copy_from_slice(&[1, 1, 3, 4, 42]);
    let mut status = Diagnostics::decode(&bytes).unwrap();
    let first: serde_json::Value =
        serde_json::from_str(&crash_output(&status, None, true)).unwrap();
    assert_eq!(first["new"], true);
    assert_eq!(first["recovery"], true);
    status.recovery = false;
    let next = crash_output(&status, first["token"].as_str(), false);
    assert!(next.contains("new=false"));
    assert!(next.ends_with(
        "crash=hang uptime_ms=0 in_a_row=4 build_id=none\nCRASH text withheld\nCRASH pc"
    ));
    status.crash = None;
    assert!(crash_output(&status, None, false).ends_with("crash=none"));
}

#[cfg(all(test, feature = "ble"))]
#[test]
fn ble_timeouts_follow_the_command_and_scan_override() {
    for (args, seconds) in [
        ("devices", 4),
        ("status", 40),
        ("crash", 40),
        ("update app.bin", 5),
        ("--ble-timeout 320 devices", 320),
        ("devices --timeout 620 --ble-timeout 40", 620),
        ("scan --timeout 0", 0),
        ("status --ble-timeout 320", 320),
        ("--ble-timeout 620 update app.bin", 620),
    ] {
        let cli = Cli::parse_from(
            ["bulb", "--transport", "ble"]
                .into_iter()
                .chain(args.split_whitespace()),
        );
        assert_eq!(cli.ble_timeout(), Duration::from_secs(seconds), "{args}");
    }
}

#[cfg(all(test, feature = "ble"))]
#[test]
fn discovery_advice_uses_the_applicable_flag_and_covers_disabled_wake() {
    for flag in ["--timeout", "--ble-timeout"] {
        let hint = ble_hint(flag, Duration::from_secs(4));
        for seconds in [40, 320, 620] {
            assert!(hint.contains(&format!("{flag} {seconds}")));
        }
        let medium = ble_hint(flag, Duration::from_secs(320));
        assert!(!medium.contains(&format!("{flag} 40")));
        assert!(!medium.contains(&format!("{flag} 320")));
        assert!(medium.contains(&format!("{flag} 620")));
        let long = ble_hint(flag, Duration::from_secs(620));
        assert!(!long.contains(flag));
        assert!(long.contains("if button wake is enabled"));
        assert!(hint.contains("USB console"));
    }
}

#[cfg(feature = "ble")]
#[test]
fn wake_advice_is_limited_to_initial_ble_discovery_and_setup_timeouts() {
    let timeout = Duration::from_secs(5);
    for error in [
        BulbError::DeviceNotFound("Porch".into()),
        BulbError::BleSetupTimeout,
    ] {
        let hint = connection_hint(Some(&error), timeout, true).unwrap();
        assert!(hint.contains("--ble-timeout 40"));
        assert!(hint.contains("SW1"));
        // JSON output and post-update reconnects suppress both hints.
        assert!(connection_hint(Some(&error), timeout, false).is_none());
    }
    assert_eq!(
        BulbError::BleSetupTimeout.to_string(),
        "BLE error: BLE connection setup timed out"
    );
    for error in [
        BulbError::Ble("BLE connect failed: permission denied".into()),
        BulbError::Ble("GATT service discovery failed: BLE connection setup timed out".into()),
        BulbError::Ble("GATT command write timed out".into()),
        BulbError::Ble("GATT update write timed out".into()),
        BulbError::WebSocket("timed out connecting".into()),
    ] {
        assert!(connection_hint(Some(&error), timeout, true).is_none());
    }
    assert!(connection_hint(None, timeout, true).is_none());
}
