//! Shared line-oriented text command interface for tight human & AI dev loops.
//!
//! Usable from the USB console, CLI (`bulb` / `bulb repl`), Web BLE (`window.bulbTextCmd` + terminal drawer),
//! and iOS FFI (`bulb_sim_exec_text_cmd`) with identical grammar and structured output.

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::color::{Rgbw, PALETTE_NAMES, PALETTE_SWATCHES};
use crate::hardware::{
    estimate_led_current_ma, index_to_designator, xy_to_index, GRID_HEIGHT, GRID_WIDTH, LED_COUNT,
    MAX_POWER_LIMIT_MA, MIN_POWER_LIMIT_MA,
};
use crate::protocol::{encode_command, Command, MAX_PACKET_LEN};
use crate::sim::VirtualBulb;
use crate::state::{
    BuiltinPattern, BulbName, BulbState, CustomPattern, CustomStop, DeviceTelemetry, LightMode,
    PaintMotion, SleepConfig, TransitionMode, MAX_CUSTOM_STOPS, PRESET_COUNT,
};

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

/// Parsed action from a single text command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextAction {
    Help,
    Status,
    Frame,
    Patterns,
    Presets,
    TogglePower,
    Command(Command),
    /// Show the raw BLE GATT hex payload that would be transmitted for a command.
    BleInspect(Command),
    /// Simulator-only controls for deterministic AI/automated testing.
    SimTickMs(u64),
    SimBatteryMv(u16),
    SimCharging(bool),
    SimButton,
}

/// Result of executing a text command against a `VirtualBulb`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct TextResult {
    pub ok: bool,
    pub message: String,
    pub gatt_hex: Option<String>,
    pub state: BulbState,
    pub telemetry: DeviceTelemetry,
    pub frame: [Rgbw; LED_COUNT],
}

/// Parse a single text command line using `current_state` for contextual defaults (e.g. modifying
/// sleep settings or painting on top of the current 3×3 canvas).
pub fn parse_text_command(input: &str, current: &BulbState) -> Result<TextAction, String> {
    parse_command::<true>(input, current, true)
}

/// Parse USB console input without linking the simulator command handlers into firmware.
pub fn parse_device_command(input: &str, current: &BulbState) -> Result<TextAction, String> {
    parse_command::<false>(input, current, true)
}

fn parse_command<const ALLOW_SIM: bool>(
    input: &str,
    current: &BulbState,
    allow_preview: bool,
) -> Result<TextAction, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("empty command (try 'help')".to_string());
    }

    let tokens = tokenize(trimmed)?;
    if tokens.is_empty() {
        return Err("empty command".to_string());
    }
    let head = tokens[0].to_ascii_lowercase();
    let rest = &tokens[1..];

    match head.as_str() {
        "on" | "off" | "toggle" | "wake" | "identify" | "blink" | "flash" if !rest.is_empty() => {
            Err(format!("{head} takes no arguments"))
        }
        "brightness" | "bri" | "b" | "clock" if rest.len() > 1 => {
            Err(format!("{head} takes one argument"))
        }
        "help" | "?" => Ok(TextAction::Help),
        "status" | "st" | "info" => Ok(TextAction::Status),
        "frame" | "leds" | "grid" | "preview" => Ok(TextAction::Frame),
        "patterns" => Ok(TextAction::Patterns),
        "presets" => Ok(TextAction::Presets),
        "on" => Ok(TextAction::Command(Command::SetPower { on: true })),
        "off" => Ok(TextAction::Command(Command::SetPower { on: false })),
        "toggle" => Ok(TextAction::TogglePower),
        "wake" => Ok(TextAction::Command(Command::Wake)),
        "identify" | "blink" | "flash" => Ok(TextAction::Command(Command::Identify)),
        "brightness" | "bri" | "b" => {
            let val = rest
                .first()
                .ok_or_else(|| "usage: brightness <0-100%|0-255>".to_string())?;
            let bri = parse_brightness(val)?;
            Ok(TextAction::Command(Command::SetBrightness {
                brightness: bri,
            }))
        }
        "color" | "c" | "rgbw" => {
            if rest.is_empty() {
                return Err(
                    "usage: color <#rrggbb|#rrggbbww|r g b [w]|hsv <0-359> <0-255> <0-255> [0-255]|kelvin <1800-6500>|<name>>"
                        .to_string(),
                );
            }
            let color = parse_color_tokens(rest)?;
            Ok(TextAction::Command(Command::SetSolidColor { color }))
        }
        "pattern" | "pat" | "p" => parse_pattern_cmd(rest, current),
        "custom" => parse_custom_cmd(rest, current),
        "sleep" => parse_sleep_cmd(rest, &current.sleep),
        "preset" => parse_preset_cmd(rest),
        "name" | "rename" => {
            if rest.is_empty() {
                return Err("usage: name <new bulb name>".to_string());
            }
            let joined = rest.join(" ");
            Ok(TextAction::Command(Command::SetName {
                name: BulbName::from_str_trunc(&joined),
            }))
        }
        "powerlimit" | "limit" => {
            let ma = parse_measurement(rest, "mA", "ma")?;
            if !(MIN_POWER_LIMIT_MA..=MAX_POWER_LIMIT_MA).contains(&ma) {
                return Err(format!(
                    "power limit must be {MIN_POWER_LIMIT_MA}..={MAX_POWER_LIMIT_MA} mA"
                ));
            }
            Ok(TextAction::Command(Command::SetPowerLimit { limit_ma: ma }))
        }
        "batterycap" | "capacity" => {
            let mah = parse_measurement(rest, "mAh", "mah")?;
            if !(500..=30_000).contains(&mah) {
                return Err("battery capacity must be 500..=30000 mAh".to_string());
            }
            Ok(TextAction::Command(Command::SetBatteryCapacity {
                capacity_mah: mah,
            }))
        }
        "clock" => {
            let v = rest
                .first()
                .ok_or_else(|| "usage: clock <HH:MM>".to_string())?;
            let min = parse_hhmm(v)?;
            Ok(TextAction::Command(Command::SyncClock {
                local_minute_of_day: min,
                unix_secs: 0,
            }))
        }
        "ble" if !allow_preview => Err("cannot preview another preview".to_string()),
        "ble" => {
            if rest.is_empty() {
                return Err("usage: ble <command> (prints exact GATT hex bytes)".to_string());
            }
            // One quoted argument is a whole command. Otherwise keep quotes, e.g. around a name.
            let inner = match rest {
                [command] => command.as_str(),
                _ => {
                    trimmed
                        .split_once(char::is_whitespace)
                        .unwrap_or_default()
                        .1
                }
            };
            match parse_command::<ALLOW_SIM>(inner, current, false)? {
                TextAction::Command(c) => Ok(TextAction::BleInspect(c)),
                TextAction::TogglePower => Ok(TextAction::BleInspect(Command::SetPower {
                    on: !current.power,
                })),
                _ => Err("ble inspect requires a control command".to_string()),
            }
        }
        "sim" if ALLOW_SIM => parse_sim_cmd(rest),
        "sim" => Err("'sim ...' commands are simulator-only; use 'hw ...' on firmware".to_string()),
        _ => Err(format!("unknown command '{head}' (try 'help')")),
    }
}

