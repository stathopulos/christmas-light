//! High-level typed controller wrapping any `Box<dyn BulbTransport>`.

use bulb_core::text_cmd::{
    bytes_to_hex, format_frame_grid, format_status, parse_text_command, TextAction, TextResult,
    HELP_TEXT,
};
use bulb_core::{
    decode_frame, decode_state, decode_telemetry, encode_command, BuiltinPattern, BulbState,
    Command, DeviceTelemetry, PatternEngine, PatternParams, Rgbw, LED_COUNT, MAX_PACKET_LEN,
};
use chrono::{Local, Timelike};

use crate::error::BulbError;
use crate::transport::{BulbDeviceInfo, BulbTransport, TransportKind};

/// High-level typed client for controlling any Christmas Bulb over Sim, BLE, or WebSocket.
pub struct BulbController {
    transport: Box<dyn BulbTransport>,
}

impl BulbController {
    /// Wrap a transport and automatically synchronize the bulb's local wall clock (`SyncClock`).
    pub async fn connect(transport: Box<dyn BulbTransport>) -> Result<Self, BulbError> {
        let controller = Self { transport };
        controller.sync_clock_now().await?;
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

    /// Sync the host's current local time (`local_minute_of_day` + `unix_secs`) to the bulb.
    pub async fn sync_clock_now(&self) -> Result<String, BulbError> {
        self.send_command(&Self::local_clock_command()).await
    }

    /// Initialize a simulator or a connected bulb with the host's wall clock.
    pub fn local_clock_command() -> Command {
        let now = Local::now();
        let local_minute_of_day = (now.hour() * 60 + now.minute()) as u16;
        let unix_secs = now.timestamp().max(0) as u64;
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
        let action = parse_text_command(line, &current_state).map_err(BulbError::Command)?;

        match action {
            TextAction::Help => {
                let telemetry = self.read_telemetry().await?;
                let frame = self
                    .read_frame_or_render(&current_state, &telemetry)
                    .await?;
                Ok(TextResult {
                    ok: true,
                    message: HELP_TEXT.to_string(),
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
                let frame = self.read_frame().await?;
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
            Err(_) if self.transport.info().kind == TransportKind::Ble => {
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
