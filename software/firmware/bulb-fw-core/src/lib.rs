//! `bulb-fw-core` — Portable `#![no_std]` firmware core for the ESP32-C3 Rechargeable RGB Christmas Bulb.
//!
//! Runs identically on:
//! - Physical ESP32-C3-MINI-1-N4 Rev A hardware (`bulb-fw-esp32c3`, `riscv32imc-unknown-none-elf`)
//! - Simulated Virtual Rev A PCB simulator (`bulb-fw-sim`, host native)
//! - Automated host-simulated & hardware bench test suites (`bulb-fw-test`)

#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(feature = "alloc")]
extern crate alloc;

pub mod adc;
pub mod ble;
#[cfg(feature = "ble")]
pub mod ble_gatt;
pub mod button;
pub mod clock;
pub mod console;
pub mod crash;
pub mod gauge;
pub mod hal;
pub mod power;
pub mod runtime;
pub mod sk6812;
pub mod standby;
pub mod storage;
pub mod update;

pub use adc::{BatteryMonitor, BatteryReading, ADC_SAMPLE_INTERVAL_MS};
pub use ble::{
    build_adv_data, build_scan_response, command_opcode, parse_advertising_packets, uuid_be_to_le,
    BleGattSnapshot, BleStats, DecodedAdvertising, ADV_DATA_LEN, ADV_FLAGS_LE_ONLY,
    MAX_LEGACY_ADV_LEN,
};
pub use button::{ButtonEvent, ButtonStateMachine};
pub use console::{execute_console_line, FixedResponse, LineBuffer, CONSOLE_RESPONSE_BYTES};
pub use crash::{CrashKind, CrashRecord, CRASH_RECORD_BYTES};
pub use gauge::{FuelGauge, GaugeCheckpoint, GaugeSample, GAUGE_CHECKPOINT_BYTES};
pub use hal::{
    BoardHal, FlashError, HalError, MemoryStats, NorFlash, ResetReason, SleepMode, SleepRetention,
    UsbSofTracker, WakeEvent, FW_VERSION_MAJOR, FW_VERSION_MINOR, FW_VERSION_PATCH, HW_REV_A,
    SLEEP_RETENTION_BYTES, USB_SOF_TIMEOUT_MS,
};
pub use power::{
    compute_next_wake_ms, select_sleep_mode, BoostOverride, BoostRailState, PowerAction,
    PowerSequencer, BOOST_SETTLE_MS, BOOST_SHUTDOWN_DWELL_MS,
};
pub use runtime::{
    FirmwareApp, FrameTiming, SelfCheckReport, StepOutcome, TestLedMode, BLE_WAKE_WINDOW_MS,
    CONSOLE_SLEEP_FLUSH_GRACE_MS, LED_FRAME_INTERVAL_MS, STANDBY_POLL_INTERVAL_MS,
    TELEMETRY_NOTIFY_INTERVAL_MS,
};
pub use sk6812::{
    decode_and_verify_spi_waveform, encode_black_spi, encode_byte_to_spi, encode_frame_spi,
    DecodedWaveform, WaveformError, SK6812_SPI_BUF_LEN, SK6812_SPI_HZ,
};
pub use standby::{
    corrected_slow_clock_period, MAX_WAKE_INTERVAL_MS, OFF_DELAY_MS, RADIO_START_TIMEOUT_MS,
    WAKE_INTERVAL_MS,
};
pub use storage::{
    crc32, PersistedConfig, StorageManager, StorageStats, MIN_STORAGE_BYTES, RECORD_SIZE,
    SAVE_DEBOUNCE_MS, SLOTS_PER_SECTOR,
};
pub use update::{UpdateArea, UpdateHal, UpdateLink};
