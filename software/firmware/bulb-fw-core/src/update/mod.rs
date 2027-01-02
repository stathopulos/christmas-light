//! Firmware updates over Bluetooth, for a bulb that somebody claimed over USB.
//!
//! The image goes to the app slot that is not running. Its first bytes stay in RAM until the
//! signature and the digest of what is in flash are both right, so the bootloader never sees
//! unchecked data as an app. The new image then runs on trial: unless a client confirms it over
//! the same link that would carry the next update, any restart brings the previous image back.

mod app;
pub mod boot_select;
pub mod console;
pub mod owner;

use bulb_core::update::{
    confirm_signed_bytes, ImageInfo, UpdateError, UpdateOutcome, UpdatePhase, UpdateRequest,
    UpdateStatus, IMAGE_ID_LEN, NONCE_LEN, SIGNATURE_LEN,
};
use ed25519_dalek::Signature;
use sha2::{Digest, Sha256};

use crate::hal::{FlashError, FW_VERSION_MAJOR, FW_VERSION_MINOR, FW_VERSION_PATCH};
use boot_select::LastUpdate;
use owner::{usable_key, OwnerState};

/// Flash erase unit.
pub const SECTOR: usize = 4096;
/// Leading bytes of the image that are written last.
const HEAD_LEN: usize = 256;
/// A sender that goes quiet for this long has left.
pub const IDLE_TIMEOUT_MS: u64 = 30_000;
/// Time for the reply to `Install` to reach the sender.
pub const RESTART_DELAY_MS: u64 = 500;
/// How long a new image must have run before it can be confirmed.
pub const TRIAL_MIN_MS: u64 = 10_000;
/// Without a confirmation, the bulb restarts into the previous image after this long.
pub const TRIAL_MAX_MS: u64 = 5 * 60_000;

/// Flash areas that updates use. The slot that is running is out of reach on purpose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateArea {
    SpareSlot,
    /// `otadata`, two sectors.
    BootSelect,
    /// `owner`, two sectors.
    Owner,
}

/// Board support for updates. Offsets are relative to the area, and aligned like
/// [`crate::NorFlash`].
pub trait UpdateHal {
    /// App slot that is running, 0 or 1.
    fn running_slot(&self) -> u8;
    /// Size of an app slot in bytes.
    fn slot_len(&self) -> usize;
    fn read(&mut self, area: UpdateArea, offset: usize, out: &mut [u8]) -> Result<(), FlashError>;
    fn write(&mut self, area: UpdateArea, offset: usize, data: &[u8]) -> Result<(), FlashError>;
    fn erase_sector(&mut self, area: UpdateArea, sector: usize) -> Result<(), FlashError>;
    /// Whether the installed bootloader returns to the previous image if a new one fails.
    fn can_roll_back(&mut self) -> bool;
    fn fill_random(&mut self, out: &mut [u8]);
}

/// Where a request came from. A transfer belongs to the link that started it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateLink {
    Bluetooth,
    Console,
}

/// What the board must do after [`Updater::tick`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateAction {
    None,
    Restart,
}

struct Transfer {
    link: UpdateLink,
    image: ImageInfo,
    received: usize,
    head: [u8; HEAD_LEN],
    last_ms: u64,
}

#[derive(Debug, Clone, Copy)]
struct Trial {
    started_ms: u64,
}

/// The receiving side of an update.
#[derive(Default)]
pub struct Updater {
    owner: OwnerState,
    nonce: Option<(UpdateLink, [u8; NONCE_LEN])>,
    transfer: Option<Transfer>,
    trial: Option<Trial>,
    restart_at_ms: Option<u64>,
    error: Option<(UpdateLink, UpdateError)>,
    outcome: Option<UpdateOutcome>,
    image_id: [u8; IMAGE_ID_LEN],
}

