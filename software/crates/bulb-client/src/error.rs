//! Error types for `bulb-client`.

use bulb_core::update::UpdateError;
use bulb_core::ProtocolError;

/// Unified error type returned by all transports and `BulbController`.
#[derive(Debug, thiserror::Error)]
pub enum BulbError {
    #[error("protocol error: {0}")]
    Protocol(ProtocolError),

    #[error("command error: {0}")]
    Command(String),

    #[error("device not found: {0}")]
    DeviceNotFound(String),

    #[error("transport error: {0}")]
    Transport(String),

    #[error("BLE error: {0}")]
    Ble(String),

    /// A peripheral matched, but the link and services were not ready by the deadline.
    #[error("BLE error: BLE connection setup timed out")]
    BleSetupTimeout,

    #[error(
        "BLE error: device does not expose frame characteristic {}",
        bulb_core::CHAR_FRAME_UUID
    )]
    MissingFrame,

    #[error("WebSocket error: {0}")]
    WebSocket(String),

    #[error("update refused: {0}")]
    Update(UpdateError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("invalid hex payload: {0}")]
    InvalidHex(String),
}

impl From<ProtocolError> for BulbError {
    fn from(err: ProtocolError) -> Self {
        Self::Protocol(err)
    }
}
