//! Which app slot starts, in the `otadata` format of ESP-IDF's bootloader.
//!
//! Two sectors hold one entry each. The bootloader starts the slot of the valid entry with the
//! highest sequence number. It turns a `New` entry into `Pending` before the first start and into
//! `Aborted` if it finds it still pending on the next one, so an image that never gets confirmed
//! runs once. ESP-IDF v5.5 does this in `components/bootloader_support/src/bootloader_utility.c`.

use bulb_core::update::IMAGE_ID_LEN;

use super::{UpdateArea::BootSelect, UpdateHal, SECTOR};
use crate::hal::FlashError;
use crate::storage::crc32;

const ENTRY_LEN: usize = 32;
const NO_ID: [u8; IMAGE_ID_LEN] = [0xFF; IMAGE_ID_LEN];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
enum ImageState {
    New = 0,
    Pending = 1,
    Valid = 2,
    Invalid = 3,
    Aborted = 4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    seq: u32,
    /// Name of the image. The bootloader preserves this field but doesn't use it.
    id: [u8; IMAGE_ID_LEN],
    state: ImageState,
}

impl Entry {
    fn slot(&self) -> u8 {
        (self.seq.wrapping_sub(1) % 2) as u8
    }

    fn can_start(&self) -> bool {
        !matches!(self.state, ImageState::Invalid | ImageState::Aborted)
    }

    fn encode(&self) -> [u8; ENTRY_LEN] {
        let mut raw = [0xFF; ENTRY_LEN];
        raw[..4].copy_from_slice(&self.seq.to_le_bytes());
        raw[4..24].copy_from_slice(&self.id);
        raw[24..28].copy_from_slice(&(self.state as u32).to_le_bytes());
        raw[28..].copy_from_slice(&seq_crc(self.seq).to_le_bytes());
        raw
    }

    fn decode(raw: &[u8; ENTRY_LEN]) -> Option<Self> {
        let word = |at: usize| {
            raw[at..]
                .first_chunk()
                .map_or(u32::MAX, |b| u32::from_le_bytes(*b))
        };
        let seq = word(0);
        if seq == 0 || seq == u32::MAX || word(28) != seq_crc(seq) {
            return None;
        }
        Some(Self {
            seq,
            id: *raw[4..].first_chunk()?,
            state: match word(24) {
                0 => ImageState::New,
                1 => ImageState::Pending,
                3 => ImageState::Invalid,
                4 => ImageState::Aborted,
                // The bootloader starts anything else without a trial.
                _ => ImageState::Valid,
            },
        })
    }
}

/// ESP-IDF starts this CRC from 0 instead of `u32::MAX`. Inverting the four bytes cancels that.
fn seq_crc(seq: u32) -> u32 {
    crc32(&(!seq).to_le_bytes())
}

/// How the newest update ended, going by what the bootloader left in flash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LastUpdate {
    None,
    /// The running image is new and not confirmed.
    Trial([u8; IMAGE_ID_LEN]),
    Kept([u8; IMAGE_ID_LEN]),
    RolledBack([u8; IMAGE_ID_LEN]),
}

struct Table([Option<Entry>; 2]);

impl Table {
    fn read(hal: &mut dyn UpdateHal) -> Result<Self, FlashError> {
        let mut entries = [None; 2];
        for (sector, entry) in entries.iter_mut().enumerate() {
            let mut raw = [0; ENTRY_LEN];
            hal.read(BootSelect, sector * SECTOR, &mut raw)?;
            *entry = Entry::decode(&raw);
        }
        Ok(Self(entries))
    }

    /// Sector and entry with the highest sequence number among those that pass `filter`.
    fn newest(&self, filter: impl Fn(&Entry) -> bool) -> Option<(usize, Entry)> {
        let found = self.0.iter().copied().enumerate();
        found
            .filter_map(|(sector, entry)| Some((sector, entry.filter(&filter)?)))
            .max_by_key(|(_, entry)| entry.seq)
    }

    /// Replace the entry in `sector` with the newest one, for `slot`.
    fn select(
        &mut self,
        hal: &mut dyn UpdateHal,
        sector: usize,
        slot: u8,
        id: [u8; IMAGE_ID_LEN],
        state: ImageState,
    ) -> Result<(), FlashError> {
        let mut seq = self
            .newest(|_| true)
            .map_or(0, |(_, entry)| entry.seq)
            .checked_add(1)
            .filter(|&s| s < u32::MAX)
            .ok_or(FlashError::OutOfBounds)?;
        let mut entry = Entry { seq, id, state };
        if entry.slot() != slot {
            seq = seq
                .checked_add(1)
                .filter(|&s| s < u32::MAX)
                .ok_or(FlashError::OutOfBounds)?;
            entry.seq = seq;
        }
        self.write(hal, sector, entry)
    }

