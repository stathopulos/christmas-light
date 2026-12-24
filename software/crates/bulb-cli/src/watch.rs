//! Live animated terminal preview (`bulb watch`) of the giant glowing bulb + 3×3 SK6812RGBW LED board.

use std::io::{self, IsTerminal, Write};
use std::time::Duration;

use bulb_client::{BulbController, BulbError, TransportKind};
use bulb_core::text_cmd::format_mode_brief;
use bulb_core::{
    estimate_led_current_ma, index_to_designator, xy_to_index, BulbState, DeviceTelemetry, Rgbw,
    GRID_HEIGHT, GRID_WIDTH, LED_COUNT,
};

/// Options for `bulb watch`.
#[derive(Debug, Clone, Copy)]
pub struct WatchOptions {
    pub plain: bool,
    pub frames: Option<usize>,
    pub step_ms: u64,
}

/// Run the animated watch loop until `--frames` completes or Ctrl-C is pressed.
pub async fn run_watch(controller: &BulbController, opts: WatchOptions) -> Result<(), BulbError> {
    if opts.frames == Some(0) {
        return Ok(());
    }

    let info = controller.info();
    let step_ms = opts.step_ms.max(1);
    let interactive_ansi = !opts.plain && opts.frames.is_none() && io::stdout().is_terminal();

    let result = tokio::select! {
        // Register the signal handler before the first frame hides the cursor.
        biased;
        Ok(()) = tokio::signal::ctrl_c() => Ok(()),
        res = watch_loop(controller, &info.kind, opts, step_ms, interactive_ansi) => res,
    };

    if interactive_ansi {
        let mut stdout = io::stdout();
        let _ = writeln!(stdout, "\x1b[?25h\x1b[0m");
        let _ = stdout.flush();
    }

    result
}

async fn watch_loop(
    controller: &BulbController,
    kind: &TransportKind,
    opts: WatchOptions,
    step_ms: u64,
    interactive_ansi: bool,
) -> Result<(), BulbError> {
    let mut stdout = io::stdout();
    if interactive_ansi {
        write!(stdout, "\x1b[?25l\x1b[2J")?;
        stdout.flush()?;
    }
    let mut frame_idx: usize = 0;

    loop {
        let state = controller.read_state().await?;
        let telemetry = controller.read_telemetry().await?;
        let frame = if state.mode == bulb_core::LightMode::Unknown {
            let fade = if telemetry.is_sleeping { 0 } else { 255 };
            bulb_core::PatternEngine::render_frame(&state, 0, false, fade)
        } else {
            controller.read_frame_or_render(&state, &telemetry).await?
        };

        let rendered = render_dashboard(
            &state,
            &telemetry,
            &frame,
            *kind,
            opts.plain,
            opts.frames.map(|total| (frame_idx + 1, total)),
        );

        if interactive_ansi {
            write!(stdout, "\x1b[H{rendered}")?;
        } else {
            if frame_idx > 0 {
                writeln!(stdout)?;
            }
            write!(stdout, "{rendered}")?;
        }
        stdout.flush()?;

        frame_idx += 1;
        if let Some(limit) = opts.frames {
            if frame_idx >= limit {
                break;
            }
        }

        // Advance virtual simulator time between frames for smooth deterministic animation.
        if *kind == TransportKind::Sim {
            let _ = controller
                .exec_text(&format!("sim tick {step_ms}ms"))
                .await?;
        }

        // Sleep in interactive mode or when polling live hardware/WS hub.
        let should_sleep = opts.frames.is_none() || *kind != TransportKind::Sim;
        if should_sleep {
            tokio::time::sleep(Duration::from_millis(step_ms)).await;
        } else {
            // Finite simulator runs can otherwise render every frame without polling Ctrl-C.
            tokio::task::yield_now().await;
        }
    }

    Ok(())
}

