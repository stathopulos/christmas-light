//! Compact binary BLE GATT wire protocol shared between ESP32-C3 firmware and all client apps.
//!
//! Codecs use caller-provided buffers without heap allocation. A write needs an ATT MTU
//! of at least the encoded length plus three bytes, regardless of [`MAX_PACKET_LEN`].

use core::fmt;

use crate::color::Rgbw;
use crate::hardware::LED_COUNT;
use crate::state::{
    BuiltinPattern, BulbName, BulbState, CustomPattern, CustomStop, DailySchedule, DeviceTelemetry,
    LightMode, PaintMotion, PatternParams, SleepConfig, TransitionMode, MAX_CUSTOM_STOPS,
    MAX_NAME_LEN, PRESET_COUNT,
};

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

/// Protocol wire version byte (`1`).
pub const PROTOCOL_VERSION: u8 = 1;

/// Maximum encoded size of any single GATT command or state payload.
pub const MAX_PACKET_LEN: usize = 128;

/// Primary BLE GATT Service UUID for the Rechargeable RGB Christmas Bulb.
pub const SERVICE_UUID: &str = "c1050001-b01b-4c48-9a54-786d61730001";
/// Command Characteristic UUID (Write / WriteWithoutResponse).
pub const CHAR_COMMAND_UUID: &str = "c1050002-b01b-4c48-9a54-786d61730001";
/// Bulb State Characteristic UUID (Read / Notify).
pub const CHAR_STATE_UUID: &str = "c1050003-b01b-4c48-9a54-786d61730001";
/// Device Telemetry Characteristic UUID (Read / Notify).
pub const CHAR_TELEMETRY_UUID: &str = "c1050004-b01b-4c48-9a54-786d61730001";
/// Live Frame Preview Characteristic UUID (Read / Notify — 36-byte `[Rgbw; 9]`).
pub const CHAR_FRAME_UUID: &str = "c1050005-b01b-4c48-9a54-786d61730001";

/// Big-endian 128-bit UUID bytes for firmware BLE stacks (e.g. `trouble-host` / `esp-hal`).
pub const SERVICE_UUID_BYTES: [u8; 16] = [
    0xc1, 0x05, 0x00, 0x01, 0xb0, 0x1b, 0x4c, 0x48, 0x9a, 0x54, 0x78, 0x6d, 0x61, 0x73, 0x00, 0x01,
];
pub const CHAR_COMMAND_UUID_BYTES: [u8; 16] = [
    0xc1, 0x05, 0x00, 0x02, 0xb0, 0x1b, 0x4c, 0x48, 0x9a, 0x54, 0x78, 0x6d, 0x61, 0x73, 0x00, 0x01,
];
pub const CHAR_STATE_UUID_BYTES: [u8; 16] = [
    0xc1, 0x05, 0x00, 0x03, 0xb0, 0x1b, 0x4c, 0x48, 0x9a, 0x54, 0x78, 0x6d, 0x61, 0x73, 0x00, 0x01,
];
pub const CHAR_TELEMETRY_UUID_BYTES: [u8; 16] = [
    0xc1, 0x05, 0x00, 0x04, 0xb0, 0x1b, 0x4c, 0x48, 0x9a, 0x54, 0x78, 0x6d, 0x61, 0x73, 0x00, 0x01,
];
pub const CHAR_FRAME_UUID_BYTES: [u8; 16] = [
    0xc1, 0x05, 0x00, 0x05, 0xb0, 0x1b, 0x4c, 0x48, 0x9a, 0x54, 0x78, 0x6d, 0x61, 0x73, 0x00, 0x01,
];

/// Binary encoding/decoding error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolError {
    BufferTooSmall,
    UnexpectedEof,
    UnsupportedVersion(u8),
    InvalidOpcode(u8),
    InvalidValue,
    InvalidUtf8,
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BufferTooSmall => f.write_str("output buffer too small"),
            Self::UnexpectedEof => f.write_str("unexpected end of packet"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported protocol version {v}"),
            Self::InvalidOpcode(op) => write!(f, "invalid opcode 0x{op:02x}"),
            Self::InvalidValue => f.write_str("invalid field value"),
            Self::InvalidUtf8 => f.write_str("invalid UTF-8 string"),
        }
    }
}