/// Execute a text command directly against a `VirtualBulb`, encoding through real BLE GATT bytes!
pub fn execute_text_on_sim(sim: &mut VirtualBulb, input: &str) -> Result<TextResult, String> {
    let action = parse_text_command(input, &sim.state)?;
    let mut gatt_hex = None;

    let message = match action {
        TextAction::Help => HELP_TEXT.to_string(),
        TextAction::Status => format_status(&sim.state, &sim.telemetry()),
        TextAction::Frame => format_frame_grid(&sim.render_frame()),
        TextAction::Patterns => {
            let list: Vec<&str> = BuiltinPattern::ALL.iter().map(|p| p.slug()).collect();
            format!("patterns: {}", list.join(", "))
        }
        TextAction::Presets => {
            let mut lines = Vec::new();
            for (i, slot) in sim.presets.iter().enumerate() {
                if slot.occupied {
                    lines.push(format!(
                        "  [{}] {} (bri={})",
                        i + 1,
                        format_mode_brief(&slot.mode),
                        slot.brightness
                    ));
                } else {
                    lines.push(format!("  [{}] <empty>", i + 1));
                }
            }
            format!("presets:\n{}", lines.join("\n"))
        }
        TextAction::TogglePower => {
            let cmd = Command::SetPower {
                on: !sim.state.power,
            };
            let hex = send_cmd_via_gatt(sim, &cmd)?;
            gatt_hex = Some(hex);
            format!("power -> {}", if sim.state.power { "ON" } else { "OFF" })
        }
        TextAction::Command(cmd) => {
            let hex = send_cmd_via_gatt(sim, &cmd)?;
            gatt_hex = Some(hex);
            format_status(&sim.state, &sim.telemetry())
        }
        TextAction::BleInspect(cmd) => {
            let mut buf = [0u8; MAX_PACKET_LEN];
            let n = encode_command(&cmd, &mut buf).map_err(|e| format!("encode error: {e}"))?;
            let hex = bytes_to_hex(&buf[..n]);
            gatt_hex = Some(hex.clone());
            format!("gatt ({n} bytes): {hex}")
        }
        TextAction::SimTickMs(ms) => {
            sim.tick(ms);
            format!(
                "tick +{ms}ms | {}",
                format_status(&sim.state, &sim.telemetry())
            )
        }
        TextAction::SimBatteryMv(mv) => {
            sim.set_battery_mv(mv);
            let t = sim.telemetry();
            format!("battery -> {}mV ({}%)", t.battery_mv, t.battery_pct)
        }
        TextAction::SimCharging(on) => {
            sim.set_charging(on);
            format!("charging -> {}", if on { "ON" } else { "OFF" })
        }
        TextAction::SimButton => {
            sim.press_button();
            format!(
                "button SW1 | {}",
                format_status(&sim.state, &sim.telemetry())
            )
        }
    };

    Ok(TextResult {
        ok: true,
        message,
        gatt_hex,
        state: sim.state,
        telemetry: sim.telemetry(),
        frame: sim.render_frame(),
    })
}

fn send_cmd_via_gatt(sim: &mut VirtualBulb, cmd: &Command) -> Result<String, String> {
    let mut buf = [0u8; MAX_PACKET_LEN];
    let n = encode_command(cmd, &mut buf).map_err(|e| format!("encode error: {e}"))?;
    sim.handle_gatt_write(&buf[..n])
        .map_err(|e| format!("gatt write error: {e}"))?;
    Ok(bytes_to_hex(&buf[..n]))
}

/// Render a concise, single-block summary of bulb state + telemetry.
pub fn format_status(state: &BulbState, t: &DeviceTelemetry) -> String {
    let pwr = if t.is_sleeping {
        "SLEEP"
    } else if state.power {
        "ON"
    } else {
        "OFF"
    };
    let bri_pct = ((state.brightness as u16 * 100 + 127) / 255) as u8;
    let sleep_str = if t.sleep_remaining_secs > 0 {
        format!("sleep_in={}s", t.sleep_remaining_secs)
    } else if state.sleep.schedule.enabled {
        format!(
            "sched={:02}:{:02}-{:02}:{:02}",
            state.sleep.schedule.on_minute / 60,
            state.sleep.schedule.on_minute % 60,
            state.sleep.schedule.off_minute / 60,
            state.sleep.schedule.off_minute % 60
        )
    } else {
        "sleep=off".to_string()
    };
    let sleep_str = if state.sleep.schedule.enabled && !t.clock_synced {
        format!("{sleep_str} | daily schedule paused until you set the clock")
    } else {
        sleep_str
    };
    let chg = if t.charging { "+" } else { "" };
    let time = match (t.charging, t.full_in_mins, t.estimated_runtime_mins) {
        (true, Some(0), _) => ", full".to_string(),
        (true, Some(mins), _) => format!(", full in ~{}", format_minutes(mins)),
        (false, _, _) if t.standby_runtime => {
            format!(", {} standby after disconnect", battery_time(t).1)
        }
        (false, _, mins) if !t.is_sleeping && mins != u16::MAX => {
            format!(", ~{} left", format_minutes(mins))
        }
        _ => String::new(),
    };
    format!(
        "{} [{}] bri={}% ({}) mode={} | batt={}% ({}mV{}{}) draw={}mA | {}",
        state.name,
        pwr,
        bri_pct,
        state.brightness,
        format_mode_brief(&state.mode),
        t.battery_pct,
        t.battery_mv,
        chg,
        time,
        t.estimated_ma,
        sleep_str
    )
}

