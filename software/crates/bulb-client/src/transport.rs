//! Transport trait and device metadata shared across Sim, BLE, and WebSocket backends.

use async_trait::async_trait;
use bulb_core::text_cmd::TextResult;
use serde::{Deserialize, Serialize};

use crate::error::BulbError;

/// Underlying communication channel to a Christmas Bulb.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    Sim,
    Ble,
    WsSim,
}

impl std::fmt::Display for TransportKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Sim => "sim",
            Self::Ble => "ble",
            Self::WsSim => "ws",
        };
        f.pad(s)
    }
}

/// Discovery / connection metadata describing a physical or virtual Christmas Bulb.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BulbDeviceInfo {
    pub id: String,
    pub name: String,
    pub rssi: Option<i16>,
    pub kind: TransportKind,
}

/// Async low-level GATT transport interface implemented by Sim, BLE (`btleplug`), and WebSocket hubs.
#[async_trait]
pub trait BulbTransport: Send + Sync {
    /// Current device identity and transport kind.
    fn info(&self) -> BulbDeviceInfo;

    /// Whether this transport opened the BLE connection itself.
    fn owns_ble_connection(&self) -> bool {
        false
    }

    /// Whether an incomplete GATT request has left this session unusable.
    async fn gatt_blocked(&self) -> bool {
        false
    }

    /// Write raw binary GATT command bytes to `CHAR_COMMAND_UUID`.
    async fn write_gatt_command(&self, payload: &[u8]) -> Result<(), BulbError>;

    /// Read raw binary GATT state bytes from `CHAR_STATE_UUID`.
    async fn read_gatt_state(&self) -> Result<Vec<u8>, BulbError>;

    /// Read raw binary GATT telemetry bytes from `CHAR_TELEMETRY_UUID`.
    async fn read_gatt_telemetry(&self) -> Result<Vec<u8>, BulbError>;

    /// Read the 36-byte live LED frame from `CHAR_FRAME_UUID`.
    /// Return [`BulbError::MissingFrame`] only if the bulb omits the characteristic.
    async fn read_gatt_frame(&self) -> Result<Vec<u8>, BulbError>;

    /// Optional simulator-only hook for `sim ...` controls (and preset inspection).
    /// Returns `Ok(None)` on real BLE hardware.
    async fn exec_sim_text(&self, _line: &str) -> Result<Option<TextResult>, BulbError> {
        Ok(None)
    }

    /// Gracefully disconnect the underlying transport (e.g. close a BLE peripheral connection).
    async fn disconnect(&self) -> Result<(), BulbError> {
        Ok(())
    }
}
