//! Core domain state types shared across firmware, CLI, Web BLE, and iOS.

use core::fmt;

use crate::color::Rgbw;
use crate::hardware::{
    DEFAULT_BATTERY_CAPACITY_MAH, DEFAULT_LOW_BATTERY_MV, DEFAULT_POWER_LIMIT_MA, LED_COUNT,
};

#[cfg(feature = "serde")]
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Maximum UTF-8 byte length of a bulb's user-configurable BLE name.
pub const MAX_NAME_LEN: usize = 24;
/// Maximum stops in a custom sequence pattern.
pub const MAX_CUSTOM_STOPS: usize = 8;
/// Number of device preset/favorite slots (`0..8`).
pub const PRESET_COUNT: usize = 8;

/// Fixed-capacity UTF-8 bulb name (zero allocation, `no_std` safe).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct BulbName {
    bytes: [u8; MAX_NAME_LEN],
    len: u8,
}

impl BulbName {
    /// Construct a `BulbName`, truncating cleanly at a UTF-8 character boundary if longer than 24 bytes.
    ///
    /// Surrounding whitespace is never kept, so a name reads the same over BLE, JSON and text.
    pub fn from_str_trunc(s: &str) -> Self {
        let trimmed = s.trim();
        let text = trimmed[..trimmed.floor_char_boundary(MAX_NAME_LEN)].trim_end();
        let mut bytes = [0u8; MAX_NAME_LEN];
        bytes[..text.len()].copy_from_slice(text.as_bytes());
        Self {
            bytes,
            len: text.len() as u8,
        }
    }

    /// Construct from raw UTF-8 bytes (used by binary protocol decoder).
    pub fn from_utf8_bytes(raw: &[u8]) -> Option<Self> {
        if raw.len() > MAX_NAME_LEN {
            return None;
        }
        core::str::from_utf8(raw).ok().map(Self::from_str_trunc)
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len as usize]).unwrap_or("")
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Default for BulbName {
    fn default() -> Self {
        Self::from_str_trunc("Christmas Bulb")
    }
}

impl fmt::Debug for BulbName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("BulbName").field(&self.as_str()).finish()
    }
}

impl fmt::Display for BulbName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(feature = "serde")]
impl Serialize for BulbName {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[cfg(feature = "serde")]
impl<'de> Deserialize<'de> for BulbName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NameVisitor;
        impl<'de> serde::de::Visitor<'de> for NameVisitor {
            type Value = BulbName;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a UTF-8 bulb name string")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(BulbName::from_str_trunc(v))
            }
        }
        deserializer.deserialize_str(NameVisitor)
    }
}

/// Built-in animated lighting patterns rendered identically on bulb firmware and all apps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
#[repr(u8)]
pub enum BuiltinPattern {
    Solid = 0,
    Fire = 1,
    Candle = 2,
    Breathe = 3,
    Twinkle = 4,
    Rainbow = 5,
    Aurora = 6,
    Christmas = 7,
    Snowfall = 8,
}