/// Label and value for how long the battery lasts, or takes to fill up while on USB power.
pub fn battery_time(t: &DeviceTelemetry) -> (&'static str, String) {
    let unknown = || "—".to_string();
    if t.charging {
        let value = match (t.full_in_mins, t.charge_ma) {
            (Some(0), _) => "Full".to_string(),
            (Some(mins), Some(ma)) => format!("~{} ({ma} mA)", format_minutes(mins)),
            (Some(mins), None) => format!("~{}", format_minutes(mins)),
            (None, _) => unknown(),
        };
        ("Time to full", value)
    } else if t.standby_runtime {
        // The wire value saturates just past 45 days. Don't round a shorter estimate up to 46.
        let value = if t.estimated_runtime_mins >= 45 * 1440 {
            "45+ days".to_string()
        } else {
            format!("~{}", format_minutes(t.estimated_runtime_mins))
        };
        ("Standby after disconnect", value)
    } else if t.is_sleeping || t.estimated_runtime_mins == u16::MAX {
        ("Estimated runtime", unknown())
    } else {
        let left = format_minutes(t.estimated_runtime_mins);
        ("Estimated runtime", format!("~{left}"))
    }
}

/// Format an estimated time without more precision than it has: `45m`, `1h 40m`, `17h`, `7 days`.
pub fn format_minutes(mins: u16) -> String {
    let mins = u32::from(mins);
    let tens = (mins + 5) / 10;
    let hours = (mins + 30) / 60;
    if mins < 60 {
        format!("{mins}m")
    } else if tens < 60 {
        match tens % 6 {
            0 => format!("{}h", tens / 6),
            rest => format!("{}h {rest}0m", tens / 6),
        }
    } else if hours < 48 {
        format!("{hours}h")
    } else {
        format!("{} days", (hours + 12) / 24)
    }
}

/// Format the active `LightMode` briefly for status lines and presets.
pub fn format_mode_brief(mode: &LightMode) -> String {
    match mode {
        LightMode::Solid { color } => format!(
            "solid(#{:02x}{:02x}{:02x} w={})",
            color.r, color.g, color.b, color.w
        ),
        LightMode::Builtin { pattern, params } => format!(
            "{}(spd={},int={})",
            pattern.slug(),
            params.speed,
            params.intensity
        ),
        LightMode::Custom { custom } => match custom {
            CustomPattern::Sequence {
                len,
                transition,
                speed,
                ..
            } => format!(
                "custom:seq({},{} stops,spd={})",
                transition.slug(),
                len,
                speed
            ),
            CustomPattern::Paint3x3 { motion, speed, .. } => {
                format!("custom:paint3x3({},spd={})", motion.slug(), speed)
            }
        },
        LightMode::Unknown => "newer pattern".to_string(),
    }
}

/// Format the physical 3×3 LED grid with designators and RGBW values.
pub fn format_frame_grid(frame: &[Rgbw; LED_COUNT]) -> String {
    let mut lines = Vec::with_capacity(GRID_HEIGHT + 1);
    for y in 0..GRID_HEIGHT as u8 {
        let mut cells = Vec::with_capacity(GRID_WIDTH);
        for x in 0..GRID_WIDTH as u8 {
            let idx = xy_to_index(x, y).unwrap_or(0);
            let c = frame[idx];
            let des = index_to_designator(idx).unwrap_or("LED?");
            cells.push(format!(
                "{des}[{idx}]:#{:02x}{:02x}{:02x}+w{:02x}",
                c.r, c.g, c.b, c.w
            ));
        }
        lines.push(cells.join("  "));
    }
    let ma = estimate_led_current_ma(frame);
    lines.push(format!("led_rail_est={ma}mA"));
    lines.join("\n")
}

pub fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn parse_pattern_cmd(args: &[String], current: &BulbState) -> Result<TextAction, String> {
    if args.is_empty() {
        return Err(
            "usage: pattern <solid|fire|candle|breathe|twinkle|rainbow|aurora|christmas|snowfall> [speed=N] [intensity=N] [primary=COLOR] [secondary=COLOR]"
                .to_string(),
        );
    }
    let slug = args[0].to_ascii_lowercase();
    if slug == "list" {
        return Ok(TextAction::Patterns);
    }
    let pattern = BuiltinPattern::from_slug(&slug)
        .ok_or_else(|| format!("unknown pattern '{slug}' (try 'patterns')"))?;
    let mut params = match current.mode {
        LightMode::Builtin {
            pattern: cur_p,
            params: cur_params,
        } if cur_p == pattern => cur_params,
        _ => pattern.default_params(),
    };

    for tok in &args[1..] {
        if let Some((k, v)) = tok.split_once('=') {
            match k.to_ascii_lowercase().as_str() {
                "speed" | "spd" | "s" => {
                    params.speed = v.parse().map_err(|_| format!("invalid speed: {v}"))?;
                }
                "intensity" | "int" | "i" => {
                    params.intensity = v.parse().map_err(|_| format!("invalid intensity: {v}"))?;
                }
                "primary" | "c1" | "color" => {
                    params.primary = parse_single_color(v)?;
                }
                "secondary" | "c2" | "accent" => {
                    params.secondary = parse_single_color(v)?;
                }
                _ => return Err(format!("unknown pattern option '{k}'")),
            }
        } else {
            return Err(format!("expected key=value option, got '{tok}'"));
        }
    }
    Ok(TextAction::Command(Command::SetBuiltinPattern {
        pattern,
        params,
    }))
}

