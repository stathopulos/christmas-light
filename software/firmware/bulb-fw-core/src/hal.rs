//! Board Hardware Abstraction Layer (HAL) traits and platform metadata.
//!
//! Implemented by both the real ESP32-C3-MINI-1-N4 driver layer (`bulb-fw-esp32c3`)
//! and the simulated Rev A board (`bulb-fw-sim`).

use crate::crash::CrashRecord;
use crate::gauge::{GaugeCheckpoint, GAUGE_CHECKPOINT_BYTES};
use crate::storage::crc32;
use crate::update::UpdateHal;

/// Hardware revision identifier reported in `DeviceTelemetry::hw_rev`.
pub const HW_REV_A: u8 = 1;

/// The simulator, serial console and BLE telemetry share the firmware workspace version.
pub const FW_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const FW_VERSION_MAJOR: u8 = version_byte(env!("CARGO_PKG_VERSION_MAJOR"));
pub const FW_VERSION_MINOR: u8 = version_byte(env!("CARGO_PKG_VERSION_MINOR"));
pub const FW_VERSION_PATCH: u8 = version_byte(env!("CARGO_PKG_VERSION_PATCH"));

const fn version_byte(component: &str) -> u8 {
    match u8::from_str_radix(component, 10) {
        Ok(byte) => byte,
        Err(_) => panic!("firmware version components must fit in telemetry bytes"),
    }
}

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
    /// The firmware restarted itself after a panic or a processor exception.
    Crash = 6,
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
            Self::Crash => "crash",
            Self::Unknown => "unknown",
        }
    }
}

/// Hardware sleep mode selected by the power manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SleepMode {
    /// ESP32-C3 light sleep: digital GPIO9 (`SW1`) wake + RTC timer wake. GPIO9 is not an RTC pad, so
    /// on Rev A only light sleep notices the button.
    /// The board refuses it while the radio or the USB console runs. See [`crate::standby`].
    Light { wake_after_ms: Option<u64> },
    /// ESP32-C3 deep sleep: RTC timer wake only (~45-50 uA). Resets chip on wake.
    /// Used for low-battery cutoff.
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
    /// Light sleep was refused because a running driver, such as BLE or the USB console, holds a
    /// wake lock.
    BleOrConsole,
    DeepSleepEntered,
}

/// NOR flash storage error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashError {
    OutOfBounds,
    Unaligned,
    NotErased,
    FirmwareOnTrial,
    NotInitialized,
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

/// Volatile deep-sleep state retained across ESP32-C3 deep-sleep resets in RTC-FAST RAM
/// (avoids wearing NOR flash on periodic `ble_wake_interval_secs` wake cycles).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SleepRetention {
    pub is_sleeping: bool,
    pub low_battery_cutoff: bool,
    pub clock_synced: bool,
    /// Local minute of day (`0..1440`) recorded when entering deep sleep.
    pub local_minute_of_day: u16,
    /// Sub-minute millisecond remainder (`0..60_000`) accumulated prior to deep sleep.
    pub sub_minute_ms: u16,
    /// Armed deep-sleep RTC timer duration in ms (0 if none).
    pub sleep_duration_ms: u32,
    /// Charge stop timer in previously reserved RTC bytes. Zero on older firmware.
    pub stop_timer: u16,
    /// Fuel gauge state when entering deep sleep.
    pub battery: Option<GaugeCheckpoint>,
}

/// Magic bytes tagging a valid RTC-retained [`SleepRetention`] slot.
const RETENTION_MAGIC: [u8; 4] = *b"BLBR";
/// Offset of the fuel gauge state in an encoded [`SleepRetention`].
const RETENTION_BATTERY: usize = 16;
const RETENTION_CRC: usize = RETENTION_BATTERY + GAUGE_CHECKPOINT_BYTES;
/// Encoded byte length of [`SleepRetention`] (`magic[4] + payload[12] + gauge + crc32[4]`).
pub const SLEEP_RETENTION_BYTES: usize = RETENTION_CRC + 4;

impl SleepRetention {
    /// Encode into RTC RAM bytes with magic header and IEEE 802.3 CRC32.
    pub fn encode(&self) -> [u8; SLEEP_RETENTION_BYTES] {
        let mut buf = [0u8; SLEEP_RETENTION_BYTES];
        buf[0..4].copy_from_slice(&RETENTION_MAGIC);
        buf[4] = u8::from(self.is_sleeping)
            | (u8::from(self.low_battery_cutoff) << 1)
            | (u8::from(self.clock_synced) << 2)
            | (u8::from(self.battery.is_some()) << 3);
        buf[5] = 0;
        buf[6..8].copy_from_slice(&(self.local_minute_of_day % 1440).to_le_bytes());
        buf[8..10].copy_from_slice(&(self.sub_minute_ms % 60_000).to_le_bytes());
        buf[10..12].copy_from_slice(&self.stop_timer.to_le_bytes());
        buf[12..16].copy_from_slice(&self.sleep_duration_ms.to_le_bytes());
        if let Some(battery) = &self.battery {
            buf[RETENTION_BATTERY..RETENTION_CRC].copy_from_slice(&battery.0);
        }
        let sum = crc32(&buf[..RETENTION_CRC]);
        buf[RETENTION_CRC..].copy_from_slice(&sum.to_le_bytes());
        buf
    }

