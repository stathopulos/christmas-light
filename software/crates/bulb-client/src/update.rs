//! Sending a firmware update to a bulb. `docs/protocol.md` describes the exchange.
//!
//! The private key stays with the caller, who only gets asked to sign the bytes from
//! [`ImageInfo::signed_bytes`] and [`bulb_core::update::confirm_signed_bytes`].

use std::time::Duration;

use async_trait::async_trait;
use bulb_core::update::{
    confirm_signed_bytes, ImageInfo, UpdateError, UpdateOutcome, UpdatePhase, UpdateRequest,
    UpdateStatus, BEGIN_LEN, DATA_HEADER_LEN, MAX_UPDATE_LEN, NONCE_LEN, SIGNATURE_LEN,
};
use sha2::{Digest, Sha256};

use crate::error::BulbError;

/// Name of the firmware crate, which its app descriptor carries.
const PROJECT: &str = "bulb-fw-esp32c3";
/// Chip ID of the ESP32-C3 in `esp_image_header_t`.
const ESP32C3: u16 = 5;
/// Attempts at the same data before giving up.
const RETRIES: u32 = 3;
/// How long to keep asking a restarted bulb to accept its new firmware.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(60);

/// A connection that reaches the update characteristic.
#[async_trait]
pub trait UpdateTransport: Send + Sync {
    /// Write one message and wait until the bulb has handled it.
    async fn write_update(&self, message: &[u8]) -> Result<(), BulbError>;
    async fn read_update(&self) -> Result<Vec<u8>, BulbError>;
}

/// An app image (`app.bin`) that has passed the checks a bootloader would make.
#[derive(Debug, Clone)]
pub struct FirmwareImage {
    bytes: Vec<u8>,
    version: String,
}

