//! High-level typed controller wrapping any `Box<dyn BulbTransport>`.

use bulb_core::text_cmd::{
    bytes_to_hex, execute_text_on_sim, format_frame_grid, format_status, parse_text_command,
    TextAction, TextResult, HELP_TEXT,
};
use bulb_core::{
    decode_frame, decode_state, decode_telemetry, encode_command, BuiltinPattern, BulbState,
    Command, DeviceTelemetry, PatternEngine, Rgbw, VirtualBulb, LED_COUNT, MAX_PACKET_LEN,
};
use jiff::ZonedDateTime;

use crate::error::BulbError;
use crate::transport::{BulbDeviceInfo, BulbTransport, TransportKind};

const CLIENT_HELP_EXTRA: &str = "\
  clock sync                              Sync bulb RTC to host wall clock";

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

    /// Parse and execute any command from the shared `bulb_core::text_cmd` grammar across
    /// any transport (Sim, BLE, or WebSocket).
    pub async fn exec_text(&self, line: &str) -> Result<TextResult, BulbError> {
        // Parse contextual commands (toggle, sleep edits, paint) inside the local store lock.
        if self.info().kind == TransportKind::Sim {
            if let Some(result) = self.transport.exec_sim_text(line).await? {
                return Ok(result);
            }
        }
        let mut state = self.read_state().await?;
        let action = parse_client_text_command(line, &state).map_err(BulbError::Command)?;

        // A hub knows the contents of its presets and can move its simulated hardware.
        if matches!(
            action,
            TextAction::Presets
                | TextAction::SimTickMs(_)
                | TextAction::SimBatteryMv(_)
                | TextAction::SimCharging(_)
                | TextAction::SimButton
        ) {
            if let Some(result) = self.transport.exec_sim_text(line).await? {
                return Ok(result);
            }
        }

        let command = match action {
            TextAction::Command(cmd) => Some(cmd),
            TextAction::TogglePower => Some(Command::SetPower { on: !state.power }),
            _ => None,
        };
        let mut gatt_hex = None;
        let (telemetry, frame) = if let Some(cmd) = command {
            gatt_hex = Some(self.send_command(&cmd).await?);
            // The write was acknowledged. Retrying a toggle after a failed read
            // could undo it, so distinguish this from a failed command.
            let refreshed = async {
                state = self.read_state().await?;
                self.read_telemetry_and_frame(&state).await
            };
            refreshed.await.map_err(|err| {
                BulbError::Transport(format!(
                    "command sent, but refresh failed ({err}). Check status before retrying"
                ))
            })?
        } else {
            self.read_telemetry_and_frame(&state).await?
        };

        let message = match action {
            TextAction::Help => format!("{HELP_TEXT}\n{CLIENT_HELP_EXTRA}"),
            TextAction::Status | TextAction::Command(_) => format_status(&state, &telemetry),
            TextAction::TogglePower => {
                format!("power -> {}", if state.power { "ON" } else { "OFF" })
            }
            TextAction::Frame => format_frame_grid(&frame),
            TextAction::Patterns => {
                let list: Vec<&str> = BuiltinPattern::ALL.iter().map(|p| p.slug()).collect();
                format!("patterns: {}", list.join(", "))
            }
            TextAction::Presets => {
                let active = state
                    .active_preset
                    .map(|slot| format!("slot {}", slot + 1))
                    .unwrap_or_else(|| "none".to_string());
                format!("presets: active={active} (use 'preset load <1-8>' or 'preset save <1-8>')")
            }
            TextAction::BleInspect(cmd) => {
                let mut buf = [0u8; MAX_PACKET_LEN];
                let n = encode_command(&cmd, &mut buf)?;
                let hex = bytes_to_hex(&buf[..n]);
                let message = format!("gatt ({n} bytes): {hex}");
                gatt_hex = Some(hex);
                message
            }
            TextAction::SimTickMs(_)
            | TextAction::SimBatteryMv(_)
            | TextAction::SimCharging(_)
            | TextAction::SimButton => {
                return Err(BulbError::Command(
                    "simulator controls ('sim ...') are not supported on real BLE hardware".into(),
                ))
            }
        };
        Ok(TextResult {
            ok: true,
            message,
            gatt_hex,
            state,
            telemetry,
            frame,
        })
    }

    async fn read_telemetry_and_frame(
        &self,
        state: &BulbState,
    ) -> Result<(DeviceTelemetry, [Rgbw; LED_COUNT]), BulbError> {
        let telemetry = self.read_telemetry().await?;
        let frame = self.read_frame_or_render(state, &telemetry).await?;
        Ok((telemetry, frame))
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

/// Extend the shared grammar with host-local clock sync, including inside BLE inspection.
pub fn parse_client_text_command(input: &str, current: &BulbState) -> Result<TextAction, String> {
    // Look inside one preview for host clock sync without recursively parsing the line.
    let trimmed = input.trim();
    let preview = trimmed
        .split_once(char::is_whitespace)
        .filter(|(head, _)| head.eq_ignore_ascii_case("ble"))
        .map(|(_, rest)| {
            let rest = rest.trim();
            rest.strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(rest)
        });
    let mut words = preview.unwrap_or(trimmed).split_whitespace();
    let head = words.next().unwrap_or_default();
    if preview.is_some() && head.eq_ignore_ascii_case("ble") {
        return Err("cannot preview another preview".to_string());
    }
    if head.eq_ignore_ascii_case("clock") {
        const USAGE: &str = "usage: clock <HH:MM|sync>";
        let Some(arg) = words.next() else {
            return Err(USAGE.to_string());
        };
        if !arg.eq_ignore_ascii_case("sync") && !arg.eq_ignore_ascii_case("now") {
            return parse_text_command(input, current);
        }
        if words.next().is_some() {
            return Err(USAGE.to_string());
        }
        let clock = BulbController::local_clock_command();
        return Ok(if preview.is_some() {
            TextAction::BleInspect(clock)
        } else {
            TextAction::Command(clock)
        });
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
