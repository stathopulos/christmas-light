//! High-level typed controller wrapping any `Box<dyn BulbTransport>`.

use bulb_core::text_cmd::{
    bytes_to_hex, execute_text_on_sim, format_frame_grid, format_status, parse_text_command,
    TextAction, TextResult, HELP_TEXT,
};
use bulb_core::{
    decode_frame, decode_state, decode_telemetry, encode_command, BuiltinPattern, BulbState,
    Command, DeviceTelemetry, PatternEngine, PatternParams, Rgbw, SleepConfig, VirtualBulb,
    LED_COUNT, MAX_PACKET_LEN,
};
use jiff::ZonedDateTime;

use crate::error::BulbError;
use crate::transport::{BulbDeviceInfo, BulbTransport, TransportKind};

const CLIENT_HELP_EXTRA: &str = "\
  clock sync                              Sync bulb RTC to host wall clock
  sleep fade <0-600s> | sleep button <on|off> | sleep blewake <secs|off>";

/// High-level typed client for controlling any Christmas Bulb over Sim, BLE, or WebSocket.
pub struct BulbController {
    transport: Box<dyn BulbTransport>,
}

impl BulbController {
    /// Wrap a transport and automatically synchronize the bulb's local wall clock (`SyncClock`).
    pub async fn connect(transport: Box<dyn BulbTransport>) -> Result<Self, BulbError> {
        let controller = Self { transport };
        if let Err(err) = controller.sync_clock_now().await {
            let _ = controller.disconnect().await;
            return Err(err);
        }
        Ok(controller)
    }

    /// Wrap a transport without performing an initial `SyncClock` write.
    pub fn from_transport(transport: Box<dyn BulbTransport>) -> Self {
        Self { transport }
    }

    /// Access the underlying transport metadata.
    pub fn info(&self) -> BulbDeviceInfo {
        self.transport.info()
    }

    /// Access a reference to the underlying boxed transport.
    pub fn transport(&self) -> &dyn BulbTransport {
        &*self.transport
    }

    /// Gracefully close the underlying transport connection (e.g. BLE peripheral disconnect).
    pub async fn disconnect(&self) -> Result<(), BulbError> {
        self.transport.disconnect().await
    }

    /// Sync the host's current local time (`local_minute_of_day` + `unix_secs`) to the bulb.
    pub async fn sync_clock_now(&self) -> Result<String, BulbError> {
        self.send_command(&Self::local_clock_command()).await
    }

    /// Initialize a simulator or a connected bulb with the host's wall clock.
    pub fn local_clock_command() -> Command {
        let now = ZonedDateTime::now();
        let local_minute_of_day = now.hour() as u16 * 60 + now.minute() as u16;
        let unix_secs = now.timestamp().as_second().max(0) as u64;
        Command::SyncClock {
            local_minute_of_day,
            unix_secs,
        }
    }

    /// Encode `cmd` using the binary BLE GATT protocol, send it over the transport,
    /// and return the transmitted hex payload.
    pub async fn send_command(&self, cmd: &Command) -> Result<String, BulbError> {
        let mut buf = [0u8; MAX_PACKET_LEN];
        let n = encode_command(cmd, &mut buf)?;
        self.transport.write_gatt_command(&buf[..n]).await?;
        Ok(bytes_to_hex(&buf[..n]))
    }

    /// Read and decode the canonical `BulbState` from `CHAR_STATE_UUID`.
    pub async fn read_state(&self) -> Result<BulbState, BulbError> {
        let raw = self.transport.read_gatt_state().await?;
        Ok(decode_state(&raw)?)
    }

    /// Read and decode live `DeviceTelemetry` from `CHAR_TELEMETRY_UUID`.
    pub async fn read_telemetry(&self) -> Result<DeviceTelemetry, BulbError> {
        let raw = self.transport.read_gatt_telemetry().await?;
        Ok(decode_telemetry(&raw)?)
    }

    /// Read and decode the 9-LED `[Rgbw; 9]` frame from `CHAR_FRAME_UUID`.
    pub async fn read_frame(&self) -> Result<[Rgbw; LED_COUNT], BulbError> {
        let raw = self.transport.read_gatt_frame().await?;
        Ok(decode_frame(&raw)?)
    }

    /// Convenience helper: set power state.
    pub async fn set_power(&self, on: bool) -> Result<String, BulbError> {
        self.send_command(&Command::SetPower { on }).await
    }