impl Updater {
    pub fn boot(hal: Option<&mut dyn UpdateHal>, now_ms: u64) -> Self {
        let mut updater = Self::default();
        let Some(hal) = hal else {
            return updater;
        };
        updater.owner = owner::load(hal);
        // Missing a trial would let it change settings and outlast its time limit, so one failed
        // read must not hide it.
        let last = (0..3).find_map(|_| boot_select::last_update(hal).ok());
        match last.unwrap_or(LastUpdate::None) {
            LastUpdate::Trial(id) => {
                updater.image_id = id;
                updater.trial = Some(Trial { started_ms: now_ms });
            }
            LastUpdate::Kept(id) => updater.finished(UpdateOutcome::Kept, id),
            LastUpdate::RolledBack(id) => updater.finished(UpdateOutcome::RolledBack, id),
            LastUpdate::None => {}
        }
        updater
    }

    fn finished(&mut self, outcome: UpdateOutcome, id: [u8; IMAGE_ID_LEN]) {
        self.outcome = Some(outcome);
        self.image_id = id;
    }

    pub fn owner(&self) -> OwnerState {
        self.owner
    }

    /// Running an image that a restart would undo.
    pub fn on_trial(&self) -> bool {
        self.trial.is_some()
    }

    /// Keep standby light sleep from pausing Bluetooth and USB while an update is underway,
    /// restarting, or on trial.
    #[inline]
    pub fn keeps_awake(&self) -> bool {
        self.on_trial() || self.transfer.is_some() || self.restart_at_ms.is_some()
    }

    /// Take a message. An error ends the transfer, except for data that arrives out of order,
    /// which the sender can repeat from [`UpdateStatus::received`].
    pub fn handle(
        &mut self,
        hal: Option<&mut dyn UpdateHal>,
        raw: &[u8],
        link: UpdateLink,
        battery_ok: bool,
        now_ms: u64,
    ) -> Result<(), UpdateError> {
        let result = self.dispatch(hal, raw, link, battery_ok, now_ms);
        self.error = result.err().map(|reason| (link, reason));
        if !matches!(
            result,
            Ok(()) | Err(UpdateError::OutOfOrder | UpdateError::Busy)
        ) {
            self.transfer = None;
        }
        result
    }

    fn dispatch(
        &mut self,
        hal: Option<&mut dyn UpdateHal>,
        raw: &[u8],
        link: UpdateLink,
        battery_ok: bool,
        now_ms: u64,
    ) -> Result<(), UpdateError> {
        let hal = hal.ok_or(UpdateError::Unsupported)?;
        if self.restart_at_ms.is_some() || self.transfer.as_ref().is_some_and(|t| t.link != link) {
            return Err(UpdateError::Busy);
        }
        match UpdateRequest::decode(raw).ok_or(UpdateError::Malformed)? {
            UpdateRequest::Challenge => {
                self.transfer = None;
                let mut nonce = [0; NONCE_LEN];
                hal.fill_random(&mut nonce);
                self.nonce = Some((link, nonce));
            }
            UpdateRequest::Begin { image, signature } => {
                self.transfer = None;
                // Used up whether or not the signature turns out to be right.
                let nonce = self.take_nonce(link).ok_or(UpdateError::OutOfOrder)?;
                self.check_signature(&image.signed_bytes(&nonce), signature)?;
                self.check_offer(hal, &image, battery_ok)?;
                boot_select::keep_running_slot(hal).map_err(flash_error)?;
                // Also stops the old image in this slot from starting again.
                hal.erase_sector(UpdateArea::SpareSlot, 0)
                    .map_err(flash_error)?;
                self.transfer = Some(Transfer {
                    link,
                    image,
                    received: 0,
                    head: [0; HEAD_LEN],
                    last_ms: now_ms,
                });
            }
            UpdateRequest::Data { offset, bytes } => {
                let transfer = self.transfer.as_mut().ok_or(UpdateError::OutOfOrder)?;
                transfer.last_ms = now_ms;
                if offset as usize != transfer.received {
                    return Err(UpdateError::OutOfOrder);
                }
                transfer.receive(hal, bytes)?;
            }
            UpdateRequest::Install => {
                let transfer = self.transfer.as_ref().ok_or(UpdateError::OutOfOrder)?;
                transfer.install(hal)?;
                self.outcome = None;
                self.image_id = transfer.image.id();
                self.transfer = None;
                self.restart_at_ms = Some(now_ms + RESTART_DELAY_MS);
            }
            UpdateRequest::Confirm { signature } => match self.trial {
                Some(trial) => {
                    if now_ms.saturating_sub(trial.started_ms) < TRIAL_MIN_MS {
                        return Err(UpdateError::Busy);
                    }
                    let nonce = self.take_nonce(link).ok_or(UpdateError::OutOfOrder)?;
                    self.check_signature(&confirm_signed_bytes(&nonce, &self.image_id), signature)?;
                    boot_select::confirm_running_slot(hal).map_err(flash_error)?;
                    self.trial = None;
                    self.outcome = Some(UpdateOutcome::Kept);
                }
                // A sender that repeats itself can be a moment too late.
                None if self.outcome == Some(UpdateOutcome::Kept) => {}
                None => return Err(UpdateError::OutOfOrder),
            },
            UpdateRequest::Cancel => self.transfer = None,
        }
        Ok(())
    }