fn parse_custom_cmd(args: &[String], current: &BulbState) -> Result<TextAction, String> {
    if args.is_empty() {
        return Err(
            "usage: custom sequence <snap|fade|ripple|sparkle> <duration_ms> <color[@ms]> [color[@ms]..8] [speed=N]\n       custom paint <static|breathe|shimmer|rotate> [speed=N] <all:COLOR | x,y:COLOR | idx:COLOR ...>"
                .to_string(),
        );
    }
    match args[0].to_ascii_lowercase().as_str() {
        "sequence" | "seq" => {
            if args.len() < 3 {
                return Err(
                    "usage: custom sequence <snap|fade|ripple|sparkle> <duration_ms> <color[@ms]> [color[@ms]..8] [speed=N]"
                        .to_string(),
                );
            }
            let transition = TransitionMode::from_slug(&args[1].to_ascii_lowercase())
                .ok_or_else(|| format!("invalid transition '{}'", args[1]))?;
            let (default_duration_ds, stop_args) = if args[2].contains('@') {
                (None, &args[2..])
            } else {
                (Some(parse_sequence_duration_ds(&args[2])?), &args[3..])
            };
            let mut stops = [CustomStop::default(); MAX_CUSTOM_STOPS];
            let mut count = 0usize;
            let mut speed = 116u8;
            for tok in stop_args {
                if let Some((k, v)) = tok.split_once('=') {
                    if k.eq_ignore_ascii_case("speed") || k.eq_ignore_ascii_case("spd") {
                        speed = v.parse().map_err(|_| format!("invalid speed '{v}'"))?;
                        continue;
                    }
                    return Err(format!("unknown sequence option '{k}'"));
                }
                if count >= MAX_CUSTOM_STOPS {
                    return Err("maximum 8 sequence stops supported".to_string());
                }
                stops[count] = parse_sequence_stop(tok, default_duration_ds)?;
                count += 1;
            }
            if count == 0 {
                return Err("provide at least 1 color stop".to_string());
            }
            Ok(TextAction::Command(Command::SetCustomPattern {
                custom: CustomPattern::Sequence {
                    stops,
                    len: count as u8,
                    transition,
                    speed,
                },
            }))
        }
        "paint" | "grid" | "paint3x3" => {
            if args.len() < 3 {
                return Err(
                    "usage: custom paint <static|breathe|shimmer|rotate> [speed=N] <all:COLOR | x,y:COLOR | idx:COLOR ...>"
                        .to_string(),
                );
            }
            let motion = PaintMotion::from_slug(&args[1].to_ascii_lowercase())
                .ok_or_else(|| format!("invalid motion '{}'", args[1]))?;
            let mut leds = match current.mode {
                LightMode::Custom {
                    custom: CustomPattern::Paint3x3 { leds, .. },
                } => leds,
                _ => [Rgbw::BLACK; LED_COUNT],
            };
            let mut speed = 128u8;
            for tok in &args[2..] {
                if let Some((k, v)) = tok.split_once('=') {
                    if k.eq_ignore_ascii_case("speed") || k.eq_ignore_ascii_case("spd") {
                        speed = v.parse().map_err(|_| format!("invalid speed '{v}'"))?;
                        continue;
                    }
                }
                let (target, col_str) = tok
                    .split_once(':')
                    .ok_or_else(|| format!("expected target:color, got '{tok}'"))?;
                let color = parse_single_color(col_str)?;
                if target.eq_ignore_ascii_case("all") {
                    leds = [color; LED_COUNT];
                } else if let Some((xs, ys)) = target.split_once(',') {
                    let x: u8 = xs.parse().map_err(|_| format!("bad x '{xs}'"))?;
                    let y: u8 = ys.parse().map_err(|_| format!("bad y '{ys}'"))?;
                    let idx = xy_to_index(x, y)
                        .ok_or_else(|| format!("grid coordinate ({x},{y}) out of 0..2 range"))?;
                    leds[idx] = color;
                } else {
                    let idx: usize = target
                        .parse()
                        .map_err(|_| format!("invalid LED index '{target}'"))?;
                    if idx >= LED_COUNT {
                        return Err(format!("LED index {idx} out of 0..8 range"));
                    }
                    leds[idx] = color;
                }
            }
            Ok(TextAction::Command(Command::SetCustomPattern {
                custom: CustomPattern::Paint3x3 {
                    leds,
                    motion,
                    speed,
                },
            }))
        }
        other => Err(format!(
            "unknown custom subcommand '{other}' (use 'sequence' or 'paint')"
        )),
    }
}

// Accept a bare number or one matching unit, attached or separated by whitespace.
fn parse_measurement(args: &[String], unit: &str, lowercase: &str) -> Result<u16, String> {
    let digits = match args {
        [value] => value
            .strip_suffix(unit)
            .or_else(|| value.strip_suffix(lowercase))
            .unwrap_or(value),
        [value, suffix] if suffix == unit || suffix == lowercase => value,
        _ => return Err(format!("expected one value in {unit}")),
    };
    digits
        .parse()
        .map_err(|_| format!("invalid {unit} value '{digits}'"))
}

fn parse_fade(value: &str) -> Result<u16, String> {
    value
        .strip_suffix(['s', 'S'])
        .unwrap_or(value)
        .parse()
        .ok()
        .filter(|&secs| secs <= 600)
        .ok_or_else(|| format!("invalid fade duration '{value}' (expected 0..=600s)"))
}

fn sleep_fade_option(args: &[String], default: u16) -> Result<u16, String> {
    match args {
        [] => Ok(default),
        [option] => match option.split_once('=') {
            Some((key, value)) if key.eq_ignore_ascii_case("fade") => parse_fade(value),
            _ => Err(format!(
                "invalid sleep option '{option}' (expected fade=<seconds>)"
            )),
        },
        _ => Err("expected one optional fade=<seconds>".to_string()),
    }
}