    /// Convenience helper: set brightness (`0..=255`).
    pub async fn set_brightness(&self, brightness: u8) -> Result<String, BulbError> {
        self.send_command(&Command::SetBrightness { brightness })
            .await
    }

    /// Convenience helper: set solid RGBW color.
    pub async fn set_solid_color(&self, color: Rgbw) -> Result<String, BulbError> {
        self.send_command(&Command::SetSolidColor { color }).await
    }

    /// Convenience helper: activate a built-in pattern.
    pub async fn set_builtin_pattern(
        &self,
        pattern: BuiltinPattern,
        params: PatternParams,
    ) -> Result<String, BulbError> {
        self.send_command(&Command::SetBuiltinPattern { pattern, params })
            .await
    }

    /// Convenience helper: trigger the locate/identify flash.
    pub async fn identify(&self) -> Result<String, BulbError> {
        self.send_command(&Command::Identify).await
    }

    /// Convenience helper: fade out and sleep immediately.
    pub async fn sleep_now(&self, fade_out_secs: u16) -> Result<String, BulbError> {
        self.send_command(&Command::SleepNow { fade_out_secs })
            .await
    }

    /// Convenience helper: wake from sleep.
    pub async fn wake(&self) -> Result<String, BulbError> {
        self.send_command(&Command::Wake).await
    }

    /// Parse and execute any command from the shared `bulb_core::text_cmd` grammar across
    /// any transport (Sim, BLE, or WebSocket).
    pub async fn exec_text(&self, line: &str) -> Result<TextResult, BulbError> {
        // Parse contextual commands (toggle, sleep edits, paint) inside the local store lock.
        if self.info().kind == TransportKind::Sim {
            if let Some(result) = self.transport.exec_sim_text(line).await? {
                return Ok(result);
            }
        }
        let current_state = self.read_state().await?;
        let action = parse_client_text_command(line, &current_state).map_err(BulbError::Command)?;

        match action {
            TextAction::Help => {
                let telemetry = self.read_telemetry().await?;
                let frame = self
                    .read_frame_or_render(&current_state, &telemetry)
                    .await?;
                Ok(TextResult {
                    ok: true,
                    message: format!("{HELP_TEXT}\n{CLIENT_HELP_EXTRA}"),
                    gatt_hex: None,
                    state: current_state,
                    telemetry,
                    frame,
                })
            }
            TextAction::Status => {
                let telemetry = self.read_telemetry().await?;
                let frame = self
                    .read_frame_or_render(&current_state, &telemetry)
                    .await?;
                Ok(TextResult {
                    ok: true,
                    message: format_status(&current_state, &telemetry),
                    gatt_hex: None,
                    state: current_state,
                    telemetry,
                    frame,
                })
            }
            TextAction::Frame => {
                let telemetry = self.read_telemetry().await?;
                let frame = self
                    .read_frame_or_render(&current_state, &telemetry)
                    .await?;
                Ok(TextResult {
                    ok: true,
                    message: format_frame_grid(&frame),
                    gatt_hex: None,
                    state: current_state,
                    telemetry,
                    frame,
                })
            }
            TextAction::Patterns => {
                let telemetry = self.read_telemetry().await?;
                let frame = self
                    .read_frame_or_render(&current_state, &telemetry)
                    .await?;
                let list: Vec<&str> = BuiltinPattern::ALL.iter().map(|p| p.slug()).collect();
                Ok(TextResult {
                    ok: true,
                    message: format!("patterns: {}", list.join(", ")),
                    gatt_hex: None,
                    state: current_state,
                    telemetry,
                    frame,
                })
            }
            TextAction::Presets => {
                if let Some(res) = self.transport.exec_sim_text(line).await? {
                    return Ok(res);
                }
                let telemetry = self.read_telemetry().await?;
                let frame = self
                    .read_frame_or_render(&current_state, &telemetry)
                    .await?;
                let active = current_state
                    .active_preset
                    .map(|slot| format!("slot {}", slot + 1))
                    .unwrap_or_else(|| "none".to_string());
                Ok(TextResult {
                    ok: true,
                    message: format!(
                        "presets: active={active} (use 'preset load <1-8>' or 'preset save <1-8>')"
                    ),
                    gatt_hex: None,
                    state: current_state,
                    telemetry,
                    frame,
                })
            }
            TextAction::TogglePower => {
                let cmd = Command::SetPower {
                    on: !current_state.power,
                };
                let hex = self.send_command(&cmd).await?;
                let state = self.read_state().await?;
                let telemetry = self.read_telemetry().await?;
                let frame = self.read_frame_or_render(&state, &telemetry).await?;
                Ok(TextResult {
                    ok: true,
                    message: format!("power -> {}", if state.power { "ON" } else { "OFF" }),
                    gatt_hex: Some(hex),
                    state,
                    telemetry,
                    frame,
                })
            }
            TextAction::Command(cmd) => {
                let hex = self.send_command(&cmd).await?;
                let state = self.read_state().await?;
                let telemetry = self.read_telemetry().await?;
                let frame = self.read_frame_or_render(&state, &telemetry).await?;
                Ok(TextResult {
                    ok: true,
                    message: format_status(&state, &telemetry),
                    gatt_hex: Some(hex),
                    state,
                    telemetry,
                    frame,
                })
            }
            TextAction::BleInspect(cmd) => {
                let mut buf = [0u8; MAX_PACKET_LEN];
                let n = encode_command(&cmd, &mut buf)?;
                let hex = bytes_to_hex(&buf[..n]);
                let telemetry = self.read_telemetry().await?;
                let frame = self
                    .read_frame_or_render(&current_state, &telemetry)
                    .await?;
                Ok(TextResult {
                    ok: true,
                    message: format!("gatt ({n} bytes): {hex}"),
                    gatt_hex: Some(hex),
                    state: current_state,
                    telemetry,
                    frame,
                })
            }
            TextAction::SimTickMs(_)
            | TextAction::SimBatteryMv(_)
            | TextAction::SimCharging(_)
            | TextAction::SimButton => match self.transport.exec_sim_text(line).await? {
                Some(res) => Ok(res),
                None => Err(BulbError::Command(
                    "simulator controls ('sim ...') are not supported on real BLE hardware".into(),
                )),
            },
        }
    }

