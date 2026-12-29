//! Sending a firmware update to a bulb. `docs/protocol.md` describes the exchange.
//!
//! The private key stays with the caller, who only gets asked to sign the bytes from
//! [`ImageInfo::signed_bytes`] and [`bulb_core::update::confirm_signed_bytes`].

use std::time::Duration;

use bulb_core::update::{
    confirm_signed_bytes, ImageInfo, UpdateError, UpdateOutcome, UpdatePhase, UpdateRequest,
    UpdateStatus, BEGIN_LEN, CONFIRM_LEN, DATA_HEADER_LEN, MAX_UPDATE_LEN, NONCE_LEN,
    SIGNATURE_LEN,
};
use sha2::{Digest, Sha256};

#[cfg(feature = "owner")]
pub mod owner;

pub const CONFIRM_TIMEOUT: Duration = Duration::from_secs(60);
/// A new image must run for this long before the firmware will accept a confirmation.
pub const TRIAL_SETTLE_TIME: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum Error<E> {
    #[error("{0}")]
    Adapter(E),
    #[error("{0}")]
    Command(String),
    #[error("{0}")]
    Transport(String),
    #[error("update refused: {0}")]
    Update(UpdateError),
}

/// One ordered connection. Futures may borrow local, non-Send browser objects.
/// Wrap platform errors in Error::Adapter and decoded refusals in Error::Update.
#[allow(async_fn_in_trait)]
pub trait UpdateTransport {
    type Error;
    /// Local acknowledged write limit, including the update header.
    fn write_limit(&self) -> usize {
        MAX_UPDATE_LEN
    }
    /// Some Bluetooth stacks take a full transport timeout to return a rejected write.
    /// Avoid asking a fresh trial to confirm while it would still return Busy.
    fn trial_delay(&self) -> Duration {
        TRIAL_SETTLE_TIME
    }
    /// Write with response, waiting for the bulb to handle the request.
    async fn write_update(&self, message: &[u8]) -> Result<(), Error<Self::Error>>;
    async fn read_update(&self) -> Result<Vec<u8>, Error<Self::Error>>;
}

/// Name of the firmware crate, which its app descriptor carries.
const PROJECT: &str = "bulb-fw-esp32c3";
/// Chip ID of the ESP32-C3 in `esp_image_header_t`.
const ESP32C3: u16 = 5;
/// Attempts at the same data before giving up.
const RETRIES: u32 = 3;

/// A validated image version and the three bytes the bulb can report.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FirmwareVersion {
    pub numbers: [u8; 3],
    prerelease: bool,
}

impl FirmwareVersion {
    /// Accept local SemVer builds as well as release versions.
    pub fn parse(text: &str) -> Option<Self> {
        let version = semver::Version::parse(text).ok()?;
        Some(Self {
            numbers: [
                version.major.try_into().ok()?,
                version.minor.try_into().ok()?,
                version.patch.try_into().ok()?,
            ],
            prerelease: !version.pre.is_empty(),
        })
    }

    /// The bulb cannot report a suffix. Treat it as running the release so
    /// installing its release candidate also requires downgrade approval.
    pub fn is_downgrade_from(self, installed: [u8; 3]) -> bool {
        self.numbers < installed || (self.numbers == installed && self.prerelease)
    }
}

/// An `app.bin` with a matching chip, project and trailing SHA-256 digest.
/// The digest detects corruption and does not authenticate the publisher.
#[derive(Debug, Clone)]
pub struct FirmwareImage {
    bytes: Vec<u8>,
    version: String,
}