fn parse_sleep_cmd(args: &[String], current: &SleepConfig) -> Result<TextAction, String> {
    if args.is_empty() {
        return Err(
            "usage: sleep <off | now [fade=S] | timer <mins> [fade=S] | fade <0-600s> | schedule <HH:MM> <HH:MM> | schedule off | lowbatt <mV> | button <on|off> | blewake <secs|off>>"
                .to_string(),
        );
    }
    let mut cfg = *current;
    match args[0].to_ascii_lowercase().as_str() {
        "off" | "cancel" if args.len() != 1 => Err("usage: sleep off".to_string()),
        "off" | "cancel" => {
            cfg.timer_mins = 0;
            cfg.schedule.enabled = false;
            Ok(TextAction::Command(Command::SetSleepConfig { sleep: cfg }))
        }
        "now" => Ok(TextAction::Command(Command::SleepNow {
            fade_out_secs: sleep_fade_option(&args[1..], cfg.fade_out_secs)?,
        })),
        "timer" => {
            let mins_s = args
                .get(1)
                .ok_or_else(|| "usage: sleep timer <mins> [fade=secs]".to_string())?;
            cfg.timer_mins = parse_minutes(mins_s)?;
            cfg.fade_out_secs = sleep_fade_option(&args[2..], cfg.fade_out_secs)?;
            Ok(TextAction::Command(Command::SetSleepConfig { sleep: cfg }))
        }
        "schedule" | "sched" => {
            let first = args
                .get(1)
                .ok_or_else(|| "usage: sleep schedule <HH:MM> <HH:MM> | off".to_string())?;
            if first.eq_ignore_ascii_case("off") {
                if args.len() != 2 {
                    return Err("usage: sleep schedule off".to_string());
                }
                cfg.schedule.enabled = false;
                return Ok(TextAction::Command(Command::SetSleepConfig { sleep: cfg }));
            }
            let [_, _, second] = args else {
                return Err("usage: sleep schedule <on HH:MM> <off HH:MM>".to_string());
            };
            cfg.schedule.enabled = true;
            cfg.schedule.on_minute = parse_hhmm(first)?;
            cfg.schedule.off_minute = parse_hhmm(second)?;
            Ok(TextAction::Command(Command::SetSleepConfig { sleep: cfg }))
        }
        "lowbatt" | "cutoff" => {
            cfg.low_battery_mv = parse_measurement(&args[1..], "mV", "mv")?;
            Ok(TextAction::Command(Command::SetSleepConfig { sleep: cfg }))
        }
        "fade" => {
            let [_, value] = args else {
                return Err("usage: sleep fade <0-600s>".to_string());
            };
            cfg.fade_out_secs = parse_fade(value)?;
            Ok(TextAction::Command(Command::SetSleepConfig { sleep: cfg }))
        }
        "button" | "wakebutton" => {
            const USAGE: &str = "usage: sleep button <on|off>";
            let [_, value] = args else {
                return Err(USAGE.to_string());
            };
            cfg.wake_on_button = match value.to_ascii_lowercase().as_str() {
                "on" | "1" | "true" | "yes" => true,
                "off" | "0" | "false" | "no" => false,
                _ => return Err(USAGE.to_string()),
            };
            Ok(TextAction::Command(Command::SetSleepConfig { sleep: cfg }))
        }
        "blewake" | "ble-wake" | "wakeinterval" => {
            let [_, value] = args else {
                return Err("usage: sleep blewake <secs|off>".to_string());
            };
            cfg.ble_wake_interval_secs = if value.eq_ignore_ascii_case("off") {
                0
            } else {
                let raw = value.strip_suffix(['s', 'S']).unwrap_or(value);
                raw.parse().map_err(|_| {
                    format!("invalid BLE wake interval '{value}' (use seconds or 'off')")
                })?
            };
            Ok(TextAction::Command(Command::SetSleepConfig { sleep: cfg }))
        }
        // Shorthand: `sleep 30m` or `sleep 45`
        shorthand if args.len() == 1 => {
            cfg.timer_mins = parse_minutes(shorthand)?;
            Ok(TextAction::Command(Command::SetSleepConfig { sleep: cfg }))
        }
        _ => Err("usage: sleep timer <mins> [fade=secs]".to_string()),
    }
}

fn parse_preset_cmd(args: &[String]) -> Result<TextAction, String> {
    if args.len() != 2 {
        return Err("usage: preset <save|load> <1-8>".to_string());
    }
    let idx: u8 = args[1]
        .parse()
        .map_err(|_| format!("invalid preset slot '{}'", args[1]))?;
    if idx == 0 || (idx as usize) > PRESET_COUNT {
        return Err(format!("preset slot must be 1..={PRESET_COUNT}"));
    }
    let slot = idx - 1;
    match args[0].to_ascii_lowercase().as_str() {
        "save" | "set" => Ok(TextAction::Command(Command::SavePreset { slot })),
        "load" | "recall" | "get" => Ok(TextAction::Command(Command::RecallPreset { slot })),
        other => Err(format!(
            "unknown preset action '{other}' (use 'save' or 'load')"
        )),
    }
}

fn parse_sim_cmd(args: &[String]) -> Result<TextAction, String> {
    if args.is_empty() {
        return Err(
            "usage: sim <tick <ms|Ns|Nm> | battery <mV> | charge <on|off> | button>".to_string(),
        );
    }
    match args[0].to_ascii_lowercase().as_str() {
        "button" | "btn" | "sw1" if args.len() != 1 => Err("usage: sim button".to_string()),
        "battery" | "batt" => {
            parse_measurement(&args[1..], "mV", "mv").map(TextAction::SimBatteryMv)
        }
        _ if args.len() > 2 => Err("unexpected extra simulator argument".to_string()),
        "tick" => {
            let v = args
                .get(1)
                .ok_or_else(|| "usage: sim tick <ms|Ns|Nm>".to_string())?;
            let ms = parse_duration_ms(v)?;
            Ok(TextAction::SimTickMs(ms))
        }
        "charge" | "charging" => {
            let v = args
                .get(1)
                .ok_or_else(|| "usage: sim charge <on|off>".to_string())?;
            let on = match v.to_ascii_lowercase().as_str() {
                "on" | "1" | "true" | "yes" => true,
                "off" | "0" | "false" | "no" => false,
                _ => return Err("usage: sim charge <on|off>".to_string()),
            };
            Ok(TextAction::SimCharging(on))
        }
        "button" | "btn" | "sw1" => Ok(TextAction::SimButton),
        other => Err(format!("unknown sim subcommand '{other}'")),
    }
}

