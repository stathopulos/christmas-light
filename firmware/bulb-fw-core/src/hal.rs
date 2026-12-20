//! Board Hardware Abstraction Layer (HAL) traits and platform metadata.
//!
//! Implemented by both the real ESP32-C3-MINI-1-N4 driver layer (`bulb-fw-esp32c3`)
//! and the physics-based Virtual Rev A PCB simulator (`bulb-fw-sim`).

use bulb_core::LED_COUNT;

/// Hardware revision identifier reported in `DeviceTelemetry::hw_rev`.
pub const HW_REV_A: u8 = 1;

/// Firmware semantic version reported in `DeviceTelemetry::fw_*`.
pub const FW_VERSION_MAJOR: u8 = 0;
pub const FW_VERSION_MINOR: u8 = 1;
pub const FW_VERSION_PATCH: u8 = 0;

/// Cause of the most recent boot or reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum ResetReason {
    #[default]
    PowerOn = 0,
    Software = 1,
    DeepSleepWakeTimer = 2,
    DeepSleepWakeGpio = 3,
    Watchdog = 4,
    Brownout = 5,
    Unknown = 255,
}

impl ResetReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PowerOn => "power_on",
            Self::Software => "software",
            Self::DeepSleepWakeTimer => "deep_sleep_timer",
            Self::DeepSleepWakeGpio => "deep_sleep_gpio",
            Self::Watchdog => "watchdog",
            Self::Brownout => "brownout",
            Self::Unknown => "unknown",
        }
    }
}

/// Hardware sleep mode selected by the power manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SleepMode {
    /// ESP32-C3 light sleep: digital GPIO9 (`SW1`) wake + RTC timer wake (~150-250 uA).
    /// Required on Rev A whenever `wake_on_button` is enabled because GPIO9 is not an RTC pad.
    Light {
        wake_on_button: bool,
        wake_after_ms: Option<u64>,
    },
    /// ESP32-C3 deep sleep: RTC timer wake only (~45-50 uA). Resets chip on wake.
    /// Used for low-battery cutoff or when `wake_on_button == false`.
    Deep {
        wake_after_ms: Option<u64>,
        low_battery_cutoff: bool,
    },
}

/// Result of returning from a sleep request (light sleep returns; deep sleep resets on real HW).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeEvent {
    Button,
    Timer,
    BleOrConsole,
    DeepSleepEntered,
}

/// NOR flash storage error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashError {
    OutOfBounds,
    Unaligned,
    NotErased,
    IoError,
    PowerLoss,
}

/// Raw NOR flash interface (4 KiB erase sectors, 4-byte aligned reads/writes).
///
/// Matches `esp_hal::flash::Flash` on ESP32-C3 and `VirtualNorFlash` in `bulb-fw-sim`.
pub trait NorFlash {
    /// Erase sector size in bytes (4096 on ESP32-C3 W25Q32 / internal flash).
    const SECTOR_SIZE: usize = 4096;
    /// Minimum write/read alignment in bytes (4 on `esp_hal::flash::Flash`).
    const WORD_SIZE: usize = 4;

    /// Total capacity of the dedicated storage region in bytes (must be >= 2 * SECTOR_SIZE).
    fn capacity(&self) -> usize;

    /// Read bytes starting at 4-byte aligned `offset` within the storage region.
    fn read(&mut self, offset: usize, out: &mut [u8]) -> Result<(), FlashError>;

    /// Program bytes starting at 4-byte aligned `offset` (NOR semantics: 1 -> 0 only).
    fn write(&mut self, offset: usize, data: &[u8]) -> Result<(), FlashError>;

    /// Erase one 4 KiB sector at `sector_index` (`offset = sector_index * SECTOR_SIZE`), setting bytes to `0xFF`.
    fn erase_sector(&mut self, sector_index: usize) -> Result<(), FlashError>;
}

/// Low-level hardware error returned by peripheral drivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HalError {
    LedTransferFailed,
    AdcReadFailed,
    Flash(FlashError),
    SleepUnsupported,
}

/// Complete Rev A Controller PCB hardware interface consumed by `FirmwareApp`.
pub trait BoardHal {
    /// NOR flash backend for persistent state & presets.
    type Flash: NorFlash;

    /// Drive `/BOOST_EN` (`IO6`, TPS61023 enable). Active HIGH.
    fn set_boost_enable(&mut self, enabled: bool);

    /// Read back commanded `/BOOST_EN` state.
    fn boost_enabled(&self) -> bool;

    /// Drive `/LED_OUT_3V3` (`IO7`) idle low (safe before disabling boost).
    fn set_led_data_idle_low(&mut self);

    /// Transmit an encoded SKC6812RGBW-WS SPI-DMA waveform over `IO7` at 3.2 MHz.
    fn transmit_led_spi(
        &mut self,
        spi_bytes: &[u8],
        expected_led_count: usize,
    ) -> Result<(), HalError> {
        let _ = (spi_bytes, expected_led_count);
        Ok(())
    }

    /// Read calibrated ADC1_CH4 voltage on `IO4` (`/VBATT_ADC`) in millivolts (before 2:1 divider scaling).
    fn read_vbatt_adc_mv(&mut self) -> Result<u16, HalError>;

    /// Read raw instantaneous physical level of `SW1` (`IO9`, active-LOW => returns `true` when pressed).
    fn is_button_pressed(&self) -> bool;

    /// Return `true` if USB Serial/JTAG host is actively attached (best-effort VBUS/USB signal).
    fn is_usb_connected(&self) -> bool {
        false
    }

    /// Mutable access to the NOR flash persistence region.
    fn flash(&mut self) -> &mut Self::Flash;

    /// Reset/boot reason recorded at startup.
    fn reset_reason(&self) -> ResetReason;

    /// Feed hardware watchdog timer.
    fn feed_watchdog(&mut self) {}

    /// Request hardware light or deep sleep.
    fn enter_sleep(&mut self, mode: SleepMode) -> WakeEvent {
        match mode {
            SleepMode::Light { .. } => WakeEvent::Timer,
            SleepMode::Deep { .. } => WakeEvent::DeepSleepEntered,
        }
    }

    /// Request immediate software chip reset (used by DVT tests / factory reset).
    fn request_reboot(&mut self) {}

    /// Optional helper: expected LED count for sanity checks.
    fn led_count(&self) -> usize {
        LED_COUNT
    }
}
