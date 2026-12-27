//! The public key of the bulb's owner, in its own two flash sectors.
//!
//! A new record goes to the sector that does not hold the current one, which is erased afterwards.
//! Losing power on the way leaves the old or the new owner. A damaged record is no owner at all,
//! and a bulb without an owner refuses every update.

use bulb_core::update::PUBLIC_KEY_LEN;
use ed25519_dalek::VerifyingKey;

use super::{UpdateArea::Owner as Area, UpdateHal, SECTOR};
use crate::hal::FlashError;
use crate::storage::crc32;

const MAGIC: [u8; 4] = *b"BOWN";
const VERSION: u8 = 1;
const RECORD_LEN: usize = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Record {
    seq: u32,
    /// `None` records that the owner gave the bulb up, in case the older sector outlives it.
    key: Option<[u8; PUBLIC_KEY_LEN]>,
}

impl Record {
    fn encode(&self) -> [u8; RECORD_LEN] {
        let mut raw = [0; RECORD_LEN];
        raw[..4].copy_from_slice(&MAGIC);
        raw[4] = VERSION;
        raw[5] = u8::from(self.key.is_some());
        raw[8..12].copy_from_slice(&self.seq.to_le_bytes());
        raw[12..44].copy_from_slice(&self.key.unwrap_or_default());
        let sum = crc32(&raw[..44]);
        raw[44..].copy_from_slice(&sum.to_le_bytes());
        raw
    }

    fn decode(raw: &[u8; RECORD_LEN]) -> Option<Self> {
        let record = Self {
            seq: u32::from_le_bytes(*raw[8..].first_chunk()?),
            key: match raw[5] {
                0 => None,
                _ => Some(*raw[12..].first_chunk()?),
            },
        };
        // Comparing with a fresh copy also checks the magic, version, flags and checksum.
        (record.encode() == *raw).then_some(record)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OwnerState {
    #[default]
    None,
    /// Something is stored, but no complete record.
    Damaged,
    Key([u8; PUBLIC_KEY_LEN]),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerError {
    /// Not a usable Ed25519 public key.
    BadKey,
    Flash(FlashError),
}

impl From<FlashError> for OwnerError {
    fn from(err: FlashError) -> Self {
        Self::Flash(err)
    }
}

/// The key, unless it is one that anybody could sign for.
pub fn usable_key(key: &[u8; PUBLIC_KEY_LEN]) -> Option<VerifyingKey> {
    VerifyingKey::from_bytes(key)
        .ok()
        .filter(|key| !key.is_weak())
}

/// Read the records and finish an interrupted change.
fn current(hal: &mut dyn UpdateHal) -> Result<(Option<(usize, Record)>, bool), FlashError> {
    let mut found: Option<(usize, Record)> = None;
    let mut damaged = false;
    for sector in 0..2 {
        let mut raw = [0; RECORD_LEN];
        hal.read(Area, sector * SECTOR, &mut raw)?;
        match Record::decode(&raw) {
            Some(record) if found.is_none_or(|(_, other)| record.seq > other.seq) => {
                found = Some((sector, record));
            }
            Some(_) => {}
            None => damaged |= raw != [0xFF; RECORD_LEN],
        }
    }
    Ok((found, damaged))
}

pub fn load(hal: &mut dyn UpdateHal) -> OwnerState {
    let Ok((found, damaged)) = current(hal) else {
        return OwnerState::Damaged;
    };
    let Some((sector, record)) = found else {
        return if damaged {
            OwnerState::Damaged
        } else {
            OwnerState::None
        };
    };
    // Erase what is left of the previous owner, so that damage to this record can't revive it.
    if erase_leftovers(hal, 1 - sector).is_err() {
        return OwnerState::Damaged;
    }
    match record.key {
        None => OwnerState::None,
        Some(key) if usable_key(&key).is_some() => OwnerState::Key(key),
        Some(_) => OwnerState::Damaged,
    }
}

fn erase_leftovers(hal: &mut dyn UpdateHal, sector: usize) -> Result<(), FlashError> {
    let mut raw = [0; RECORD_LEN];
    hal.read(Area, sector * SECTOR, &mut raw)?;
    if raw != [0xFF; RECORD_LEN] {
        hal.erase_sector(Area, sector)?;
    }
    Ok(())
}

/// Store a new owner, or none.
pub fn store(
    hal: &mut dyn UpdateHal,
    key: Option<&[u8; PUBLIC_KEY_LEN]>,
) -> Result<(), OwnerError> {
    if key.is_some_and(|key| usable_key(key).is_none()) {
        return Err(OwnerError::BadKey);
    }
    let (found, _) = current(hal)?;
    let (sector, seq) = found.map_or((0, 1), |(sector, record)| {
        (1 - sector, record.seq.saturating_add(1))
    });
    let raw = Record {
        seq,
        key: key.copied(),
    }
    .encode();
    hal.erase_sector(Area, sector)?;
    hal.write(Area, sector * SECTOR, &raw)?;
    let mut check = [0; RECORD_LEN];
    hal.read(Area, sector * SECTOR, &mut check)?;
    if check != raw {
        return Err(FlashError::IoError.into());
    }
    hal.erase_sector(Area, 1 - sector)?;
    Ok(())
}