/// Control commands sent from any client (CLI, Web BLE, iOS) to the bulb over `CHAR_COMMAND_UUID`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(tag = "cmd", rename_all = "snake_case"))]
pub enum Command {
    SetPower {
        on: bool,
    },
    SetBrightness {
        brightness: u8,
    },
    SetSolidColor {
        color: Rgbw,
    },
    SetBuiltinPattern {
        pattern: BuiltinPattern,
        params: PatternParams,
    },
    SetCustomPattern {
        custom: CustomPattern,
    },
    SetSleepConfig {
        sleep: SleepConfig,
    },
    SleepNow {
        fade_out_secs: u16,
    },
    Wake,
    SyncClock {
        local_minute_of_day: u16,
        unix_secs: u64,
    },
    SetName {
        name: BulbName,
    },
    SavePreset {
        slot: u8,
    },
    RecallPreset {
        slot: u8,
    },
    Identify,
    SetPowerLimit {
        limit_ma: u16,
    },
    SetBatteryCapacity {
        capacity_mah: u16,
    },
    RequestState,
}

mod opcodes {
    pub const SET_POWER: u8 = 0x01;
    pub const SET_BRIGHTNESS: u8 = 0x02;
    pub const SET_SOLID_COLOR: u8 = 0x03;
    pub const SET_BUILTIN_PATTERN: u8 = 0x04;
    pub const SET_CUSTOM_PATTERN: u8 = 0x05;
    pub const SET_SLEEP_CONFIG: u8 = 0x06;
    pub const SLEEP_NOW: u8 = 0x07;
    pub const WAKE: u8 = 0x08;
    pub const SYNC_CLOCK: u8 = 0x09;
    pub const SET_NAME: u8 = 0x0A;
    pub const SAVE_PRESET: u8 = 0x0B;
    pub const RECALL_PRESET: u8 = 0x0C;
    pub const IDENTIFY: u8 = 0x0D;
    pub const SET_POWER_LIMIT: u8 = 0x0E;
    pub const SET_BATTERY_CAPACITY: u8 = 0x0F;
    pub const REQUEST_STATE: u8 = 0x10;
}

