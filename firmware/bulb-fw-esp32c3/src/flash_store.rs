//! Internal SPI NOR flash storage adapter for ESP32-C3-MINI-1-N4 (`bulb_cfg` partition).
//!
//! Reads the ESP-IDF partition table via `esp-bootloader-esp-idf` to locate our dedicated
//! `bulb_cfg` raw data partition (falling back to the final 64 KiB at `0x3F0000` on 4 MiB flash
//! if a stock default partition table was flashed during bringup).
//!
//! Uses a DRAM word bounce buffer so `esp_hal::flash::Flash`'s 4-byte alignment and DRAM
//! requirements are always satisfied.

use bulb_fw_core::{FlashError, NorFlash};
use esp_bootloader_esp_idf::partitions::{read_partition_table, PARTITION_TABLE_MAX_LEN};
use esp_hal::flash::{Config as FlashConfig, Flash};
use esp_hal::peripherals::FLASH;
use esp_hal::Blocking;

/// Fallback storage offset (`0x3F0000`, last 64 KiB of 4 MiB ESP32-C3-MINI-1-N4 flash).
const FALLBACK_OFFSET: u32 = 0x3F_0000;
/// Fallback storage capacity (16 KiB = 4 sectors, safely >= 2 * 4 KiB).
const FALLBACK_LEN: usize = 0x4000;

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
                region_offset: FALLBACK_OFFSET,
                region_len: 0,
            };
        };

        let chip_cap = flash.capacity() as u32;
        let (offset, len) = find_bulb_cfg_partition(&mut flash).unwrap_or_else(|| {
            if chip_cap >= FALLBACK_OFFSET + (FALLBACK_LEN as u32) {
                (FALLBACK_OFFSET, FALLBACK_LEN)
            } else {
                // Smaller flash variant safety: never touch mapped app code if < 4 MiB.
                (0, 0)
            }
        });

        Self {
            flash: Some(flash),
            region_offset: offset,
            region_len: len,
        }
    }

    pub fn region_offset(&self) -> u32 {
        self.region_offset
    }
}

fn find_bulb_cfg_partition(flash: &mut Flash<'_, Blocking>) -> Option<(u32, usize)> {
    let mut pt_buf = [0u8; PARTITION_TABLE_MAX_LEN];
    let pt = read_partition_table(flash, &mut pt_buf).ok()?;

    // Locate our dedicated "bulb_cfg" data partition (subtype `undefined` = 0x06) from partitions.csv.
    for i in 0..pt.len() {
        let Ok(entry) = pt.get_partition(i) else {
            continue;
        };
        if entry.label_as_str() == "bulb_cfg"
            || (entry.raw_type() == 0x01 && entry.raw_subtype() == 0x06)
        {
            let offset = entry.offset();
            let len = entry.len() as usize;
            if len >= 2 * 4096 && offset.is_multiple_of(4096) {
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
            // SAFETY: `region_offset..region_offset+region_len` is the unmapped `bulb_cfg` data
            // partition (outside `.text`/`.rodata`), verified against the partition table or
            // fixed at the final 64 KiB of 4 MiB flash.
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