impl FirmwareImage {
    pub fn parse(bytes: Vec<u8>) -> Result<Self, BulbError> {
        let invalid = |why: &str| BulbError::Command(format!("this isn't a firmware image: {why}"));
        let field = |at: usize, len: usize| {
            bytes
                .get(at..at + len)
                .ok_or_else(|| invalid("it is too short"))
        };
        if field(0, 1)? != [0xE9] {
            return Err(invalid("use app.bin from the firmware download"));
        }
        if field(12, 2)? != ESP32C3.to_le_bytes() {
            return Err(invalid("it is for another chip"));
        }
        // The image ends with its own SHA-256, so a cut or padded file fails here. That also
        // refuses `merged.bin`.
        let hashed = bytes.len().saturating_sub(32);
        if Sha256::digest(&bytes[..hashed])[..] != bytes[hashed..] {
            return Err(invalid("it is damaged, or it isn't app.bin"));
        }
        // `esp_app_desc_t` follows the image and segment headers.
        let text = |raw: &[u8]| {
            String::from_utf8_lossy(raw.split(|&b| b == 0).next().unwrap_or_default()).into_owned()
        };
        if text(field(80, 32)?) != PROJECT {
            return Err(invalid("it isn't for this bulb"));
        }
        let version = text(field(48, 32)?);
        Ok(Self { bytes, version })
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn info(&self) -> ImageInfo {
        ImageInfo {
            len: self.bytes.len() as u32,
            digest: Sha256::digest(&self.bytes).into(),
        }
    }
}

pub async fn read_status(transport: &dyn UpdateTransport) -> Result<UpdateStatus, BulbError> {
    let raw = transport.read_update().await?;
    UpdateStatus::decode(&raw)
        .ok_or_else(|| BulbError::Transport("unreadable update status from the bulb".into()))
}

/// Write one message. If the bulb refuses it, ask why.
async fn request(
    transport: &dyn UpdateTransport,
    request: UpdateRequest<'_>,
) -> Result<(), BulbError> {
    let mut message = [0; MAX_UPDATE_LEN];
    let len = request
        .encode(&mut message)
        .ok_or_else(|| BulbError::Transport("update message too long".into()))?;
    let Err(err) = transport.write_update(&message[..len]).await else {
        return Ok(());
    };
    match read_status(transport).await {
        Ok(UpdateStatus {
            error: Some(reason),
            ..
        }) => Err(BulbError::Update(reason)),
        _ => Err(err),
    }
}

/// Send `image`, signed by `sign`, and tell the bulb to restart into it. Follow up with
/// [`confirm`] on a new connection, or the bulb goes back to its previous firmware.
pub async fn send(
    transport: &dyn UpdateTransport,
    image: &FirmwareImage,
    sign: impl FnOnce(&[u8]) -> Result<[u8; SIGNATURE_LEN], BulbError>,
    mut progress: impl FnMut(usize),
) -> Result<(), BulbError> {
    request(transport, UpdateRequest::Challenge).await?;
    let status = read_status(transport).await?;
    if !status.claimed {
        return Err(BulbError::Update(UpdateError::Unclaimed));
    }
    let step = usize::from(status.max_data).min((MAX_UPDATE_LEN - DATA_HEADER_LEN) & !3) & !3;
    if step + DATA_HEADER_LEN < BEGIN_LEN {
        return Err(BulbError::Transport(
            "this connection's packets are too small for an update".into(),
        ));
    }

    let info = image.info();
    let signature = sign(&info.signed_bytes(&status.nonce))?;
    let begin = UpdateRequest::Begin {
        image: info,
        signature: &signature,
    };
    request(transport, begin).await?;

    let mut sent = 0;
    let mut failures = 0;
    while sent < image.bytes.len() {
        let bytes = &image.bytes[sent..image.bytes.len().min(sent + step)];
        let offset = sent as u32;
        match request(transport, UpdateRequest::Data { offset, bytes }).await {
            Ok(()) => {
                sent += bytes.len();
                failures = 0;
            }
            Err(err) => {
                // Either the message or its reply got lost, and the bulb knows which.
                failures += 1;
                let status = read_status(transport).await?;
                if failures > RETRIES || status.phase != UpdatePhase::Receiving {
                    return Err(err);
                }
                sent = status.received as usize;
            }
        }
        progress(sent);
    }
    request(transport, UpdateRequest::Install).await
}

/// Ask a bulb that restarted into `image` to keep it, signing the trial confirmation nonce with
/// the owner's key. Refuses to confirm if the new image does not report itself as claimed.
pub async fn confirm(
    transport: &dyn UpdateTransport,
    image: &FirmwareImage,
    mut sign: impl FnMut(&[u8]) -> Result<[u8; SIGNATURE_LEN], BulbError>,
) -> Result<(), BulbError> {
    let image_id = image.info().id();
    let mut cached_sig: Option<([u8; NONCE_LEN], [u8; SIGNATURE_LEN])> = None;
    let wait = async {
        loop {
            let status = read_status(transport).await?;
            let ours = status.image_id == image_id;
            match (status.phase, status.outcome) {
                (UpdatePhase::Trial, _) if ours => {
                    if !status.claimed {
                        return Err(BulbError::Update(UpdateError::Unclaimed));
                    }
                    let signature = match cached_sig {
                        Some((nonce, sig)) if status.nonce == nonce && nonce != [0; NONCE_LEN] => {
                            sig
                        }
                        _ => {
                            request(transport, UpdateRequest::Challenge).await?;
                            let challenged = read_status(transport).await?;
                            if !challenged.claimed {
                                return Err(BulbError::Update(UpdateError::Unclaimed));
                            }
                            if challenged.phase == UpdatePhase::Idle
                                && challenged.outcome == UpdateOutcome::Kept
                                && challenged.image_id == image_id
                            {
                                return Ok(());
                            }
                            if challenged.phase != UpdatePhase::Trial
                                || challenged.image_id != image_id
                            {
                                return Err(BulbError::Command(
                                    "the new firmware didn't start, so the bulb went back to the \
                                     previous one"
                                        .into(),
                                ));
                            }
                            let sig = sign(&confirm_signed_bytes(&challenged.nonce, &image_id))?;
                            cached_sig = Some((challenged.nonce, sig));
                            sig
                        }
                    };
                    match request(
                        transport,
                        UpdateRequest::Confirm {
                            signature: &signature,
                        },
                    )
                    .await
                    {
                        Ok(()) => return Ok(()),
                        Err(BulbError::Update(UpdateError::Busy)) => {}
                        Err(err) => return Err(err),
                    }
                }
                (UpdatePhase::Idle, UpdateOutcome::Kept) if ours => return Ok(()),
                (UpdatePhase::Restarting, _) if ours => {}
                _ => {
                    return Err(BulbError::Command(
                        "the new firmware didn't start, so the bulb went back to the previous one"
                            .into(),
                    ))
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    };
    tokio::time::timeout(CONFIRM_TIMEOUT, wait)
        .await
        .unwrap_or_else(|_| {
            Err(BulbError::Transport(
                "the bulb didn't confirm the new firmware in time".into(),
            ))
        })
}