    fn take_nonce(&mut self, link: UpdateLink) -> Option<[u8; NONCE_LEN]> {
        if self.nonce.is_some_and(|(nonce_link, _)| nonce_link == link) {
            self.nonce.take().map(|(_, nonce)| nonce)
        } else {
            None
        }
    }

    fn check_offer(
        &self,
        hal: &mut dyn UpdateHal,
        image: &ImageInfo,
        battery_ok: bool,
    ) -> Result<(), UpdateError> {
        if !matches!(self.owner, OwnerState::Key(_)) {
            return Err(UpdateError::Unclaimed);
        }
        if self.on_trial() {
            return Err(UpdateError::Busy);
        }
        if !battery_ok {
            return Err(UpdateError::LowBattery);
        }
        let len = image.len as usize;
        if len <= HEAD_LEN || len > hal.slot_len() || !len.is_multiple_of(4) {
            return Err(UpdateError::WrongImage);
        }
        if !hal.can_roll_back() {
            return Err(UpdateError::Unsupported);
        }
        Ok(())
    }

    fn check_signature(
        &self,
        signed: &[u8],
        signature: &[u8; SIGNATURE_LEN],
    ) -> Result<(), UpdateError> {
        let OwnerState::Key(key) = &self.owner else {
            return Err(UpdateError::Unclaimed);
        };
        usable_key(key)
            .and_then(|key| {
                let signature = Signature::from_bytes(signature);
                key.verify_strict(signed, &signature).ok()
            })
            .ok_or(UpdateError::BadSignature)
    }

    /// The client on `link` left. Only state belonging to that link is cleared.
    pub fn link_lost(&mut self, link: UpdateLink) {
        // A new sender must not mistake the previous client's refusal for its own.
        if self.error.is_some_and(|(source, _)| source == link) {
            self.error = None;
        }
        if self.nonce.is_some_and(|(nonce_link, _)| nonce_link == link) {
            self.nonce = None;
        }
        if self.transfer.as_ref().is_some_and(|t| t.link == link) {
            self.transfer = None;
        }
    }

    /// Run timeouts. Call this from the main loop.
    pub fn tick(&mut self, now_ms: u64) -> UpdateAction {
        let since = |then: u64| now_ms.saturating_sub(then);
        if self
            .transfer
            .as_ref()
            .is_some_and(|t| since(t.last_ms) >= IDLE_TIMEOUT_MS)
        {
            self.transfer = None;
        }
        if let Some(trial) = self.trial {
            if since(trial.started_ms) >= TRIAL_MAX_MS {
                return UpdateAction::Restart;
            }
        }
        if self.restart_at_ms.is_some_and(|at| now_ms >= at) {
            self.restart_at_ms = None;
            return UpdateAction::Restart;
        }
        UpdateAction::None
    }

    /// Change the owner, which ends any transfer from the previous one.
    pub fn set_owner(
        &mut self,
        hal: Option<&mut dyn UpdateHal>,
        key: Option<&[u8; bulb_core::update::PUBLIC_KEY_LEN]>,
    ) -> Result<(), owner::OwnerError> {
        let hal = hal.ok_or(FlashError::NotInitialized)?;
        self.transfer = None;
        self.nonce = None;
        let result = owner::store(hal, key);
        self.owner = owner::load(hal);
        result
    }