impl BuiltinPattern {
    pub const ALL: [Self; 9] = [
        Self::Solid,
        Self::Fire,
        Self::Candle,
        Self::Breathe,
        Self::Twinkle,
        Self::Rainbow,
        Self::Aurora,
        Self::Christmas,
        Self::Snowfall,
    ];

    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Solid),
            1 => Some(Self::Fire),
            2 => Some(Self::Candle),
            3 => Some(Self::Breathe),
            4 => Some(Self::Twinkle),
            5 => Some(Self::Rainbow),
            6 => Some(Self::Aurora),
            7 => Some(Self::Christmas),
            8 => Some(Self::Snowfall),
            _ => None,
        }
    }

    pub const fn id(self) -> u8 {
        self as u8
    }

    pub const fn slug(self) -> &'static str {
        match self {
            Self::Solid => "solid",
            Self::Fire => "fire",
            Self::Candle => "candle",
            Self::Breathe => "breathe",
            Self::Twinkle => "twinkle",
            Self::Rainbow => "rainbow",
            Self::Aurora => "aurora",
            Self::Christmas => "christmas",
            Self::Snowfall => "snowfall",
        }
    }

    pub fn from_slug(s: &str) -> Option<Self> {
        match s {
            "solid" => Some(Self::Solid),
            "fire" | "flame" => Some(Self::Fire),
            "candle" | "flicker" => Some(Self::Candle),
            "breathe" | "breath" | "pulse" => Some(Self::Breathe),
            "twinkle" | "sparkle" | "stars" => Some(Self::Twinkle),
            "rainbow" | "prism" => Some(Self::Rainbow),
            "aurora" | "northern" => Some(Self::Aurora),
            "christmas" | "xmas" | "holiday" => Some(Self::Christmas),
            "snowfall" | "snow" | "frost" => Some(Self::Snowfall),
            _ => None,
        }
    }

    /// Sensible, visually pleasing default parameters for each built-in pattern.
    pub const fn default_params(self) -> PatternParams {
        match self {
            Self::Solid => PatternParams {
                speed: 128,
                intensity: 180,
                primary: Rgbw::WARM_WHITE,
                secondary: Rgbw::new(255, 140, 20, 40),
            },
            Self::Fire => PatternParams {
                speed: 128,
                intensity: 224,
                primary: Rgbw::rgb(255, 2, 0),
                secondary: Rgbw::rgb(255, 31, 0),
            },
            Self::Candle => PatternParams {
                speed: 78,
                intensity: 190,
                primary: Rgbw::new(255, 15, 0, 3),
                secondary: Rgbw::new(255, 32, 0, 24),
            },
            Self::Breathe => PatternParams {
                speed: 90,
                intensity: 200,
                primary: Rgbw::rgb(255, 6, 12),
                secondary: Rgbw::BLACK,
            },
            Self::Twinkle => PatternParams {
                speed: 98,
                intensity: 190,
                primary: Rgbw::rgb(55, 2, 54),
                secondary: Rgbw::new(255, 102, 8, 175),
            },
            Self::Rainbow => PatternParams {
                speed: 70,
                intensity: 84,
                primary: Rgbw::rgb(255, 0, 0),
                secondary: Rgbw::rgb(0, 120, 255),
            },
            Self::Aurora => PatternParams {
                speed: 85,
                intensity: 210,
                primary: Rgbw::rgb(0, 210, 8),
                secondary: Rgbw::rgb(225, 0, 110),
            },
            Self::Christmas => PatternParams {
                speed: 115,
                intensity: 210,
                primary: Rgbw::rgb(255, 0, 0),
                secondary: Rgbw::rgb(0, 72, 0),
            },
            Self::Snowfall => PatternParams {
                speed: 105,
                intensity: 210,
                primary: Rgbw::rgb(0, 36, 180),
                secondary: Rgbw::new(50, 115, 216, 164),
            },
        }
    }
}

/// Adjustable parameters for built-in patterns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct PatternParams {
    /// Animation speed (`0..=255`, 116 = 1.0x).
    pub speed: u8,
    /// Effect depth / flicker / sparkle density / spread (`0..=255`).
    pub intensity: u8,
    /// Primary palette color.
    pub primary: Rgbw,
    /// Secondary / accent palette color.
    pub secondary: Rgbw,
}

impl Default for PatternParams {
    fn default() -> Self {
        BuiltinPattern::Fire.default_params()
    }
}

/// Transition behavior between consecutive stops of a custom color sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
#[repr(u8)]
pub enum TransitionMode {
    Snap = 0,
    #[default]
    Fade = 1,
    Ripple = 2,
    Sparkle = 3,
}

impl TransitionMode {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Snap),
            1 => Some(Self::Fade),
            2 => Some(Self::Ripple),
            3 => Some(Self::Sparkle),
            _ => None,
        }
    }

    pub fn from_slug(s: &str) -> Option<Self> {
        match s {
            "snap" | "step" | "hard" => Some(Self::Snap),
            "fade" | "blend" | "smooth" => Some(Self::Fade),
            "ripple" | "wave" => Some(Self::Ripple),
            "sparkle" | "twinkle" => Some(Self::Sparkle),
            _ => None,
        }
    }

    pub const fn slug(self) -> &'static str {
        match self {
            Self::Snap => "snap",
            Self::Fade => "fade",
            Self::Ripple => "ripple",
            Self::Sparkle => "sparkle",
        }
    }
}

/// Motion overlay for a custom 3×3 per-LED painted pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
#[repr(u8)]
pub enum PaintMotion {
    #[default]
    Static = 0,
    Breathe = 1,
    Shimmer = 2,
    Rotate = 3,
}

impl PaintMotion {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Static),
            1 => Some(Self::Breathe),
            2 => Some(Self::Shimmer),
            3 => Some(Self::Rotate),
            _ => None,
        }
    }

    pub fn from_slug(s: &str) -> Option<Self> {
        match s {
            "static" | "still" | "none" => Some(Self::Static),
            "breathe" | "pulse" => Some(Self::Breathe),
            "shimmer" | "twinkle" => Some(Self::Shimmer),
            "rotate" | "spin" => Some(Self::Rotate),
            _ => None,
        }
    }

    pub const fn slug(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::Breathe => "breathe",
            Self::Shimmer => "shimmer",
            Self::Rotate => "rotate",
        }
    }
}