    /// Decode and verify CRC32 from RTC RAM bytes.
    pub fn decode(raw: &[u8; SLEEP_RETENTION_BYTES]) -> Option<Self> {
        if raw[0..4] != RETENTION_MAGIC {
            return None;
        }
        if crc32(&raw[..RETENTION_CRC]).to_le_bytes() != raw[RETENTION_CRC..] {
            return None;
        }
        let flags = raw[4];
        Some(Self {
            is_sleeping: (flags & 0x01) != 0,
            low_battery_cutoff: (flags & 0x02) != 0,
            clock_synced: (flags & 0x04) != 0,
            local_minute_of_day: u16::from_le_bytes([raw[6], raw[7]]) % 1440,
            sub_minute_ms: u16::from_le_bytes([raw[8], raw[9]]) % 60_000,
            stop_timer: u16::from_le_bytes([raw[10], raw[11]]),
            sleep_duration_ms: u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]),
            battery: raw[RETENTION_BATTERY..RETENTION_CRC]
                .try_into()
                .ok()
                .filter(|_| (flags & 0x08) != 0)
                .map(GaugeCheckpoint),
        })
    }
}

/// Heap and main stack use in bytes. Peaks are since boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemoryStats {
    pub heap_used: usize,
    pub heap_peak: usize,
    pub heap_size: usize,
    pub stack_peak: usize,
    pub stack_size: usize,
}

/// USB Full-Speed SOF activity window in milliseconds (host sends SOF every 1 ms).
pub const USB_SOF_TIMEOUT_MS: u64 = 50;

/// Tracks USB Serial/JTAG host attachment using the hardware SOF interrupt raw flag
/// with a hold window so rapid reads between 1 ms SOF frames do not flicker `false`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UsbSofTracker {
    last_sof_ms: Option<u64>,
}

impl UsbSofTracker {
    pub const fn new() -> Self {
        Self { last_sof_ms: None }
    }

    /// Record whether `USB_DEVICE` raw SOF flag was set at `now_ms`, returning current attachment.
    pub fn observe(&mut self, sof_seen: bool, now_ms: u64) -> bool {
        if sof_seen {
            self.last_sof_ms = Some(now_ms);
        }
        self.is_connected(false, now_ms)
    }

    /// True if a SOF is flagged right now or was observed within [`USB_SOF_TIMEOUT_MS`].
    pub fn is_connected(&self, sof_seen_now: bool, now_ms: u64) -> bool {
        sof_seen_now
            || self
                .last_sof_ms
                .is_some_and(|ts| now_ms.saturating_sub(ts) <= USB_SOF_TIMEOUT_MS)
    }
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
    fn transmit_led_spi(&mut self, spi_bytes: &[u8]) -> Result<(), HalError> {
        let _ = spi_bytes;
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

    /// SHA-256 of the running firmware's ELF file, on boards that have one.
    fn build_id(&self) -> Option<&[u8; 32]> {
        None
    }

    /// Measure heap and stack use, on boards that can.
    fn memory_stats(&self) -> Option<MemoryStats> {
        None
    }

    /// Feed hardware watchdog timer.
    fn feed_watchdog(&mut self) {}

    /// The clock from before the last reset and the milliseconds since it was saved, or `None` if
    /// the time is unknown. See [`crate::clock`].
    fn load_clock(&self) -> Option<(crate::clock::KeptClock, u64)> {
        None
    }

    /// Save the clock for after a reset, or forget the saved one with `None`.
    fn save_clock(&mut self, _clock: Option<crate::clock::KeptClock>) {}

    /// Request hardware light or deep sleep.
    fn enter_sleep(&mut self, mode: SleepMode) -> WakeEvent {
        match mode {
            SleepMode::Light { .. } => WakeEvent::Timer,
            SleepMode::Deep { .. } => WakeEvent::DeepSleepEntered,
        }
    }

    /// Load RTC-retained deep-sleep metadata (survives deep-sleep resets, cleared on power-on).
    fn load_sleep_retention(&self) -> Option<SleepRetention> {
        None
    }

    /// Save (or clear with `None`) RTC-retained deep-sleep metadata.
    fn save_sleep_retention(&mut self, _data: Option<SleepRetention>) {}

    /// The last crash since power-on, from memory that survives a reset.
    fn crash_record(&self) -> Option<CrashRecord> {
        None
    }

    /// Forget the record that [`Self::crash_record`] returns.
    fn clear_crash_record(&mut self) {}

    /// Request immediate software chip reset (used by tests / factory reset).
    fn request_reboot(&mut self) {}

    /// Firmware update support, on boards that have two app slots.
    fn update_hal(&mut self) -> Option<&mut dyn UpdateHal> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_sof_tracker_detects_boot_holds_window_and_drops_on_unplug() {
        let mut tracker = UsbSofTracker::new();
        assert!(!tracker.is_connected(false, 0));

        // Boot with an already-set SOF flag immediately reports connected.
        assert!(tracker.observe(true, 10));
        // Rapid reads within the 50 ms hold window do not flicker false.
        assert!(tracker.observe(false, 10));
        assert!(tracker.observe(false, 11));
        assert!(tracker.observe(false, 10 + USB_SOF_TIMEOUT_MS));
        // Past the hold window with no new SOF -> detached.
        assert!(!tracker.observe(false, 10 + USB_SOF_TIMEOUT_MS + 1));
        // Live SOF bit reports connected immediately even before observe().
        assert!(tracker.is_connected(true, 500));
        assert!(tracker.observe(true, 500));
        assert!(tracker.is_connected(false, 525));
    }
}