    /// `max_message` is the longest message that this link carries.
    pub fn status(&self, running_slot: u8, max_message: usize) -> UpdateStatus {
        let phase = if self.restart_at_ms.is_some() {
            UpdatePhase::Restarting
        } else if self.transfer.is_some() {
            UpdatePhase::Receiving
        } else if self.on_trial() {
            UpdatePhase::Trial
        } else {
            UpdatePhase::Idle
        };
        let max_message = max_message.min(bulb_core::update::MAX_UPDATE_LEN);
        let max_data = max_message.saturating_sub(bulb_core::update::DATA_HEADER_LEN);
        UpdateStatus {
            phase,
            claimed: matches!(self.owner, OwnerState::Key(_)),
            error: self.error.map(|(_, reason)| reason),
            outcome: self.outcome.unwrap_or(UpdateOutcome::None),
            received: self.transfer.as_ref().map_or(0, |t| t.received as u32),
            max_data: (max_data & !3) as u8,
            slot: running_slot,
            fw_version: [FW_VERSION_MAJOR, FW_VERSION_MINOR, FW_VERSION_PATCH],
            nonce: self.nonce.map_or([0; NONCE_LEN], |(_, nonce)| nonce),
            image_id: self.image_id,
        }
    }
}

impl Transfer {
    fn receive(&mut self, hal: &mut dyn UpdateHal, bytes: &[u8]) -> Result<(), UpdateError> {
        let start = self.received;
        let end = start + bytes.len();
        if bytes.is_empty() || !bytes.len().is_multiple_of(4) || end > self.image.len as usize {
            return Err(UpdateError::Malformed);
        }
        let held = bytes.len().min(HEAD_LEN.saturating_sub(start));
        let (head, body) = bytes.split_at(held);
        if held > 0 {
            self.head[start..start + held].copy_from_slice(head);
        }
        // Erase one sector at a time, just before it is needed. Each takes the length of a frame
        // or two, and the data in between lets the lights catch up. `Begin` erased the first one.
        for sector in start.div_ceil(SECTOR).max(1)..end.div_ceil(SECTOR) {
            hal.erase_sector(UpdateArea::SpareSlot, sector)
                .map_err(flash_error)?;
        }
        if !body.is_empty() {
            hal.write(UpdateArea::SpareSlot, start + held, body)
                .map_err(flash_error)?;
        }
        self.received = end;
        Ok(())
    }

    /// Check what is in flash, make it a valid app and start it once.
    fn install(&self, hal: &mut dyn UpdateHal) -> Result<(), UpdateError> {
        let len = self.image.len as usize;
        if self.received != len {
            return Err(UpdateError::OutOfOrder);
        }
        let mut hash = Sha256::new_with_prefix(self.head);
        let mut buf = [0; HEAD_LEN];
        for offset in (HEAD_LEN..len).step_by(HEAD_LEN) {
            let chunk = &mut buf[..HEAD_LEN.min(len - offset)];
            hal.read(UpdateArea::SpareSlot, offset, chunk)
                .map_err(flash_error)?;
            hash.update(&*chunk);
        }
        if hash.finalize()[..] != self.image.digest {
            return Err(UpdateError::Corrupt);
        }
        // Magic byte and chip ID of `esp_image_header_t`.
        if self.head[0] != 0xE9 || self.head[12..14] != [5, 0] {
            return Err(UpdateError::WrongImage);
        }
        hal.write(UpdateArea::SpareSlot, 0, &self.head)
            .map_err(flash_error)?;
        hal.read(UpdateArea::SpareSlot, 0, &mut buf)
            .map_err(flash_error)?;
        if buf != self.head {
            return Err(UpdateError::Flash);
        }
        boot_select::try_spare_slot(hal, self.image.id()).map_err(flash_error)
    }
}

fn flash_error(err: FlashError) -> UpdateError {
    match err {
        FlashError::FirmwareOnTrial => UpdateError::Busy,
        _ => UpdateError::Flash,
    }
}