    fn write(
        &mut self,
        hal: &mut dyn UpdateHal,
        sector: usize,
        entry: Entry,
    ) -> Result<(), FlashError> {
        let offset = sector * SECTOR;
        hal.erase_sector(BootSelect, sector)?;
        hal.write(BootSelect, offset, &entry.encode())?;
        let mut raw = [0; ENTRY_LEN];
        hal.read(BootSelect, offset, &mut raw)?;
        self.0[sector] = Entry::decode(&raw);
        if self.0[sector] != Some(entry) {
            return Err(FlashError::IoError);
        }
        Ok(())
    }
}

pub fn last_update(hal: &mut dyn UpdateHal) -> Result<LastUpdate, FlashError> {
    let running = hal.running_slot();
    Ok(match Table::read(hal)?.newest(|_| true) {
        None => LastUpdate::None,
        Some((_, entry)) if entry.id == NO_ID => LastUpdate::None,
        Some((_, entry)) if entry.slot() != running => LastUpdate::RolledBack(entry.id),
        Some((_, entry)) => match entry.state {
            ImageState::Pending | ImageState::New => LastUpdate::Trial(entry.id),
            ImageState::Valid => LastUpdate::Kept(entry.id),
            ImageState::Invalid | ImageState::Aborted => LastUpdate::RolledBack(entry.id),
        },
    })
}

/// Make sure that the bootloader has a reason to start the running slot, before the other slot is
/// touched. It can be running without one, after the selected image was damaged.
///
/// Fails while the running image is on trial, because the other slot then holds the way back.
pub fn keep_running_slot(hal: &mut dyn UpdateHal) -> Result<(), FlashError> {
    let running = hal.running_slot();
    let mut table = Table::read(hal)?;
    let selected = table.newest(Entry::can_start);
    if let Some((_, entry)) = selected.filter(|(_, entry)| entry.slot() == running) {
        return match entry.state {
            ImageState::New | ImageState::Pending => Err(FlashError::FirmwareOnTrial),
            _ => Ok(()),
        };
    }
    let sector = selected.map_or(0, |(sector, _)| 1 - sector);
    table.select(hal, sector, running, NO_ID, ImageState::Valid)
}

/// Start the spare slot once. [`keep_running_slot`] must have run first, so that there is a way
/// back. The entry of the running slot stays as it is.
pub fn try_spare_slot(hal: &mut dyn UpdateHal, id: [u8; IMAGE_ID_LEN]) -> Result<(), FlashError> {
    let running = hal.running_slot();
    let mut table = Table::read(hal)?;
    match table.newest(Entry::can_start) {
        Some((sector, entry)) if entry.slot() == running => {
            table.select(hal, 1 - sector, 1 - running, id, ImageState::New)
        }
        _ => Err(FlashError::NotInitialized),
    }
}

/// Keep starting the running slot. If power fails in here, the previous image starts instead.
pub fn confirm_running_slot(hal: &mut dyn UpdateHal) -> Result<(), FlashError> {
    let running = hal.running_slot();
    let mut table = Table::read(hal)?;
    match table.newest(Entry::can_start) {
        Some((sector, entry)) if entry.slot() == running => {
            let state = ImageState::Valid;
            table.write(hal, sector, Entry { state, ..entry })
        }
        _ => Err(FlashError::NotInitialized),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_match_the_bootloader_format() {
        // Written by ESP-IDF's bootloader v5.5.7 in QEMU.
        let mut raw = [0xFF; ENTRY_LEN];
        raw[..4].copy_from_slice(&[1, 0, 0, 0]);
        raw[24..].copy_from_slice(&[2, 0, 0, 0, 0x9a, 0x98, 0x43, 0x47]);
        let entry = Entry::decode(&raw).unwrap();
        assert_eq!((entry.seq, entry.slot()), (1, 0));
        assert_eq!((entry.state, entry.id), (ImageState::Valid, NO_ID));
        assert_eq!(entry.encode(), raw);
        assert_eq!(Entry::decode(&[0xFF; ENTRY_LEN]), None);
        assert_eq!(Entry::decode(&[0; ENTRY_LEN]), None);

        // ESP-IDF rejects seq == 0 even with a matching CRC.
        let mut zero_seq = [0xFF; ENTRY_LEN];
        zero_seq[..4].copy_from_slice(&0u32.to_le_bytes());
        zero_seq[24..28].copy_from_slice(&(ImageState::Valid as u32).to_le_bytes());
        zero_seq[28..].copy_from_slice(&seq_crc(0).to_le_bytes());
        assert_eq!(Entry::decode(&zero_seq), None);
    }
}