/// Render one complete frame of the giant glowing bulb + 3×3 LED board + telemetry HUD.
pub fn render_dashboard(
    state: &BulbState,
    telemetry: &DeviceTelemetry,
    frame: &[Rgbw; LED_COUNT],
    kind: TransportKind,
    plain: bool,
    frame_progress: Option<(usize, usize)>,
) -> String {
    let mut out = String::with_capacity(2048);

    // Header
    let pwr_tag = if telemetry.is_sleeping {
        "DEEP SLEEP"
    } else if state.power {
        "ON"
    } else {
        "OFF"
    };
    let progress = frame_progress
        .map(|(cur, tot)| format!("  [frame {cur}/{tot}]"))
        .unwrap_or_default();

    if plain {
        out.push_str(&format!(
            "=== {} ({kind}) [{}] ==={progress}\n",
            state.name, pwr_tag
        ));
    } else {
        out.push_str(&format!(
            "\x1b[1m=== {} ({kind}) [{}] ===\x1b[0m{progress}\x1b[K\n",
            state.name, pwr_tag
        ));
    }

    // Build giant glowing bulb lines (10 lines) & 3x3 LED board lines (10 lines) side by side.
    let bulb_lines = render_giant_bulb(frame, plain);
    let board_lines = render_led_board(frame, plain);

    for i in 0..bulb_lines.len().max(board_lines.len()) {
        let left = bulb_lines
            .get(i)
            .map(String::as_str)
            .unwrap_or("                   ");
        let right = board_lines.get(i).map(String::as_str).unwrap_or("");
        if plain {
            out.push_str(&format!("  {left}   {right}\n"));
        } else {
            out.push_str(&format!("  {left}   {right}\x1b[K\n"));
        }
    }

    // Telemetry & status footer
    let bri_pct = ((state.brightness as u16 * 100 + 127) / 255) as u8;
    let mode_str = format_mode_brief(&state.mode);
    let batt_bar = format_battery_bar(telemetry.battery_pct, telemetry.charging, plain);
    let runtime_str = format_runtime(telemetry.estimated_runtime_mins, telemetry.is_sleeping);
    let sleep_str = format_sleep_status(state, telemetry);
    let clock_str = if telemetry.clock_synced {
        format!(
            "{:02}:{:02}",
            (telemetry.local_minute_of_day / 60) % 24,
            telemetry.local_minute_of_day % 60
        )
    } else {
        "unsynced".to_string()
    };
    let preset_str = state
        .active_preset
        .map(|slot| format!("  |  Preset: #{}", slot + 1))
        .unwrap_or_default();
    let led_ma = estimate_led_current_ma(frame);
    let (avg_r, avg_g, avg_b) = average_srgb(frame);

    let line1 = format!(
        "  Mode: {mode_str}  |  Bri: {bri_pct}% ({})  |  Avg RGB: #{avg_r:02x}{avg_g:02x}{avg_b:02x}",
        state.brightness
    );
    let line2 = format!(
        "  Batt: {batt_bar} {:>3}% ({}mV)  |  Draw: {:>3}mA (LED {:>3}/{}mA)  |  Est: {runtime_str}",
        telemetry.battery_pct,
        telemetry.battery_mv,
        telemetry.estimated_ma,
        led_ma,
        state.power_limit_ma
    );
    let line3 = format!(
        "  Sleep: {sleep_str}  |  Clock: {clock_str}{preset_str}  |  Uptime: {}s  |  FW: v{}.{}.{}",
        telemetry.uptime_secs, telemetry.fw_major, telemetry.fw_minor, telemetry.fw_patch
    );

    if plain {
        out.push_str(&format!("{line1}\n{line2}\n{line3}\n"));
    } else {
        out.push_str(&format!("{line1}\x1b[K\n{line2}\x1b[K\n{line3}\x1b[K\n"));
    }

    out
}

/// Draw a 10-row glowing Christmas/Edison bulb silhouette colored spatially by the 3×3 LED rows.
fn render_giant_bulb(frame: &[Rgbw; LED_COUNT], plain: bool) -> Vec<String> {
    // Pattern rows: '.' = outer background, '0'/'1'/'2' = LED column on the row's y-slice,
    // outline characters draw the glass & Edison screw base.
    struct BulbRow {
        y: u8,
        template: &'static str,
    }

    let dome_rows = [
        BulbRow {
            y: 0,
            template: "     .-------.     ",
        },
        BulbRow {
            y: 0,
            template: "   .'001111122'.   ",
        },
        BulbRow {
            y: 0,
            template: "  /0000111112222\\  ",
        },
        BulbRow {
            y: 1,
            template: " |000001111122222| ",
        },
        BulbRow {
            y: 1,
            template: " |000001111122222| ",
        },
        BulbRow {
            y: 2,
            template: "  \\0000111112222/  ",
        },
        BulbRow {
            y: 2,
            template: "   '.001111122.'   ",
        },
    ];

    let mut lines = Vec::with_capacity(10);

    for row in &dome_rows {
        let mut s = String::new();
        for ch in row.template.chars() {
            match ch {
                '0' | '1' | '2' => {
                    let x = (ch as u8) - b'0';
                    let idx = xy_to_index(x, row.y).unwrap_or(4);
                    let (r, g, b) = frame[idx].to_srgb_preview();
                    if plain {
                        s.push(luma_ascii(r, g, b));
                    } else {
                        s.push_str(&format!("\x1b[48;2;{r};{g};{b}m \x1b[0m"));
                    }
                }
                other => s.push(other),
            }
        }
        lines.push(s);
    }

    // Edison screw base (3 rows)
    if plain {
        lines.push("     |=======|     ".to_string());
        lines.push("     |=======|     ".to_string());
        lines.push("      \\_____/      ".to_string());
    } else {
        lines.push(
            "     \x1b[48;2;92;96;104m\x1b[38;2;210;214;220m|=======|\x1b[0m     ".to_string(),
        );
        lines.push(
            "     \x1b[48;2;74;78;86m\x1b[38;2;190;194;200m|=======|\x1b[0m     ".to_string(),
        );
        lines.push("      \x1b[38;2;130;134;142m\\_____/\x1b[0m      ".to_string());
    }

    lines
}