    /// Read the 9-LED frame from `CHAR_FRAME_UUID`, falling back to local `PatternEngine`
    /// rendering on real BLE hardware that omits the optional debug frame characteristic.
    pub async fn read_frame_or_render(
        &self,
        state: &BulbState,
        telemetry: &DeviceTelemetry,
    ) -> Result<[Rgbw; LED_COUNT], BulbError> {
        match self.read_frame().await {
            Ok(frame) => Ok(frame),
            Err(BulbError::MissingFrame) if self.transport.info().kind == TransportKind::Ble => {
                let fade = if telemetry.is_sleeping { 0 } else { 255 };
                Ok(PatternEngine::render_frame(
                    state,
                    (telemetry.uptime_secs as u64) * 1000,
                    false,
                    fade,
                ))
            }
            Err(e) => Err(e),
        }
    }
}

/// Parse a text command line including host-clock and sleep-config client extensions
/// (`clock sync`, `sleep fade`, `sleep button`, `sleep blewake`).
pub fn parse_client_text_command(input: &str, current: &BulbState) -> Result<TextAction, String> {
    let trimmed = input.trim();
    let Some(head) = trimmed.split_whitespace().next() else {
        return parse_text_command(input, current);
    };
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();

    if head.eq_ignore_ascii_case("clock") {
        if tokens.len() == 1 {
            return Err("usage: clock <HH:MM|sync>".to_string());
        }
        if tokens[1].eq_ignore_ascii_case("sync") || tokens[1].eq_ignore_ascii_case("now") {
            if tokens.len() != 2 {
                return Err("usage: clock <HH:MM|sync>".to_string());
            }
            return Ok(TextAction::Command(BulbController::local_clock_command()));
        }
        return parse_text_command(input, current);
    }

    if head.eq_ignore_ascii_case("sleep") {
        if tokens.len() == 1 {
            return Err(
                "usage: sleep <off | now [fade=S] | timer <mins> [fade=S] | fade <0-600s> | schedule <HH:MM> <HH:MM> | schedule off | lowbatt <mV> | button <on|off> | blewake <secs|off>>"
                    .to_string(),
            );
        }
        match tokens[1].to_ascii_lowercase().as_str() {
            "fade" => return parse_sleep_fade(&tokens[2..], &current.sleep),
            "button" | "wakebutton" => return parse_sleep_button(&tokens[2..], &current.sleep),
            "blewake" | "ble-wake" | "wakeinterval" => {
                return parse_sleep_ble_wake(&tokens[2..], &current.sleep)
            }
            _ => return parse_text_command(input, current),
        }
    }

    if head.eq_ignore_ascii_case("ble") {
        let inner = trimmed[head.len()..].trim();
        // Allow a quoted command while preserving quotes inside it, e.g. a bulb name.
        let inner = inner
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .filter(|s| !s.contains('"'))
            .unwrap_or(inner);
        if inner.is_empty() {
            return parse_text_command(input, current);
        }
        return match parse_client_text_command(inner, current)? {
            TextAction::Command(c) => Ok(TextAction::BleInspect(c)),
            TextAction::TogglePower => Ok(TextAction::BleInspect(Command::SetPower {
                on: !current.power,
            })),
            _ => Err("ble inspect requires a control command".to_string()),
        };
    }

    parse_text_command(input, current)
}

