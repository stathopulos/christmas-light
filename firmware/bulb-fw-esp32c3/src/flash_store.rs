//! Internal SPI NOR flash storage adapter for ESP32-C3-MINI-1-N4 (`bulb_cfg` partition).
//!
//! Reads the ESP-IDF partition table via `esp-bootloader-esp-idf` to locate the dedicated
//! `bulb_cfg` raw data partition (`type = 0x01`, `subtype = 0x06`). If the partition cannot be
//! verified against the partition table and flash capacity, persistence is disabled (`capacity = 0`)
//! so writes can never touch unrelated storage or application code.
//!
//! Uses a DRAM word bounce buffer so `esp_hal::flash::Flash`'s 4-byte alignment and DRAM
//! requirements are always satisfied.

use bulb_fw_core::{FlashError, NorFlash, MIN_STORAGE_BYTES};
use esp_bootloader_esp_idf::partitions::{read_partition_table, PARTITION_TABLE_MAX_LEN};
use esp_hal::flash::{Config as FlashConfig, Flash};
use esp_hal::peripherals::FLASH;
use esp_hal::Blocking;

/// ESP-IDF partition type for `data` partitions.
const PARTITION_TYPE_DATA: u8 = 0x01;
/// ESP-IDF partition subtype for `undefined` raw data (`bulb_cfg` in `partitions.csv`).
const PARTITION_SUBTYPE_UNDEFINED: u8 = 0x06;

/// ESP32-C3 NOR flash region adapter implementing [`bulb_fw_core::NorFlash`].
pub struct EspFlashStore<'d> {
    flash: Option<Flash<'d, Blocking>>,
    region_offset: u32,
    region_len: usize,
}

impl<'d> EspFlashStore<'d> {
    /// Initialize the internal flash driver and resolve the `bulb_cfg` partition bounds.
    pub fn new(flash_periph: FLASH<'d>) -> Self {
        let Ok(mut flash) = Flash::new(flash_periph, FlashConfig::default()) else {
            return Self {
                flash: None,
                region_offset: 0,
                region_len: 0,
            };
        };

        let chip_cap = flash.capacity();
        let (offset, len) = match find_bulb_cfg_partition(&mut flash, chip_cap) {
            Some(bounds) => bounds,
            None => {
                log::warn!("bulb_cfg partition not verified; NOR flash persistence disabled");
                (0, 0)
            }
        };

        Self {
            flash: Some(flash),
            region_offset: offset,
            region_len: len,
        }
    }
}

fn find_bulb_cfg_partition(
    flash: &mut Flash<'_, Blocking>,
    chip_cap: usize,
) -> Option<(u32, usize)> {
    let mut pt_buf = [0u8; PARTITION_TABLE_MAX_LEN];
    let pt = read_partition_table(flash, &mut pt_buf).ok()?;

    // Require exact label "bulb_cfg", data/undefined type+subtype, 4 KiB alignment, and valid chip bounds.
    for i in 0..pt.len() {
        let Ok(entry) = pt.get_partition(i) else {
            continue;
        };
        if entry.label_as_str() == "bulb_cfg"
            && entry.raw_type() == PARTITION_TYPE_DATA
            && entry.raw_subtype() == PARTITION_SUBTYPE_UNDEFINED
        {
            let offset = entry.offset();
            let len = entry.len() as usize;
            let end = (offset as usize).checked_add(len)?;
            if len >= MIN_STORAGE_BYTES
                && offset.is_multiple_of(4096)
                && len.is_multiple_of(4096)
                && end <= chip_cap
            {
                return Some((offset, len));
            }
        }
    }
    None
}

impl NorFlash for EspFlashStore<'_> {
    fn capacity(&self) -> usize {
        self.region_len
    }

    fn read(&mut self, offset: usize, out: &mut [u8]) -> Result<(), FlashError> {
        let Some(flash) = self.flash.as_mut() else {
            return Err(FlashError::IoError);
        };
        if !offset.is_multiple_of(Self::WORD_SIZE) || !out.len().is_multiple_of(Self::WORD_SIZE) {
            return Err(FlashError::Unaligned);
        }
        if offset
            .checked_add(out.len())
            .is_none_or(|end| end > self.region_len)
        {
            return Err(FlashError::OutOfBounds);
        }

        // Read in 64-word (256-byte) DRAM chunks to satisfy esp_hal::flash DRAM & alignment rules.
        let mut word_buf = [0u32; 64];
        let mut done = 0usize;
        while done < out.len() {
            let chunk_bytes = (out.len() - done).min(word_buf.len() * 4);
            let words = chunk_bytes / 4;
            let addr = self.region_offset + (offset + done) as u32;
            flash
                .read(addr, &mut word_buf[..words])
                .map_err(|_| FlashError::IoError)?;
            for (i, word) in word_buf.iter().enumerate().take(words) {
                let le = word.to_le_bytes();
                let dst = done + i * 4;
                out[dst..dst + 4].copy_from_slice(&le);
            }
            done += chunk_bytes;
        }
        Ok(())
    }

    fn write(&mut self, offset: usize, data: &[u8]) -> Result<(), FlashError> {
        let Some(flash) = self.flash.as_mut() else {
            return Err(FlashError::IoError);
        };
        if !offset.is_multiple_of(Self::WORD_SIZE) || !data.len().is_multiple_of(Self::WORD_SIZE) {
            return Err(FlashError::Unaligned);
        }
        if offset
            .checked_add(data.len())
            .is_none_or(|end| end > self.region_len)
        {
            return Err(FlashError::OutOfBounds);
        }

        let mut word_buf = [0u32; 64];
        let mut done = 0usize;
        while done < data.len() {
            let chunk_bytes = (data.len() - done).min(word_buf.len() * 4);
            let words = chunk_bytes / 4;
            for (i, word) in word_buf.iter_mut().enumerate().take(words) {
                let src = done + i * 4;
                *word =
                    u32::from_le_bytes([data[src], data[src + 1], data[src + 2], data[src + 3]]);
            }
            let addr = self.region_offset + (offset + done) as u32;
            // SAFETY: `region_offset..region_offset+region_len` was verified against the
            // ESP-IDF partition table as the dedicated unmapped `bulb_cfg` data partition
            // (type 0x01, subtype 0x06, 4 KiB aligned, within flash capacity).
            unsafe { flash.write(addr, &word_buf[..words]) }.map_err(|_| FlashError::IoError)?;
            done += chunk_bytes;
        }
        Ok(())
    }

    fn erase_sector(&mut self, sector_index: usize) -> Result<(), FlashError> {
        let Some(flash) = self.flash.as_mut() else {
            return Err(FlashError::IoError);
        };
        let rel_from = sector_index.saturating_mul(Self::SECTOR_SIZE);
        let rel_to = rel_from.saturating_add(Self::SECTOR_SIZE);
        if rel_to > self.region_len {
            return Err(FlashError::OutOfBounds);
        }
        let from = self.region_offset + rel_from as u32;
        let to = self.region_offset + rel_to as u32;
        // SAFETY: Erases only one 4 KiB sector inside the dedicated unmapped `bulb_cfg` region.
        unsafe { flash.erase(from, to) }.map_err(|_| FlashError::IoError)
    }
}
