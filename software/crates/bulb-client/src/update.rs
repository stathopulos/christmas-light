//! Sending a firmware update to a bulb. `docs/protocol.md` describes the exchange.
//!
//! The private key stays with the caller, who only gets asked to sign the bytes from
//! [`ImageInfo::signed_bytes`] and [`bulb_core::update::confirm_signed_bytes`].

use crate::error::BulbError;
use async_trait::async_trait;
use bulb_core::update::{ImageInfo, UpdateStatus, SIGNATURE_LEN};
use bulb_update::{Error, CONFIRM_TIMEOUT};

/// A connection that reaches the update characteristic.
#[async_trait]
pub trait UpdateTransport: Send + Sync {
    /// On a console a Busy reply comes back immediately, so polling can start at once.
    fn trial_delay(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }
    /// Write one message and wait until the bulb has handled it.
    async fn write_update(&self, message: &[u8]) -> Result<(), BulbError>;
    async fn read_update(&self) -> Result<Vec<u8>, BulbError>;
}

/// Validated app image for the native sender.
#[derive(Debug, Clone)]
pub struct FirmwareImage(bulb_update::FirmwareImage);

impl FirmwareImage {
    pub fn parse(bytes: Vec<u8>) -> Result<Self, BulbError> {
        bulb_update::FirmwareImage::parse(bytes)
            .map(Self)
            .map_err(BulbError::Command)
    }

    pub fn bytes(&self) -> &[u8] {
        self.0.bytes()
    }

    pub fn version(&self) -> &str {
        self.0.version()
    }

    pub fn info(&self) -> ImageInfo {
        self.0.info()
    }
}

type Failure = Error<BulbError>;

fn wrap(err: BulbError) -> Failure {
    match err {
        BulbError::Update(reason) => Error::Update(reason),
        BulbError::Command(reason) => Error::Command(reason),
        BulbError::InvalidHex(reason) => Error::Transport(reason),
        other => Error::Adapter(other),
    }
}

fn unwrap_error(err: Failure) -> BulbError {
    match err {
        Error::Adapter(err) => err,
        Error::Update(reason) => BulbError::Update(reason),
        Error::Transport(message) => BulbError::Transport(message),
        Error::Command(message) => BulbError::Command(message),
    }
}

struct Native<'a>(&'a dyn UpdateTransport);

impl bulb_update::UpdateTransport for Native<'_> {
    type Error = BulbError;
    fn trial_delay(&self) -> std::time::Duration {
        self.0.trial_delay()
    }
    async fn write_update(&self, message: &[u8]) -> Result<(), Failure> {
        self.0.write_update(message).await.map_err(wrap)
    }
    async fn read_update(&self) -> Result<Vec<u8>, Failure> {
        self.0.read_update().await.map_err(wrap)
    }
}

pub async fn read_status(transport: &dyn UpdateTransport) -> Result<UpdateStatus, BulbError> {
    bulb_update::read_status(&Native(transport))
        .await
        .map_err(unwrap_error)
}

/// Send the image, then reconnect to the same bulb and call [`confirm_in_slot`].
pub async fn send(
    transport: &dyn UpdateTransport,
    image: &FirmwareImage,
    sign: impl FnOnce(&[u8]) -> Result<[u8; SIGNATURE_LEN], BulbError>,
    progress: impl FnMut(usize),
) -> Result<(), BulbError> {
    bulb_update::send(
        &Native(transport),
        &image.0,
        |bytes| sign(bytes).map_err(wrap),
        progress,
    )
    .await
    .map_err(unwrap_error)
}

/// Review the challenge status before signing and always call [`confirm_in_slot`].
/// A reboot can interrupt the last reply. Success here means proceed to confirmation.
pub async fn send_with_status(
    transport: &dyn UpdateTransport,
    image: &FirmwareImage,
    sign: impl FnOnce(&UpdateStatus, &[u8]) -> Result<[u8; SIGNATURE_LEN], BulbError>,
    progress: impl FnMut(usize),
) -> Result<(), BulbError> {
    bulb_update::send_with_status(
        &Native(transport),
        &image.0,
        |status, bytes| sign(status, bytes).map_err(wrap),
        progress,
    )
    .await
    .map_err(unwrap_error)
}

/// Confirm without a previous slot. Prefer [`confirm_in_slot`] to detect stale success.
pub async fn confirm(
    transport: &dyn UpdateTransport,
    image: &FirmwareImage,
    mut sign: impl FnMut(&[u8]) -> Result<[u8; SIGNATURE_LEN], BulbError>,
) -> Result<(), BulbError> {
    within_trial(bulb_update::confirm(
        &Native(transport),
        &image.0,
        tokio::time::sleep,
        |bytes| sign(bytes).map_err(wrap),
    ))
    .await
}

/// Confirm only in the slot opposite the one running before the update.
pub async fn confirm_in_slot(
    transport: &dyn UpdateTransport,
    image: &FirmwareImage,
    expected_slot: u8,
    mut sign: impl FnMut(&[u8]) -> Result<[u8; SIGNATURE_LEN], BulbError>,
) -> Result<(), BulbError> {
    within_trial(bulb_update::confirm_in_slot(
        &Native(transport),
        &image.0,
        expected_slot,
        tokio::time::sleep,
        |bytes| sign(bytes).map_err(wrap),
    ))
    .await
}

async fn within_trial(
    wait: impl std::future::Future<Output = Result<(), Failure>>,
) -> Result<(), BulbError> {
    tokio::time::timeout(CONFIRM_TIMEOUT, wait)
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the bulb didn't confirm the new firmware in time",
            )
        })?
        .map_err(unwrap_error)
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn an_expired_confirmation_can_retry_on_a_fresh_connection() {
    let result = within_trial(std::future::pending()).await;
    assert!(
        matches!(result, Err(BulbError::Io(err)) if err.kind() == std::io::ErrorKind::TimedOut)
    );
}