fn parse_brightness(s: &str) -> Result<u8, String> {
    if let Some(pct_s) = s.strip_suffix('%') {
        let pct: u16 = pct_s
            .parse()
            .map_err(|_| format!("invalid brightness '{s}'"))?;
        if pct > 100 {
            return Err("percentage must be 0..=100%".to_string());
        }
        Ok(((pct * 255 + 50) / 100) as u8)
    } else {
        s.parse::<u8>()
            .map_err(|_| format!("invalid brightness '{s}' (use 0-255 or 0-100%)"))
    }
}

fn parse_sequence_duration_ds(raw: &str) -> Result<u16, String> {
    let lower = raw.to_ascii_lowercase();
    let digits = lower.strip_suffix("ms").unwrap_or(&lower);
    let ms = digits
        .parse::<u32>()
        .ok()
        .filter(|ms| (1..=600_000).contains(ms))
        .ok_or_else(|| format!("invalid duration '{raw}' (expected 1..=600000 ms)"))?;
    Ok(((ms + 50) / 100).max(1) as u16)
}

fn parse_sequence_stop(tok: &str, default_duration_ds: Option<u16>) -> Result<CustomStop, String> {
    let (name, duration_ds) = match tok.split_once('@') {
        Some((name, ms)) => (name, parse_sequence_duration_ds(ms)?),
        None => (
            tok,
            default_duration_ds.ok_or_else(|| {
                format!("stop '{tok}' requires @duration_ms when no default duration is given")
            })?,
        ),
    };
    Ok(CustomStop {
        color: parse_single_color(name)?,
        duration_ds,
    })
}

fn kelvin_color(k: u16) -> Result<Rgbw, String> {
    if !(1800..=6500).contains(&k) {
        return Err(format!("invalid kelvin '{k}' (expected 1800..=6500)"));
    }
    Ok(Rgbw::from_kelvin(k))
}

fn parse_color_tokens(tokens: &[String]) -> Result<Rgbw, String> {
    let first = tokens[0].to_ascii_lowercase();
    let byte = |s: &String| {
        s.parse::<u8>()
            .map_err(|_| format!("invalid channel '{s}' (expected 0..=255)"))
    };
    match (first.as_str(), tokens.len()) {
        ("kelvin" | "k", 2) => {
            let ks = &tokens[1];
            let digits = ks.strip_suffix(['K', 'k']).unwrap_or(ks);
            let k = digits
                .parse()
                .map_err(|_| format!("invalid kelvin '{ks}'"))?;
            kelvin_color(k)
        }
        ("hsv", 4 | 5) => {
            let hue = tokens[1]
                .parse::<u16>()
                .ok()
                .filter(|&h| h < 360)
                .ok_or_else(|| format!("invalid hue '{}' (expected 0..=359)", tokens[1]))?;
            Ok(Rgbw {
                w: tokens.get(4).map(byte).transpose()?.unwrap_or(0),
                ..Rgbw::from_bulb_hsv(hue, byte(&tokens[2])?, byte(&tokens[3])?)
            })
        }
        ("kelvin" | "k", _) => Err("usage: color kelvin <1800-6500>".to_string()),
        ("hsv", _) => Err("usage: color hsv H S V [W]".to_string()),
        (_, 1) => parse_single_color(&tokens[0]),
        (_, 3 | 4) => Ok(Rgbw::new(
            byte(&tokens[0])?,
            byte(&tokens[1])?,
            byte(&tokens[2])?,
            tokens.get(3).map(byte).transpose()?.unwrap_or(0),
        )),
        _ => Err("expected a color name, hex, r g b [w], hsv H S V [W], or kelvin K".to_string()),
    }
}

pub fn parse_single_color(tok: &str) -> Result<Rgbw, String> {
    let lower = tok.to_ascii_lowercase();
    let canonical = match lower.as_str() {
        "candle" => "candlelight",
        "w" => "white",
        "amber" => "orange",
        "yellow" => "gold",
        "pine" => "green",
        "cyan" => "ice",
        "purple" => "indigo",
        other => other,
    };
    if let Some(i) = PALETTE_NAMES.iter().position(|&name| name == canonical) {
        return Ok(PALETTE_SWATCHES[i]);
    }
    match lower.as_str() {
        "warm" | "warmwhite" => return Ok(Rgbw::WARM_WHITE),
        "cool" | "coolwhite" => return Ok(Rgbw::COOL_WHITE),
        "blue" => return Ok(Rgbw::new(18, 95, 255, 0)),
        "black" | "off" => return Ok(Rgbw::BLACK),
        _ => {}
    }
    if let Some(k) = lower
        .strip_suffix('k')
        .and_then(|digits| digits.parse().ok())
    {
        return kelvin_color(k);
    }
    Rgbw::from_hex(tok).ok_or_else(|| {
        format!("invalid color '{tok}' (use #rrggbb, #rrggbbww, 2700k, or named color)")
    })
}

fn parse_hhmm(s: &str) -> Result<u16, String> {
    let (hs, ms) = s
        .split_once(':')
        .ok_or_else(|| format!("invalid time '{s}' (expected HH:MM)"))?;
    let h: u16 = hs.parse().map_err(|_| format!("invalid hour '{hs}'"))?;
    let m: u16 = ms.parse().map_err(|_| format!("invalid minute '{ms}'"))?;
    if h >= 24 || m >= 60 {
        return Err(format!("time out of range: '{s}'"));
    }
    Ok(h * 60 + m)
}

fn parse_minutes(s: &str) -> Result<u16, String> {
    let lower = s.to_ascii_lowercase();
    let minutes = if let Some(h) = lower.strip_suffix('h') {
        let v: u16 = h.parse().map_err(|_| format!("invalid hours '{s}'"))?;
        v.saturating_mul(60)
    } else {
        let stripped = lower.strip_suffix('m').unwrap_or(&lower);
        stripped
            .parse()
            .map_err(|_| format!("invalid minutes '{s}'"))?
    };
    if minutes > 1440 {
        return Err("sleep timer must be at most 24 hours".to_string());
    }
    Ok(minutes)
}