/// Draw the physical 3×3 LED board (`LED1..LED9`) aligned to `docs/protocol.md` coordinates.
fn render_led_board(frame: &[Rgbw; LED_COUNT], plain: bool) -> Vec<String> {
    let mut lines = Vec::with_capacity(10);
    lines.push("3x3 SK6812RGBW Board (Top-Left LED1 .. Bot-Right LED9):".to_string());

    for y in 0..GRID_HEIGHT as u8 {
        let mut swatch_row = String::new();
        let mut hex_row = String::new();
        for x in 0..GRID_WIDTH as u8 {
            if x > 0 {
                swatch_row.push_str("  ");
                hex_row.push_str("  ");
            }
            let idx = xy_to_index(x, y).unwrap_or(0);
            let c = frame[idx];
            let des = index_to_designator(idx).unwrap_or("LED?");
            let (r, g, b) = c.to_srgb_preview();

            if plain {
                let gch = luma_ascii(r, g, b);
                swatch_row.push_str(&format!("[{des}:{gch}{gch}{gch}{gch}]"));
            } else {
                let fg = contrasting_fg(r, g, b);
                swatch_row.push_str(&format!(
                    "\x1b[48;2;{r};{g};{b}m\x1b[38;2;{fg};{fg};{fg}m  {des}[{idx}]  \x1b[0m"
                ));
            }
            hex_row.push_str(&format!("#{:02x}{:02x}{:02x}+w{:02x}", c.r, c.g, c.b, c.w));
        }
        lines.push(swatch_row);
        lines.push(hex_row);
    }

    lines
}

fn format_battery_bar(pct: u8, charging: bool, plain: bool) -> String {
    let filled = ((pct as usize) * 10 + 50) / 100;
    let filled = filled.min(10);
    let empty = 10 - filled;
    let chg = if charging { " CHG" } else { "" };

    if plain {
        format!("[{}{}{}]{chg}", "#".repeat(filled), "-".repeat(empty), "")
    } else {
        let (r, g, b) = if pct >= 50 {
            (48, 210, 96)
        } else if pct >= 20 {
            (245, 190, 35)
        } else {
            (235, 65, 55)
        };
        format!(
            "[\x1b[38;2;{r};{g};{b}m{}\x1b[0m{}]{chg}",
            "#".repeat(filled),
            "-".repeat(empty)
        )
    }
}

fn format_runtime(mins: u16, is_sleeping: bool) -> String {
    if is_sleeping || mins == u16::MAX {
        return "SLEEP".to_string();
    }
    let h = mins / 60;
    let m = mins % 60;
    if h > 0 {
        format!("{h}h {m:02}m")
    } else {
        format!("{m}m")
    }
}

fn format_sleep_status(state: &BulbState, t: &DeviceTelemetry) -> String {
    if t.is_sleeping {
        return "sleeping".to_string();
    }
    let sched = state.sleep.schedule.enabled.then(|| {
        format!(
            "sched {:02}:{:02}-{:02}:{:02}",
            state.sleep.schedule.on_minute / 60,
            state.sleep.schedule.on_minute % 60,
            state.sleep.schedule.off_minute / 60,
            state.sleep.schedule.off_minute % 60
        )
    });
    if t.sleep_remaining_secs > 0 {
        let m = t.sleep_remaining_secs / 60;
        let s = t.sleep_remaining_secs % 60;
        return match sched {
            Some(sc) => format!("timer {m}m {s:02}s ({sc})"),
            None => format!("timer {m}m {s:02}s"),
        };
    }
    sched.unwrap_or_else(|| "off".to_string())
}

fn average_srgb(frame: &[Rgbw; LED_COUNT]) -> (u8, u8, u8) {
    let (mut sr, mut sg, mut sb) = (0u32, 0u32, 0u32);
    for px in frame {
        let (r, g, b) = px.to_srgb_preview();
        sr += r as u32;
        sg += g as u32;
        sb += b as u32;
    }
    let n = LED_COUNT as u32;
    ((sr / n) as u8, (sg / n) as u8, (sb / n) as u8)
}

fn luma_ascii(r: u8, g: u8, b: u8) -> char {
    const RAMP: &[u8] = b" .:-=+*#%@";
    let luma = (r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000;
    let idx = ((luma as usize) * (RAMP.len() - 1) + 127) / 255;
    RAMP[idx.min(RAMP.len() - 1)] as char
}

fn contrasting_fg(r: u8, g: u8, b: u8) -> u8 {
    let luma = (r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000;
    if luma > 140 {
        16
    } else {
        245
    }
}