/// Execute a text command (including client extensions) against a `VirtualBulb` via GATT bytes.
pub fn execute_text_on_sim_ext(sim: &mut VirtualBulb, input: &str) -> Result<TextResult, String> {
    let action = parse_client_text_command(input, &sim.state)?;
    match action {
        TextAction::Help => Ok(TextResult {
            ok: true,
            message: format!("{HELP_TEXT}\n{CLIENT_HELP_EXTRA}"),
            gatt_hex: None,
            state: sim.state,
            telemetry: sim.telemetry(),
            frame: sim.render_frame(),
        }),
        TextAction::Command(cmd) => {
            let mut buf = [0u8; MAX_PACKET_LEN];
            let n = encode_command(&cmd, &mut buf).map_err(|e| format!("encode error: {e}"))?;
            sim.handle_gatt_write(&buf[..n])
                .map_err(|e| format!("gatt write error: {e}"))?;
            let hex = bytes_to_hex(&buf[..n]);
            let telemetry = sim.telemetry();
            Ok(TextResult {
                ok: true,
                message: format_status(&sim.state, &telemetry),
                gatt_hex: Some(hex),
                state: sim.state,
                telemetry,
                frame: sim.render_frame(),
            })
        }
        TextAction::BleInspect(cmd) => {
            let mut buf = [0u8; MAX_PACKET_LEN];
            let n = encode_command(&cmd, &mut buf).map_err(|e| format!("encode error: {e}"))?;
            let hex = bytes_to_hex(&buf[..n]);
            Ok(TextResult {
                ok: true,
                message: format!("gatt ({n} bytes): {hex}"),
                gatt_hex: Some(hex),
                state: sim.state,
                telemetry: sim.telemetry(),
                frame: sim.render_frame(),
            })
        }
        _ => execute_text_on_sim(sim, input),
    }
}

fn parse_sleep_fade(args: &[&str], current: &SleepConfig) -> Result<TextAction, String> {
    if args.len() != 1 {
        return Err("usage: sleep fade <0-600s>".to_string());
    }
    let raw = args[0].strip_suffix(['s', 'S']).unwrap_or(args[0]);
    let secs: u16 = raw
        .parse()
        .map_err(|_| format!("invalid fade duration '{}' (expected 0..=600s)", args[0]))?;
    if secs > 600 {
        return Err("fade duration must be 0..=600 seconds".to_string());
    }
    let mut cfg = *current;
    cfg.fade_out_secs = secs;
    Ok(TextAction::Command(Command::SetSleepConfig { sleep: cfg }))
}

fn parse_sleep_button(args: &[&str], current: &SleepConfig) -> Result<TextAction, String> {
    if args.len() != 1 {
        return Err("usage: sleep button <on|off>".to_string());
    }
    let enabled = match args[0].to_ascii_lowercase().as_str() {
        "on" | "1" | "true" | "yes" => true,
        "off" | "0" | "false" | "no" => false,
        _ => return Err("usage: sleep button <on|off>".to_string()),
    };
    let mut cfg = *current;
    cfg.wake_on_button = enabled;
    Ok(TextAction::Command(Command::SetSleepConfig { sleep: cfg }))
}

fn parse_sleep_ble_wake(args: &[&str], current: &SleepConfig) -> Result<TextAction, String> {
    if args.len() != 1 {
        return Err("usage: sleep blewake <secs|off>".to_string());
    }
    let secs: u16 = if args[0].eq_ignore_ascii_case("off") {
        0
    } else {
        let raw = args[0].strip_suffix(['s', 'S']).unwrap_or(args[0]);
        raw.parse().map_err(|_| {
            format!(
                "invalid BLE wake interval '{}' (use seconds or 'off')",
                args[0]
            )
        })?
    };
    let mut cfg = *current;
    cfg.ble_wake_interval_secs = secs;
    Ok(TextAction::Command(Command::SetSleepConfig { sleep: cfg }))
}