/// One stop in a custom color sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct CustomStop {
    pub color: Rgbw,
    /// Duration of this stop in deciseconds (`1..=6000`, e.g., `15` = 1.5 s).
    pub duration_ds: u16,
}

impl Default for CustomStop {
    fn default() -> Self {
        Self {
            color: Rgbw::WARM_WHITE,
            duration_ds: 15,
        }
    }
}

/// User-authored pattern: either a multi-stop animated sequence or a painted 3×3 LED grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(tag = "kind", rename_all = "snake_case"))]
pub enum CustomPattern {
    Sequence {
        stops: [CustomStop; MAX_CUSTOM_STOPS],
        /// Active number of stops (`1..=8`).
        len: u8,
        transition: TransitionMode,
        /// Speed multiplier (`116` = 1.0x).
        speed: u8,
    },
    Paint3x3 {
        /// Colors in daisy-chain index order (`0..9` = LED9..LED1).
        leds: [Rgbw; LED_COUNT],
        motion: PaintMotion,
        speed: u8,
    },
}

impl Default for CustomPattern {
    fn default() -> Self {
        let mut stops = [CustomStop::default(); MAX_CUSTOM_STOPS];
        for (stop, index) in stops.iter_mut().zip([3, 4, 13, 17]) {
            *stop = CustomStop {
                color: crate::PALETTE_SWATCHES[index],
                duration_ds: 10,
            };
        }
        Self::Sequence {
            stops,
            len: 4,
            transition: TransitionMode::Fade,
            speed: 116,
        }
    }
}

/// Active illumination mode of the bulb.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
#[cfg_attr(feature = "serde", serde(tag = "kind", rename_all = "snake_case"))]
pub enum LightMode {
    Solid {
        color: Rgbw,
    },
    Builtin {
        pattern: BuiltinPattern,
        params: PatternParams,
    },
    Custom {
        custom: CustomPattern,
    },
    /// A mode, pattern, transition or motion from a newer version. No [`Command`] can hold it, so
    /// an app can show that it's there but never send it.
    ///
    /// [`Command`]: crate::protocol::Command
    Unknown,
}

/// JSON that isn't a mode this version knows is a newer one, as in the binary protocol.
#[cfg(feature = "serde")]
impl<'de> Deserialize<'de> for LightMode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum Known {
            Solid {
                color: Rgbw,
            },
            Builtin {
                pattern: BuiltinPattern,
                params: PatternParams,
            },
            Custom {
                custom: CustomPattern,
            },
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Any {
            Known(Known),
            Newer {
                #[serde(rename = "kind")]
                _kind: serde::de::IgnoredAny,
            },
        }
        Ok(match Any::deserialize(deserializer)? {
            Any::Known(Known::Solid { color }) => Self::Solid { color },
            Any::Known(Known::Builtin { pattern, params }) => Self::Builtin { pattern, params },
            Any::Known(Known::Custom { custom }) => Self::Custom { custom },
            Any::Newer { .. } => Self::Unknown,
        })
    }
}

impl Default for LightMode {
    fn default() -> Self {
        Self::Solid {
            color: Rgbw::WARM_WHITE,
        }
    }
}

/// Optional daily auto-on / auto-sleep schedule (uses ESP32-C3 RTC synced over BLE).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct DailySchedule {
    pub enabled: bool,
    /// Local minute of day to wake/turn on (`0..1440`, e.g., `17 * 60 = 1020` for 17:00).
    pub on_minute: u16,
    /// Local minute of day to fade out and sleep (`0..1440`, e.g., `23 * 60 = 1380` for 23:00).
    pub off_minute: u16,
}

impl Default for DailySchedule {
    fn default() -> Self {
        Self {
            enabled: false,
            on_minute: 17 * 60,  // 17:00
            off_minute: 23 * 60, // 23:00
        }
    }
}

/// Configurable sleep, fade-out, schedule, and battery-protection settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct SleepConfig {
    /// Countdown timer in minutes (`0` = disabled, `1..=1440` = auto-sleep after N minutes).
    pub timer_mins: u16,
    /// Smooth fade-out duration in seconds before cutting `BOOST_EN` and entering deep sleep (`0..=600`).
    pub fade_out_secs: u16,
    /// Optional daily on/off schedule.
    pub schedule: DailySchedule,
    /// Soft low-battery auto-sleep cutoff in mV (`0` = disabled, default `3200` mV).
    pub low_battery_mv: u16,
    /// Allow physical button `SW1` (IO9) to wake the ESP32-C3 from deep sleep.
    pub wake_on_button: bool,
    /// Periodic deep-sleep BLE wake/advertising window interval in seconds (`0` = button/schedule only).
    pub ble_wake_interval_secs: u16,
}