struct Writer<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> Writer<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn push_u8(&mut self, v: u8) -> Result<(), ProtocolError> {
        if self.pos >= self.buf.len() {
            return Err(ProtocolError::BufferTooSmall);
        }
        self.buf[self.pos] = v;
        self.pos += 1;
        Ok(())
    }

    fn push_u16(&mut self, v: u16) -> Result<(), ProtocolError> {
        self.push_bytes(&v.to_le_bytes())
    }

    fn push_u32(&mut self, v: u32) -> Result<(), ProtocolError> {
        self.push_bytes(&v.to_le_bytes())
    }

    fn push_u64(&mut self, v: u64) -> Result<(), ProtocolError> {
        self.push_bytes(&v.to_le_bytes())
    }

    fn push_bytes(&mut self, src: &[u8]) -> Result<(), ProtocolError> {
        if self.pos + src.len() > self.buf.len() {
            return Err(ProtocolError::BufferTooSmall);
        }
        self.buf[self.pos..self.pos + src.len()].copy_from_slice(src);
        self.pos += src.len();
        Ok(())
    }

    fn push_rgbw(&mut self, c: Rgbw) -> Result<(), ProtocolError> {
        self.push_bytes(&[c.r, c.g, c.b, c.w])
    }

    fn push_params(&mut self, p: &PatternParams) -> Result<(), ProtocolError> {
        self.push_u8(p.speed)?;
        self.push_u8(p.intensity)?;
        self.push_rgbw(p.primary)?;
        self.push_rgbw(p.secondary)
    }

    fn push_custom(&mut self, custom: &CustomPattern) -> Result<(), ProtocolError> {
        match *custom {
            CustomPattern::Sequence {
                stops,
                len,
                transition,
                speed,
            } => {
                let count = len as usize;
                if !(1..=MAX_CUSTOM_STOPS).contains(&count) {
                    return Err(ProtocolError::InvalidValue);
                }
                self.push_u8(0)?;
                self.push_u8(transition as u8)?;
                self.push_u8(speed)?;
                self.push_u8(count as u8)?;
                let mut i = 0;
                while i < count {
                    self.push_rgbw(stops[i].color)?;
                    self.push_u16(stops[i].duration_ds)?;
                    i += 1;
                }
                Ok(())
            }
            CustomPattern::Paint3x3 {
                leds,
                motion,
                speed,
            } => {
                self.push_u8(1)?;
                self.push_u8(motion as u8)?;
                self.push_u8(speed)?;
                let mut i = 0;
                while i < LED_COUNT {
                    self.push_rgbw(leds[i])?;
                    i += 1;
                }
                Ok(())
            }
        }
    }

    fn push_mode(&mut self, mode: &LightMode) -> Result<(), ProtocolError> {
        match mode {
            LightMode::Solid { color } => {
                self.push_u8(0)?;
                self.push_rgbw(*color)
            }
            LightMode::Builtin { pattern, params } => {
                self.push_u8(1)?;
                self.push_u8(pattern.id())?;
                self.push_params(params)
            }
            LightMode::Custom { custom } => {
                self.push_u8(2)?;
                self.push_custom(custom)
            }
            LightMode::Unknown => Err(ProtocolError::InvalidValue),
        }
    }

    fn push_sleep(&mut self, s: &SleepConfig) -> Result<(), ProtocolError> {
        if s.schedule.on_minute >= 1440 || s.schedule.off_minute >= 1440 {
            return Err(ProtocolError::InvalidValue);
        }
        self.push_u16(s.timer_mins)?;
        self.push_u16(s.fade_out_secs)?;
        let flags = (u8::from(s.schedule.enabled)) | (u8::from(s.wake_on_button) << 1);
        self.push_u8(flags)?;
        self.push_u16(s.schedule.on_minute)?;
        self.push_u16(s.schedule.off_minute)?;
        self.push_u16(s.low_battery_mv)?;
        self.push_u16(s.ble_wake_interval_secs)
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn take_u8(&mut self) -> Result<u8, ProtocolError> {
        if self.pos >= self.buf.len() {
            return Err(ProtocolError::UnexpectedEof);
        }
        let v = self.buf[self.pos];
        self.pos += 1;
        Ok(v)
    }

    fn take_u16(&mut self) -> Result<u16, ProtocolError> {
        let b = self.take_slice(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn take_u32(&mut self) -> Result<u32, ProtocolError> {
        let b = self.take_slice(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn take_u64(&mut self) -> Result<u64, ProtocolError> {
        let b = self.take_slice(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn take_slice(&mut self, len: usize) -> Result<&'a [u8], ProtocolError> {
        if self.pos + len > self.buf.len() {
            return Err(ProtocolError::UnexpectedEof);
        }
        let s = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Ok(s)
    }

    fn take_rgbw(&mut self) -> Result<Rgbw, ProtocolError> {
        let b = self.take_slice(4)?;
        Ok(Rgbw::new(b[0], b[1], b[2], b[3]))
    }

    fn take_params(&mut self) -> Result<PatternParams, ProtocolError> {
        Ok(PatternParams {
            speed: self.take_u8()?,
            intensity: self.take_u8()?,
            primary: self.take_rgbw()?,
            secondary: self.take_rgbw()?,
        })
    }

    fn take_custom(&mut self) -> Result<CustomPattern, ProtocolError> {
        match self.take_u8()? {
            0 => {
                let transition =
                    TransitionMode::from_u8(self.take_u8()?).ok_or(ProtocolError::InvalidValue)?;
                let speed = self.take_u8()?;
                let len = self.take_u8()?;
                if len == 0 || (len as usize) > MAX_CUSTOM_STOPS {
                    return Err(ProtocolError::InvalidValue);
                }
                let mut stops = [CustomStop::default(); MAX_CUSTOM_STOPS];
                let mut i = 0usize;
                while i < len as usize {
                    stops[i] = CustomStop {
                        color: self.take_rgbw()?,
                        duration_ds: self.take_u16()?,
                    };
                    i += 1;
                }
                Ok(CustomPattern::Sequence {
                    stops,
                    len,
                    transition,
                    speed,
                })
            }
            1 => {
                let motion =
                    PaintMotion::from_u8(self.take_u8()?).ok_or(ProtocolError::InvalidValue)?;
                let speed = self.take_u8()?;
                let mut leds = [Rgbw::BLACK; LED_COUNT];
                let mut i = 0;
                while i < LED_COUNT {
                    leds[i] = self.take_rgbw()?;
                    i += 1;
                }
                Ok(CustomPattern::Paint3x3 {
                    leds,
                    motion,
                    speed,
                })
            }
            _ => Err(ProtocolError::InvalidValue),
        }
    }

    /// Read a mode, even one that only a newer version knows.
    fn take_mode(&mut self) -> Result<LightMode, ProtocolError> {
        let start = self.pos;
        match self.take_known_mode() {
            Err(ProtocolError::InvalidValue) => {
                self.pos = start;
                self.skip_mode()?;
                Ok(LightMode::Unknown)
            }
            result => result,
        }
    }

    /// Step over a mode by the layout rules in `docs/protocol.md`, without knowing what it means.
    fn skip_mode(&mut self) -> Result<(), ProtocolError> {
        const RGBW: usize = 4;
        const MAX_MODE_BYTES: usize = 54;
        let start = self.pos;
        let rest = match self.take_u8()? {
            // Solid
            0 => RGBW,
            // Builtin: pattern, speed, intensity and two colors
            1 => 3 + 2 * RGBW,
            2 => match self.take_u8()? {
                // Sequence: transition, speed, count, then a color and duration per stop
                0 => {
                    self.take_slice(2)?;
                    let count = usize::from(self.take_u8()?);
                    if count == 0 || count > MAX_CUSTOM_STOPS {
                        return Err(ProtocolError::InvalidValue);
                    }
                    count * (RGBW + 2)
                }
                // Paint: motion, speed and nine colors
                1 => 2 + LED_COUNT * RGBW,
                _ => self.take_u8()?.into(),
            },
            // Every kind added after these starts with the length of its body.
            _ => self.take_u8()?.into(),
        };
        self.take_slice(rest)?;
        if self.pos - start > MAX_MODE_BYTES {
            return Err(ProtocolError::InvalidValue);
        }
        Ok(())
    }

    fn take_known_mode(&mut self) -> Result<LightMode, ProtocolError> {
        match self.take_u8()? {
            0 => Ok(LightMode::Solid {
                color: self.take_rgbw()?,
            }),
            1 => {
                let pattern =
                    BuiltinPattern::from_u8(self.take_u8()?).ok_or(ProtocolError::InvalidValue)?;
                let params = self.take_params()?;
                Ok(LightMode::Builtin { pattern, params })
            }
            2 => Ok(LightMode::Custom {
                custom: self.take_custom()?,
            }),
            _ => Err(ProtocolError::InvalidValue),
        }
    }

    fn take_sleep(&mut self) -> Result<SleepConfig, ProtocolError> {
        let timer_mins = self.take_u16()?;
        let fade_out_secs = self.take_u16()?;
        let flags = self.take_u8()?;
        let on_minute = self.take_u16()?;
        let off_minute = self.take_u16()?;
        let low_battery_mv = self.take_u16()?;
        let ble_wake_interval_secs = self.take_u16()?;
        if on_minute >= 1440 || off_minute >= 1440 {
            return Err(ProtocolError::InvalidValue);
        }
        Ok(SleepConfig {
            timer_mins,
            fade_out_secs,
            schedule: DailySchedule {
                enabled: (flags & 0x01) != 0,
                on_minute,
                off_minute,
            },
            low_battery_mv,
            wake_on_button: (flags & 0x02) != 0,
            ble_wake_interval_secs,
        })
    }
}

/// Encode a `Command` into `out` and return the number of bytes written.
pub fn encode_command(cmd: &Command, out: &mut [u8]) -> Result<usize, ProtocolError> {
    let mut w = Writer::new(out);
    w.push_u8(PROTOCOL_VERSION)?;
    match cmd {
        Command::SetPower { on } => {
            w.push_u8(opcodes::SET_POWER)?;
            w.push_u8(u8::from(*on))?;
        }
        Command::SetBrightness { brightness } => {
            w.push_u8(opcodes::SET_BRIGHTNESS)?;
            w.push_u8(*brightness)?;
        }
        Command::SetSolidColor { color } => {
            w.push_u8(opcodes::SET_SOLID_COLOR)?;
            w.push_rgbw(*color)?;
        }
        Command::SetBuiltinPattern { pattern, params } => {
            w.push_u8(opcodes::SET_BUILTIN_PATTERN)?;
            w.push_u8(pattern.id())?;
            w.push_params(params)?;
        }
        Command::SetCustomPattern { custom } => {
            w.push_u8(opcodes::SET_CUSTOM_PATTERN)?;
            w.push_custom(custom)?;
        }
        Command::SetSleepConfig { sleep } => {
            w.push_u8(opcodes::SET_SLEEP_CONFIG)?;
            w.push_sleep(sleep)?;
        }
        Command::SleepNow { fade_out_secs } => {
            w.push_u8(opcodes::SLEEP_NOW)?;
            w.push_u16(*fade_out_secs)?;
        }
        Command::Wake => {
            w.push_u8(opcodes::WAKE)?;
        }
        Command::SyncClock {
            local_minute_of_day,
            unix_secs,
        } => {
            if *local_minute_of_day >= 1440 {
                return Err(ProtocolError::InvalidValue);
            }
            w.push_u8(opcodes::SYNC_CLOCK)?;
            w.push_u16(*local_minute_of_day)?;
            w.push_u64(*unix_secs)?;
        }
        Command::SetName { name } => {
            w.push_u8(opcodes::SET_NAME)?;
            let b = name.as_bytes();
            w.push_u8(b.len() as u8)?;
            w.push_bytes(b)?;
        }
        Command::SavePreset { slot } => {
            if (*slot as usize) >= PRESET_COUNT {
                return Err(ProtocolError::InvalidValue);
            }
            w.push_u8(opcodes::SAVE_PRESET)?;
            w.push_u8(*slot)?;
        }
        Command::RecallPreset { slot } => {
            if (*slot as usize) >= PRESET_COUNT {
                return Err(ProtocolError::InvalidValue);
            }
            w.push_u8(opcodes::RECALL_PRESET)?;
            w.push_u8(*slot)?;
        }
        Command::Identify => {
            w.push_u8(opcodes::IDENTIFY)?;
        }
        Command::SetPowerLimit { limit_ma } => {
            w.push_u8(opcodes::SET_POWER_LIMIT)?;
            w.push_u16(*limit_ma)?;
        }
        Command::SetBatteryCapacity { capacity_mah } => {
            w.push_u8(opcodes::SET_BATTERY_CAPACITY)?;
            w.push_u16(*capacity_mah)?;
        }
        Command::RequestState => {
            w.push_u8(opcodes::REQUEST_STATE)?;
        }
    }
    Ok(w.pos)
}

/// Decode a `Command` from raw GATT command characteristic bytes.
pub fn decode_command(input: &[u8]) -> Result<Command, ProtocolError> {
    let mut r = Reader::new(input);
    let ver = r.take_u8()?;
    if ver != PROTOCOL_VERSION {
        return Err(ProtocolError::UnsupportedVersion(ver));
    }
    let op = r.take_u8()?;
    match op {
        opcodes::SET_POWER => Ok(Command::SetPower {
            on: r.take_u8()? != 0,
        }),
        opcodes::SET_BRIGHTNESS => Ok(Command::SetBrightness {
            brightness: r.take_u8()?,
        }),
        opcodes::SET_SOLID_COLOR => Ok(Command::SetSolidColor {
            color: r.take_rgbw()?,
        }),
        opcodes::SET_BUILTIN_PATTERN => {
            let pattern =
                BuiltinPattern::from_u8(r.take_u8()?).ok_or(ProtocolError::InvalidValue)?;
            let params = r.take_params()?;
            Ok(Command::SetBuiltinPattern { pattern, params })
        }
        opcodes::SET_CUSTOM_PATTERN => Ok(Command::SetCustomPattern {
            custom: r.take_custom()?,
        }),
        opcodes::SET_SLEEP_CONFIG => Ok(Command::SetSleepConfig {
            sleep: r.take_sleep()?,
        }),
        opcodes::SLEEP_NOW => Ok(Command::SleepNow {
            fade_out_secs: r.take_u16()?,
        }),
        opcodes::WAKE => Ok(Command::Wake),
        opcodes::SYNC_CLOCK => {
            let local_minute_of_day = r.take_u16()?;
            let unix_secs = r.take_u64()?;
            if local_minute_of_day >= 1440 {
                return Err(ProtocolError::InvalidValue);
            }
            Ok(Command::SyncClock {
                local_minute_of_day,
                unix_secs,
            })
        }
        opcodes::SET_NAME => {
            let len = r.take_u8()? as usize;
            if len > MAX_NAME_LEN {
                return Err(ProtocolError::InvalidValue);
            }
            let raw = r.take_slice(len)?;
            let name = BulbName::from_utf8_bytes(raw).ok_or(ProtocolError::InvalidUtf8)?;
            Ok(Command::SetName { name })
        }
        opcodes::SAVE_PRESET => {
            let slot = r.take_u8()?;
            if (slot as usize) >= PRESET_COUNT {
                return Err(ProtocolError::InvalidValue);
            }
            Ok(Command::SavePreset { slot })
        }
        opcodes::RECALL_PRESET => {
            let slot = r.take_u8()?;
            if (slot as usize) >= PRESET_COUNT {
                return Err(ProtocolError::InvalidValue);
            }
            Ok(Command::RecallPreset { slot })
        }
        opcodes::IDENTIFY => Ok(Command::Identify),
        opcodes::SET_POWER_LIMIT => Ok(Command::SetPowerLimit {
            limit_ma: r.take_u16()?,
        }),
        opcodes::SET_BATTERY_CAPACITY => Ok(Command::SetBatteryCapacity {
            capacity_mah: r.take_u16()?,
        }),
        opcodes::REQUEST_STATE => Ok(Command::RequestState),
        other => Err(ProtocolError::InvalidOpcode(other)),
    }
}

/// Encode a light mode as in a state packet. Firmware saves its presets in this form.
pub fn encode_mode(mode: &LightMode, out: &mut [u8]) -> Result<usize, ProtocolError> {
    let mut w = Writer::new(out);
    w.push_mode(mode)?;
    Ok(w.pos)
}

/// Decode the light mode at the start of `input`, and return its length.
pub fn decode_mode(input: &[u8]) -> Result<(LightMode, usize), ProtocolError> {
    let mut r = Reader::new(input);
    let mode = r.take_mode()?;
    Ok((mode, r.pos))
}

/// Length of the light mode at the start of `input`, for a reader that may not know it.
pub fn encoded_mode_len(input: &[u8]) -> Result<usize, ProtocolError> {
    let mut r = Reader::new(input);
    r.skip_mode()?;
    Ok(r.pos)
}

/// Encode `BulbState` into the BLE State characteristic payload.
pub fn encode_state(state: &BulbState, out: &mut [u8]) -> Result<usize, ProtocolError> {
    let mut w = Writer::new(out);
    w.push_u8(PROTOCOL_VERSION)?;
    w.push_u8(u8::from(state.power))?;
    w.push_u8(state.brightness)?;
    w.push_mode(&state.mode)?;
    w.push_sleep(&state.sleep)?;
    if state
        .active_preset
        .is_some_and(|slot| (slot as usize) >= PRESET_COUNT)
    {
        return Err(ProtocolError::InvalidValue);
    }
    w.push_u8(state.active_preset.unwrap_or(0xFF))?;
    w.push_u16(state.power_limit_ma)?;
    w.push_u16(state.battery_capacity_mah)?;
    let nb = state.name.as_bytes();
    w.push_u8(nb.len() as u8)?;
    w.push_bytes(nb)?;
    Ok(w.pos)
}

/// Decode `BulbState` from raw BLE State characteristic bytes.
///
/// A mode from a newer version becomes [`LightMode::Unknown`], and the rest is read as usual.
pub fn decode_state(input: &[u8]) -> Result<BulbState, ProtocolError> {
    let mut r = Reader::new(input);
    let ver = r.take_u8()?;
    if ver != PROTOCOL_VERSION {
        return Err(ProtocolError::UnsupportedVersion(ver));
    }
    let power = r.take_u8()? != 0;
    let brightness = r.take_u8()?;
    let mode = r.take_mode()?;
    let sleep = r.take_sleep()?;
    let preset_raw = r.take_u8()?;
    let active_preset = if preset_raw == 0xFF {
        None
    } else if (preset_raw as usize) < PRESET_COUNT {
        Some(preset_raw)
    } else {
        return Err(ProtocolError::InvalidValue);
    };
    let power_limit_ma = r.take_u16()?;
    let battery_capacity_mah = r.take_u16()?;
    let name_len = r.take_u8()? as usize;
    if name_len > MAX_NAME_LEN {
        return Err(ProtocolError::InvalidValue);
    }
    let name_raw = r.take_slice(name_len)?;
    let name = BulbName::from_utf8_bytes(name_raw).ok_or(ProtocolError::InvalidUtf8)?;
    Ok(BulbState {
        power,
        brightness,
        mode,
        sleep,
        active_preset,
        power_limit_ma,
        battery_capacity_mah,
        name,
    })
}

/// Bytes in an encoded `DeviceTelemetry`.
pub const TELEMETRY_LEN: usize = 27;
/// `None` in the optional telemetry fields.
const UNKNOWN: u16 = u16::MAX;

/// Encode `DeviceTelemetry` into the BLE Telemetry characteristic payload ([`TELEMETRY_LEN`]).
pub fn encode_telemetry(t: &DeviceTelemetry, out: &mut [u8]) -> Result<usize, ProtocolError> {
    let mut w = Writer::new(out);
    w.push_u8(PROTOCOL_VERSION)?;
    w.push_u16(t.battery_mv)?;
    w.push_u8(t.battery_pct)?;
    let flags = u8::from(t.charging)
        | (u8::from(t.is_sleeping) << 1)
        | (u8::from(t.clock_synced) << 2)
        | (u8::from(t.standby_runtime) << 3);
    w.push_u8(flags)?;
    w.push_u16(t.estimated_ma)?;
    w.push_u16(t.estimated_runtime_mins)?;
    w.push_u32(t.uptime_secs)?;
    w.push_u32(t.sleep_remaining_secs)?;
    w.push_u16(t.local_minute_of_day)?;
    w.push_u8(t.fw_major)?;
    w.push_u8(t.fw_minor)?;
    w.push_u8(t.fw_patch)?;
    w.push_u8(t.hw_rev)?;
    for value in [t.charge_ma, t.full_in_mins] {
        w.push_u16(value.unwrap_or(UNKNOWN))?;
    }
    Ok(w.pos)
}

/// Decode `DeviceTelemetry` from raw BLE Telemetry characteristic bytes.
///
/// Firmware before the charging fields sends 23 bytes, which leaves them `None`. Bytes after the
/// known fields are ignored, so newer firmware can add more.
pub fn decode_telemetry(input: &[u8]) -> Result<DeviceTelemetry, ProtocolError> {
    let mut r = Reader::new(input);
    let ver = r.take_u8()?;
    if ver != PROTOCOL_VERSION {
        return Err(ProtocolError::UnsupportedVersion(ver));
    }
    let battery_mv = r.take_u16()?;
    let battery_pct = r.take_u8()?;
    let flags = r.take_u8()?;
    let estimated_ma = r.take_u16()?;
    let estimated_runtime_mins = r.take_u16()?;
    let uptime_secs = r.take_u32()?;
    let sleep_remaining_secs = r.take_u32()?;
    let local_minute_of_day = r.take_u16()?;
    let fw_major = r.take_u8()?;
    let fw_minor = r.take_u8()?;
    let fw_patch = r.take_u8()?;
    let hw_rev = r.take_u8()?;
    let mut optional = [None; 2];
    if r.pos < input.len() {
        for value in &mut optional {
            *value = Some(r.take_u16()?).filter(|&v| v != UNKNOWN);
        }
    }
    let [charge_ma, full_in_mins] = optional;
    Ok(DeviceTelemetry {
        battery_mv,
        battery_pct,
        charging: (flags & 0x01) != 0,
        is_sleeping: (flags & 0x02) != 0,
        clock_synced: (flags & 0x04) != 0,
        estimated_ma,
        estimated_runtime_mins,
        standby_runtime: flags & 8 != 0,
        uptime_secs,
        sleep_remaining_secs,
        local_minute_of_day,
        fw_major,
        fw_minor,
        fw_patch,
        hw_rev,
        charge_ma,
        full_in_mins,
    })
}

/// Encode a 9-LED frame into 36 bytes (`[R, G, B, W] * 9`).
pub fn encode_frame(frame: &[Rgbw; LED_COUNT], out: &mut [u8]) -> Result<usize, ProtocolError> {
    let mut w = Writer::new(out);
    let mut i = 0;
    while i < LED_COUNT {
        w.push_rgbw(frame[i])?;
        i += 1;
    }
    Ok(w.pos)
}

/// Decode a 36-byte frame characteristic payload back into `[Rgbw; 9]`.
pub fn decode_frame(input: &[u8]) -> Result<[Rgbw; LED_COUNT], ProtocolError> {
    let mut r = Reader::new(input);
    let mut out = [Rgbw::BLACK; LED_COUNT];
    let mut i = 0;
    while i < LED_COUNT {
        out[i] = r.take_rgbw()?;
        i += 1;
    }
    Ok(out)
}