impl FirmwareImage {
    pub fn parse(bytes: Vec<u8>) -> Result<Self, String> {
        let invalid = |why: &str| format!("this isn't a firmware image: {why}");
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

pub async fn read_status<T: UpdateTransport>(
    transport: &T,
) -> Result<UpdateStatus, Error<T::Error>> {
    let raw = transport.read_update().await?;
    UpdateStatus::decode(&raw)
        .ok_or_else(|| Error::Transport("unreadable update status from the bulb".into()))
}

async fn write<T: UpdateTransport>(
    transport: &T,
    request: UpdateRequest<'_>,
) -> Result<(), Error<T::Error>> {
    let mut message = [0; MAX_UPDATE_LEN];
    let len = request
        .encode(&mut message)
        .ok_or_else(|| Error::Transport("update message too long".into()))?;
    transport.write_update(&message[..len]).await
}

/// Write one message. If the bulb refuses it, ask why.
async fn request<T: UpdateTransport>(
    transport: &T,
    message: UpdateRequest<'_>,
) -> Result<(), Error<T::Error>> {
    let Err(err) = write(transport, message).await else {
        return Ok(());
    };
    match read_status(transport).await {
        Ok(UpdateStatus {
            error: Some(reason),
            ..
        }) => Err(Error::Update(reason)),
        _ => Err(err),
    }
}

/// Send `image`, signed by `sign`, and tell the bulb to restart into it. Follow up with
/// [`confirm_in_slot`] on a new connection, or the bulb goes back to its previous firmware.
pub async fn send<T: UpdateTransport>(
    transport: &T,
    image: &FirmwareImage,
    sign: impl FnOnce(&[u8]) -> Result<[u8; SIGNATURE_LEN], Error<T::Error>>,
    progress: impl FnMut(usize),
) -> Result<(), Error<T::Error>> {
    send_inner(transport, image, |_, bytes| sign(bytes), progress, false).await
}

/// Send with a reviewed starting slot. Always follow this with [`confirm_in_slot`].
/// If the reboot interrupts both the Install reply and its status read, this returns
/// `Ok(())` to allow verification. Only confirmation proves the new image is running.
pub async fn send_with_status<T: UpdateTransport>(
    transport: &T,
    image: &FirmwareImage,
    sign: impl FnOnce(&UpdateStatus, &[u8]) -> Result<[u8; SIGNATURE_LEN], Error<T::Error>>,
    progress: impl FnMut(usize),
) -> Result<(), Error<T::Error>> {
    send_inner(transport, image, sign, progress, true).await
}

async fn send_inner<T: UpdateTransport>(
    transport: &T,
    image: &FirmwareImage,
    sign: impl FnOnce(&UpdateStatus, &[u8]) -> Result<[u8; SIGNATURE_LEN], Error<T::Error>>,
    mut progress: impl FnMut(usize),
    verify_slot: bool,
) -> Result<(), Error<T::Error>> {
    if transport.write_limit() < BEGIN_LEN {
        return Err(Error::Transport(
            "this connection's packets are too small for an update".into(),
        ));
    }
    request(transport, UpdateRequest::Challenge).await?;
    let status = read_status(transport).await?;
    if !status.claimed {
        return Err(Error::Update(UpdateError::Unclaimed));
    }
    let step = usize::from(status.max_data).min(
        transport
            .write_limit()
            .min(MAX_UPDATE_LEN)
            .saturating_sub(DATA_HEADER_LEN),
    ) & !3;
    if step + DATA_HEADER_LEN < BEGIN_LEN {
        return Err(Error::Transport(
            "this connection's packets are too small for an update".into(),
        ));
    }

    let info = image.info();
    let signature = sign(&status, &info.signed_bytes(&status.nonce))?;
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
        match write(transport, UpdateRequest::Data { offset, bytes }).await {
            Ok(()) => {
                sent += bytes.len();
                failures = 0;
            }
            Err(err) => {
                // Either the message or its reply got lost, and the bulb knows which.
                let status = read_status(transport).await?;
                if let Some(reason) = status.error {
                    if reason != UpdateError::OutOfOrder {
                        return Err(Error::Update(reason));
                    }
                }
                if status.phase != UpdatePhase::Receiving {
                    return Err(err);
                }
                // Writes are acknowledged one at a time. Only this packet can be in doubt.
                let received = status.received as usize;
                if received == sent + bytes.len() {
                    sent = received;
                    failures = 0;
                } else if received == sent {
                    failures += 1;
                    if failures > RETRIES {
                        return Err(err);
                    }
                } else {
                    return Err(Error::Transport("unexpected firmware update offset".into()));
                }
            }
        }
        progress(sent);
    }
    let Err(err) = write(transport, UpdateRequest::Install).await else {
        return Ok(());
    };
    if !matches!(err, Error::Adapter(_)) {
        return Err(err);
    }
    // A restart can race the last reply. Never repeat Install or attribute an
    // earlier successful installation of the same image to this transfer.
    match read_status(transport).await {
        Ok(status)
            if status.error.is_none()
                && status.image_id == info.id()
                && matches!(status.phase, UpdatePhase::Restarting | UpdatePhase::Trial) =>
        {
            Ok(())
        }
        Ok(UpdateStatus {
            error: Some(reason),
            ..
        }) => Err(Error::Update(reason)),
        // A live reply rules out losing the connection to a reboot. In particular,
        // Idle/Kept can describe an earlier install of this exact image.
        Ok(_) => Err(Error::Command(
            "the bulb did not start the selected firmware update".into(),
        )),
        // Only callers with the original slot can distinguish an old installation
        // of the same image from a lost reply. Never repeat the Install write.
        Err(Error::Adapter(_)) if verify_slot => Ok(()),
        Err(Error::Adapter(_)) => Err(err),
        Err(other) => Err(other),
    }
}

/// Confirm without knowing the pre-update slot. This cannot distinguish a previous
/// installation of the same image. Prefer [`confirm_in_slot`] when sending an update.
pub async fn confirm<T: UpdateTransport, F: std::future::Future<Output = ()>>(
    transport: &T,
    image: &FirmwareImage,
    sleep: impl FnMut(Duration) -> F,
    sign: impl FnMut(&[u8]) -> Result<[u8; SIGNATURE_LEN], Error<T::Error>>,
) -> Result<(), Error<T::Error>> {
    confirm_impl(transport, image, None, sleep, sign).await
}

/// Ask a bulb that restarted into `image` to keep it, signing the trial confirmation nonce with
/// the owner's key. Bound the entire future with [`CONFIRM_TIMEOUT`], including I/O.
/// Supply a runtime timer for `sleep`. Only a claimed trial can be signed.
/// Pass the opposite of the slot running before the update (0 or 1).
pub async fn confirm_in_slot<T: UpdateTransport, F: std::future::Future<Output = ()>>(
    transport: &T,
    image: &FirmwareImage,
    expected_slot: u8,
    sleep: impl FnMut(Duration) -> F,
    sign: impl FnMut(&[u8]) -> Result<[u8; SIGNATURE_LEN], Error<T::Error>>,
) -> Result<(), Error<T::Error>> {
    confirm_impl(transport, image, Some(expected_slot), sleep, sign).await
}

async fn confirm_impl<T: UpdateTransport, F: std::future::Future<Output = ()>>(
    transport: &T,
    image: &FirmwareImage,
    expected_slot: Option<u8>,
    mut sleep: impl FnMut(Duration) -> F,
    mut sign: impl FnMut(&[u8]) -> Result<[u8; SIGNATURE_LEN], Error<T::Error>>,
) -> Result<(), Error<T::Error>> {
    let image_id = image.info().id();
    let rollback = || {
        Error::Command(
            "the new firmware didn't start, so the bulb went back to the previous one".into(),
        )
    };
    let check_slot = |status: &UpdateStatus| {
        // Restarting still reports the old slot. A rollback also runs there.
        if matches!(
            (status.phase, status.outcome),
            (UpdatePhase::Trial, _) | (UpdatePhase::Idle, UpdateOutcome::Kept)
        ) && expected_slot.is_some_and(|slot| slot > 1 || status.slot != slot)
        {
            return Err(Error::Command(
                "the bulb didn't switch to the expected firmware slot".into(),
            ));
        }
        Ok(())
    };
    let mut cached_sig: Option<([u8; NONCE_LEN], [u8; SIGNATURE_LEN])> = None;

    loop {
        let status = read_status(transport).await?;
        check_slot(&status)?;
        let ours = status.image_id == image_id;
        match (status.phase, status.outcome) {
            (UpdatePhase::Trial, _) if ours => {
                if !status.claimed {
                    return Err(Error::Update(UpdateError::Unclaimed));
                }
                if transport.write_limit() < CONFIRM_LEN
                    || usize::from(status.max_data) + DATA_HEADER_LEN < CONFIRM_LEN
                {
                    return Err(Error::Transport(
                        "this connection's packets are too small to confirm the update".into(),
                    ));
                }
                let delay = transport.trial_delay();
                if cached_sig.is_none() && !delay.is_zero() {
                    sleep(delay).await;
                }
                let signature = match cached_sig {
                    Some((nonce, sig)) if status.nonce == nonce && nonce != [0; NONCE_LEN] => sig,
                    _ => {
                        request(transport, UpdateRequest::Challenge).await?;
                        let challenged = read_status(transport).await?;
                        check_slot(&challenged)?;
                        if !challenged.claimed {
                            return Err(Error::Update(UpdateError::Unclaimed));
                        }
                        if challenged.phase == UpdatePhase::Idle
                            && challenged.outcome == UpdateOutcome::Kept
                            && challenged.image_id == image_id
                        {
                            return Ok(());
                        }
                        if challenged.phase != UpdatePhase::Trial || challenged.image_id != image_id
                        {
                            return Err(rollback());
                        }
                        let sig = sign(&confirm_signed_bytes(&challenged.nonce, &image_id))?;
                        cached_sig = Some((challenged.nonce, sig));
                        sig
                    }
                };
                let Err(err) = write(
                    transport,
                    UpdateRequest::Confirm {
                        signature: &signature,
                    },
                )
                .await
                else {
                    return Ok(());
                };
                // The bulb may have committed the trial before its reply was lost.
                let err = match read_status(transport).await {
                    Ok(reply) => {
                        check_slot(&reply)?;
                        if reply.phase == UpdatePhase::Idle
                            && reply.outcome == UpdateOutcome::RolledBack
                        {
                            return Err(rollback());
                        }
                        if reply.phase == UpdatePhase::Idle
                            && reply.outcome == UpdateOutcome::Kept
                            && reply.image_id == image_id
                            && reply.error.is_none()
                        {
                            return Ok(());
                        }
                        reply.error.map(Error::Update).unwrap_or(err)
                    }
                    Err(_) => err,
                };
                if !matches!(err, Error::Update(UpdateError::Busy)) {
                    return Err(err);
                }
            }
            (UpdatePhase::Idle, UpdateOutcome::Kept) if ours => return Ok(()),
            (UpdatePhase::Restarting, _) if ours => {}
            _ => return Err(rollback()),
        }
        sleep(Duration::from_millis(500)).await;
    }
}