impl Default for SleepConfig {
    fn default() -> Self {
        Self {
            timer_mins: 0,
            fade_out_secs: 30,
            schedule: DailySchedule::default(),
            low_battery_mv: DEFAULT_LOW_BATTERY_MV,
            wake_on_button: true,
            ble_wake_interval_secs: 30,
        }
    }
}

/// One storable favorite preset slot (`0..8`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct PresetSlot {
    pub occupied: bool,
    pub mode: LightMode,
    pub brightness: u8,
}

/// Full canonical bulb state mirrored via the BLE State characteristic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct BulbState {
    pub power: bool,
    pub brightness: u8,
    pub mode: LightMode,
    pub sleep: SleepConfig,
    pub active_preset: Option<u8>,
    pub power_limit_ma: u16,
    pub battery_capacity_mah: u16,
    pub name: BulbName,
}

impl Default for BulbState {
    fn default() -> Self {
        Self {
            power: true,
            brightness: 200,
            mode: LightMode::default(),
            sleep: SleepConfig::default(),
            active_preset: None,
            power_limit_ma: DEFAULT_POWER_LIMIT_MA,
            battery_capacity_mah: DEFAULT_BATTERY_CAPACITY_MAH,
            name: BulbName::default(),
        }
    }
}

/// Live device telemetry reported via the BLE Telemetry characteristic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct DeviceTelemetry {
    pub battery_mv: u16,
    pub battery_pct: u8,
    pub charging: bool,
    pub estimated_ma: u16,
    pub estimated_runtime_mins: u16,
    /// Runtime after disconnecting in standby. Only then does u16::MAX mean at least 45 days.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "core::ops::Not::not")
    )]
    pub standby_runtime: bool,
    pub uptime_secs: u32,
    pub sleep_remaining_secs: u32,
    pub is_sleeping: bool,
    pub clock_synced: bool,
    pub local_minute_of_day: u16,
    pub fw_major: u8,
    pub fw_minor: u8,
    pub fw_patch: u8,
    pub hw_rev: u8,
    /// Current into the battery while on USB power. `None` on battery, or if not reported.
    pub charge_ma: Option<u16>,
    /// Minutes until the battery is full, `0` once it is. `None` on battery, or if not known.
    pub full_in_mins: Option<u16>,
}

impl Default for DeviceTelemetry {
    fn default() -> Self {
        Self {
            battery_mv: 4050,
            battery_pct: 91,
            charging: false,
            estimated_ma: 165,
            estimated_runtime_mins: 1650,
            standby_runtime: false,
            uptime_secs: 0,
            sleep_remaining_secs: 0,
            is_sleeping: false,
            clock_synced: false,
            local_minute_of_day: 0,
            fw_major: 0,
            fw_minor: 1,
            fw_patch: 0,
            hw_rev: 1,
            charge_ma: None,
            full_in_mins: None,
        }
    }
}

/// Curated factory preset slots (indices 0..5 populated, 6..7 empty for user saves).
pub fn default_presets() -> [PresetSlot; PRESET_COUNT] {
    let mut slots = [PresetSlot::default(); PRESET_COUNT];
    slots[0] = PresetSlot {
        occupied: true,
        mode: LightMode::Solid {
            color: Rgbw::WARM_WHITE,
        },
        brightness: 215,
    };
    slots[1] = PresetSlot {
        occupied: true,
        mode: LightMode::Builtin {
            pattern: BuiltinPattern::Fire,
            params: BuiltinPattern::Fire.default_params(),
        },
        brightness: 230,
    };
    slots[2] = PresetSlot {
        occupied: true,
        mode: LightMode::Builtin {
            pattern: BuiltinPattern::Candle,
            params: BuiltinPattern::Candle.default_params(),
        },
        brightness: 205,
    };
    slots[3] = PresetSlot {
        occupied: true,
        mode: LightMode::Builtin {
            pattern: BuiltinPattern::Christmas,
            params: BuiltinPattern::Christmas.default_params(),
        },
        brightness: 225,
    };
    slots[4] = PresetSlot {
        occupied: true,
        mode: LightMode::Builtin {
            pattern: BuiltinPattern::Aurora,
            params: BuiltinPattern::Aurora.default_params(),
        },
        brightness: 210,
    };
    slots[5] = PresetSlot {
        occupied: true,
        mode: LightMode::Builtin {
            pattern: BuiltinPattern::Snowfall,
            params: BuiltinPattern::Snowfall.default_params(),
        },
        brightness: 210,
    };
    slots
}