fn parse_duration_ms(s: &str) -> Result<u64, String> {
    let lower = s.to_ascii_lowercase();
    if let Some(v) = lower.strip_suffix("ms") {
        v.parse().map_err(|_| format!("invalid ms '{s}'"))
    } else if let Some(v) = lower.strip_suffix('s') {
        let secs: u64 = v.parse().map_err(|_| format!("invalid secs '{s}'"))?;
        secs.checked_mul(1000)
            .ok_or_else(|| format!("duration too long: {s}"))
    } else if let Some(v) = lower.strip_suffix('m') {
        let mins: u64 = v.parse().map_err(|_| format!("invalid mins '{s}'"))?;
        mins.checked_mul(60_000)
            .ok_or_else(|| format!("duration too long: {s}"))
    } else {
        lower.parse().map_err(|_| format!("invalid duration '{s}'"))
    }
}

/// Simple quote-aware whitespace tokenizer.
fn tokenize(input: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in input.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    out.push(cur.clone());
                    cur.clear();
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    if in_quotes {
        return Err("unclosed double quote".to_string());
    }
    Ok(out)
}

/// With its hardware commands, the firmware prints this from a 3,072-byte buffer.
pub const HELP_TEXT: &str = "\
Christmas Bulb text commands:
  status                                  Show state & battery telemetry
  frame                                   Show 3x3 SK6812RGBW LED values + mA
  on | off | toggle | wake | identify     Power & bulb locate flash
  brightness <0-100%|0-255>               Set brightness
  color <#hex|r g b [w]|hsv H S V [W]|kelvin K|<name>>
                                          Set solid RGBW color (hsv H=0-359 S/V/W=0-255
                                          uses bulb hue curve; #hex & r g b [w] are literal)
  patterns                                List built-in patterns
  pattern <name> [speed=N] [intensity=N] [primary=C] [secondary=C]
  custom sequence <snap|fade|ripple|sparkle> <ms> <c1[@ms]> [c2[@ms]..8] [speed=N]
  custom paint <static|breathe|shimmer|rotate> [speed=N] <all:C|x,y:C|idx:C>
  sleep timer <mins> [fade=secs] | sleep off | sleep now [fade=secs]
  sleep fade <0-600s> | sleep button <on|off> | sleep blewake <secs|off>
  sleep schedule <HH:MM> <HH:MM> | sleep schedule off | sleep lowbatt <mV>
  preset <save|load> <1-8> | presets      Manage favorite slots
  name <label> | powerlimit <mA> | batterycap <mAh> | clock <HH:MM>
  ble <command>                           Dump raw BLE GATT hex packet
  sim <tick <ms|Ns|Nm> | battery <mV> | charge <on|off> | button>

Color names:
  candlelight, white, frost, red, orange, gold, green, mint, ice, indigo, magenta, pink,
  blush, peach, butter, seafoam, sky, lavender
  warm, cool, candle, amber, yellow, pine, cyan, blue, purple, black, off";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_edits_and_ble_inspection_preserve_other_settings() {
        let sleep = SleepConfig {
            timer_mins: 42,
            fade_out_secs: 12,
            schedule: crate::DailySchedule {
                enabled: true,
                on_minute: 60,
                off_minute: 90,
            },
            low_battery_mv: 3300,
            wake_on_button: false,
            ble_wake_interval_secs: 17,
        };
        let state = BulbState {
            sleep,
            ..BulbState::default()
        };
        let check = |line: &str, expected| {
            let cmd = Command::SetSleepConfig { sleep: expected };
            assert_eq!(
                parse_text_command(line, &state),
                Ok(TextAction::Command(cmd)),
                "{line}"
            );
            for inspect in [format!("ble {line}"), format!(r#"ble "{line}""#)] {
                assert_eq!(
                    parse_text_command(&inspect, &state),
                    Ok(TextAction::BleInspect(cmd)),
                    "{inspect}"
                );
            }
        };
        for (line, ble_wake_interval_secs) in [
            ("sleep blewake 30", 30),
            ("sleep BLE-WAKE 65535S", 65535),
            ("sleep wakeinterval 2s", 2),
            ("sleep blewake OFF", 0),
            ("sleep blewake 0", 0),
        ] {
            check(
                line,
                SleepConfig {
                    ble_wake_interval_secs,
                    ..sleep
                },
            );
        }
        for (line, fade_out_secs) in [
            ("sleep fade 0", 0),
            ("sleep fade 600S", 600),
            ("sleep fade 45s", 45),
        ] {
            check(
                line,
                SleepConfig {
                    fade_out_secs,
                    ..sleep
                },
            );
        }
        for (value, wake_on_button) in [
            ("on", true),
            ("1", true),
            ("TRUE", true),
            ("yes", true),
            ("off", false),
            ("0", false),
            ("false", false),
            ("NO", false),
        ] {
            check(
                &format!("sleep wakebutton {value}"),
                SleepConfig {
                    wake_on_button,
                    ..sleep
                },
            );
        }
    }

    #[test]
    fn measurement_units_are_optional_and_may_follow_a_space() {
        let state = BulbState::default();
        for (command, value, unit) in [
            ("powerlimit", "100", "mA"),
            ("batterycap", "2500", "mAh"),
            ("sleep lowbatt", "3200", "mV"),
            ("sim battery", "3900", "mV"),
        ] {
            let bare = format!("{command} {value}");
            let expected = parse_text_command(&bare, &state).unwrap();
            for line in [format!("{bare}{unit}"), format!("{bare} {unit}")] {
                assert_eq!(
                    parse_text_command(&line, &state),
                    Ok(expected.clone()),
                    "{line}"
                );
            }
        }
    }

    #[test]
    fn rejected_commands_leave_the_simulator_unchanged() {
        let mut sim = VirtualBulb::default();
        let before = sim.clone();
        for line in [
            "on off",
            "brightness 100 20",
            "preset save 1 2",
            "name \"Tree",
            "sleep now fdae=5",
            "sleep now fade=601",
            "sleep timer 15 fade=1 fade=2",
            "sleep timer 25h",
            "sleep 1441",
            "sleep off tomorrow",
            "sleep schedule off 17:00",
            "sleep schedule 11:00 13:00 15:00",
            "sleep lowbatt 3200 0",
            "sleep 10 off",
            "powerlimit 100mAmA",
            "powerlimit 100 mAh",
            "batterycap 2500mAh mAh",
            "sleep lowbatt 3200mVmV",
            "color kelvin 1799",
            "color 6501K",
            "sim tick 18446744073709551615m",
            "powerlimit 49",
            "powerlimit 371",
            "batterycap 499",
            "batterycap 30001",
            "sim charge maybe",
            "sim button off",
            "ble ble on",
        ] {
            assert!(execute_text_on_sim(&mut sim, line).is_err(), "{line}");
            assert_eq!(sim, before, "{line}");
        }
    }

    #[test]
    fn sleep_edits_require_one_valid_value() {
        let state = BulbState::default();
        for line in [
            "sleep blewake",
            "sleep blewake off 1",
            "sleep blewake 65536",
            "sleep blewake -1",
            "sleep blewake 1m",
            "sleep button",
            "sleep button on off",
            "sleep button maybe",
            "sleep fade",
            "sleep fade 1 2",
            "sleep fade 601s",
            "sleep fade off",
        ] {
            let err = parse_text_command(line, &state).unwrap_err();
            assert!(!err.contains("invalid minutes"), "{line}: {err}");
            assert_eq!(parse_text_command(&format!("ble {line}"), &state), Err(err));
        }
        assert!(parse_text_command("clock sync", &state).is_err());
    }

    #[test]
    fn times_have_sensible_units() {
        for (mins, expected) in [
            (0, "0m"),
            (59, "59m"),
            (60, "1h"),
            (96, "1h 40m"),
            (118, "2h"),
            (594, "9h 50m"),
            (596, "10h"),
            (1_440, "24h"),
            (2_849, "47h"),
            (2_850, "2 days"),
            (10_667, "7 days"),
        ] {
            assert_eq!(format_minutes(mins), expected, "{mins}");
        }
    }

    #[test]
    fn standby_time_requires_an_explicit_flag() {
        let mut t = DeviceTelemetry {
            is_sleeping: true,
            estimated_runtime_mins: u16::MAX,
            ..DeviceTelemetry::default()
        };
        assert_eq!(battery_time(&t).1, "—");
        t.standby_runtime = true;
        assert_eq!(battery_time(&t).1, "45+ days");
        assert!(
            format_status(&BulbState::default(), &t).contains("45+ days standby after disconnect")
        );
        for minutes in [u16::MAX - 1, 45 * 1440] {
            t.estimated_runtime_mins = minutes;
            assert_eq!(battery_time(&t).1, "45+ days");
        }
        t.estimated_runtime_mins = 45 * 1440 - 1;
        assert_eq!(battery_time(&t).1, "~45 days");
        t.estimated_runtime_mins = 4320;
        assert_eq!(battery_time(&t).1, "~3 days");
        t.charging = true;
        assert_eq!(battery_time(&t).0, "Time to full");
    }

    #[test]
    fn battery_time_depends_on_the_supply() {
        let mut t = DeviceTelemetry {
            estimated_runtime_mins: 1_020,
            ..DeviceTelemetry::default()
        };
        let state = BulbState::default();
        let shown = |t: &DeviceTelemetry| (battery_time(t).1, format_status(&state, t));
        let (value, status) = shown(&t);
        assert_eq!(value, "~17h");
        assert!(status.contains("(4050mV, ~17h left)"), "{status}");

        (t.charging, t.charge_ma, t.full_in_mins) = (true, Some(850), Some(100));
        let (value, status) = shown(&t);
        assert_eq!(value, "~1h 40m (850 mA)");
        assert!(status.contains("(4050mV+, full in ~1h 40m)"), "{status}");

        t.full_in_mins = Some(0);
        assert_eq!(shown(&t).0, "Full");
        // Older firmware, and the first seconds on a charger.
        (t.charge_ma, t.full_in_mins) = (None, None);
        let (value, status) = shown(&t);
        assert_eq!(value, "—");
        assert!(status.contains("(4050mV+)"), "{status}");
    }

    #[test]
    fn swatches_and_literal_channels() {
        for (name, expected) in PALETTE_NAMES.into_iter().zip(PALETTE_SWATCHES) {
            assert_eq!(parse_single_color(name), Ok(expected));
        }
        for (line, color) in [
            ("color kelvin 1800", Rgbw::from_kelvin(1800)),
            ("color 6500K", Rgbw::from_kelvin(6500)),
            ("color hsv 30 255 255", Rgbw::rgb(255, 30, 0)),
            ("color #ff800014", Rgbw::new(255, 128, 0, 20)),
            ("color 255 128 0 20", Rgbw::new(255, 128, 0, 20)),
        ] {
            assert!(matches!(parse_text_command(line, &BulbState::default()),
                Ok(TextAction::Command(Command::SetSolidColor { color: parsed })) if parsed==color));
        }
    }

    #[test]
    fn sequence_timing_and_input_bounds() {
        let parse = |line| parse_text_command(line, &BulbState::default());
        assert!(parse("custom sequence fade peach@50ms sky@250 lavender@600000").is_ok());
        assert_eq!(parse_sequence_duration_ds("50"), Ok(1));
        assert_eq!(parse_sequence_duration_ds("250ms"), Ok(3));
        for line in [
            "color hsv 360 0 0",
            "color hsv 0 256 0",
            "color hsv 0 0 0 256",
            "color hsv 0 0",
            "color hsv 0 0 0 20 extra",
            "custom seq fade 4294967295 red",
            "custom seq fade red@200 blue",
            "custom seq fade 400 sky@",
            "custom seq fade 400 sky@400@500",
            "custom seq snap 100 sky@0",
            "custom seq fade 100 lavender@4294967295",
            "custom seq fade 100 red red red red red red red red red",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }
}
