//! Internal SPI NOR flash storage adapter for ESP32-C3-MINI-1-N4.
//!
//! Reads the ESP-IDF partition table via `esp-bootloader-esp-idf` to locate the dedicated
//! `bulb_cfg` raw data partition (`type = 0x01`, `subtype = 0x06`) and the partitions that updates
//! use. If `bulb_cfg` cannot be verified against the partition table and flash capacity,
//! persistence is disabled (`capacity = 0`) so writes can never touch unrelated storage or
//! application code.
//!
//! Uses a DRAM word bounce buffer so `esp_hal::flash::Flash`'s 4-byte alignment and DRAM
//! requirements are always satisfied.

use bulb_fw_core::{FlashError, NorFlash, MIN_STORAGE_BYTES};
use esp_bootloader_esp_idf::partitions::{
    read_partition_table, PartitionTable, PARTITION_TABLE_MAX_LEN,
};
use esp_hal::flash::{Config as FlashConfig, Flash};
use esp_hal::peripherals::FLASH;
use esp_hal::Blocking;

use crate::update_flash::UpdateRegions;

/// ESP-IDF partition type for `data` partitions.
pub const PARTITION_TYPE_DATA: u8 = 0x01;
/// ESP-IDF partition subtype for `undefined` raw data (`bulb_cfg` in `partitions.csv`).
pub const PARTITION_SUBTYPE_UNDEFINED: u8 = 0x06;

/// A partition, checked against the partition table and the size of the chip.
#[derive(Clone, Copy, Default)]
pub struct Region {
    pub offset: u32,
    pub len: usize,
}

impl Region {
    /// Require the exact label, type and subtype, 4 KiB alignment, and valid chip bounds.
    pub fn find(
        table: &PartitionTable<'_>,
        chip_cap: usize,
        label: &str,
        (kind, subtype): (u8, u8),
    ) -> Option<Self> {
        let entry = table.iter().find(|entry| {
            entry.label_as_str() == label
                && entry.raw_type() == kind
                && entry.raw_subtype() == subtype
        })?;
        let region = Self {
            offset: entry.offset(),
            len: entry.len() as usize,
        };
        let end = (region.offset as usize).checked_add(region.len)?;
        (region.offset.is_multiple_of(4096) && region.len.is_multiple_of(4096) && end <= chip_cap)
            .then_some(region)
    }

    /// Whether two non-empty flash regions overlap.
    pub fn overlaps(&self, other: Self) -> bool {
        let a_start = self.offset as usize;
        let a_end = a_start.saturating_add(self.len);
        let b_start = other.offset as usize;
        let b_end = b_start.saturating_add(other.len);
        self.len > 0 && other.len > 0 && a_start < b_end && b_start < a_end
    }

    /// Flash address of `offset`, if `len` bytes from there are aligned and inside the partition.
    fn address(&self, offset: usize, len: usize) -> Result<u32, FlashError> {
        if !offset.is_multiple_of(4) || !len.is_multiple_of(4) {
            return Err(FlashError::Unaligned);
        }
        if offset.checked_add(len).is_none_or(|end| end > self.len) {
            return Err(FlashError::OutOfBounds);
        }
        Ok(self.offset + offset as u32)
    }
}

/// ESP32-C3 NOR flash region adapter implementing [`bulb_fw_core::NorFlash`] for the settings and
/// [`bulb_fw_core::UpdateHal`] for updates.
pub struct EspFlashStore<'d> {
    flash: Option<Flash<'d, Blocking>>,
    settings: Region,
    pub updates: Option<UpdateRegions>,
    pub(crate) rollback_ok: bool,
}

impl<'d> EspFlashStore<'d> {
    /// Initialize the internal flash driver and resolve the partition bounds.
    pub fn new(flash_periph: FLASH<'d>) -> Self {
        let mut store = Self {
            flash: Flash::new(flash_periph, FlashConfig::default()).ok(),
            settings: Region::default(),
            updates: None,
            rollback_ok: false,
        };
        let Some(flash) = store.flash.as_mut() else {
            return store;
        };
        let chip_cap = flash.capacity();
        let mut pt_buf = [0u8; PARTITION_TABLE_MAX_LEN];
        if let Ok(table) = read_partition_table(flash, &mut pt_buf) {
            let booted = table.booted_partition().ok().flatten().map(|entry| Region {
                offset: entry.offset(),
                len: entry.len() as usize,
            });
            let kind = (PARTITION_TYPE_DATA, PARTITION_SUBTYPE_UNDEFINED);
            store.settings = Region::find(&table, chip_cap, "bulb_cfg", kind)
                .filter(|region| {
                    region.len >= MIN_STORAGE_BYTES
                        && booted.is_none_or(|running| !region.overlaps(running))
                })
                .unwrap_or_default();
            store.updates = UpdateRegions::find(&table, chip_cap, store.settings);
        }
        if store.updates.is_some() {
            store.rollback_ok = store.verify_rollback_bootloader(chip_cap);
        }
        if store.settings.len == 0 {
            log::warn!("bulb_cfg partition not verified; NOR flash persistence disabled");
        }
        store
    }

    pub fn read_region(
        &mut self,
        region: Region,
        offset: usize,
        out: &mut [u8],
    ) -> Result<(), FlashError> {
        let flash = self.flash.as_mut().ok_or(FlashError::IoError)?;
        let mut addr = region.address(offset, out.len())?;

        // Read in 64-word (256-byte) DRAM chunks to satisfy esp_hal::flash DRAM & alignment rules.
        let mut word_buf = [0u32; 64];
        for chunk in out.chunks_mut(word_buf.len() * 4) {
            let words = &mut word_buf[..chunk.len() / 4];
            flash.read(addr, words).map_err(|_| FlashError::IoError)?;
            for (bytes, word) in chunk.as_chunks_mut::<4>().0.iter_mut().zip(words) {
                bytes.copy_from_slice(&word.to_le_bytes());
            }
            addr += chunk.len() as u32;
        }
        Ok(())
    }

    pub fn write_region(
        &mut self,
        region: Region,
        offset: usize,
        data: &[u8],
    ) -> Result<(), FlashError> {
        let flash = self.flash.as_mut().ok_or(FlashError::IoError)?;
        let mut addr = region.address(offset, data.len())?;

        let mut word_buf = [0u32; 64];
        for chunk in data.chunks(word_buf.len() * 4) {
            let words = &mut word_buf[..chunk.len() / 4];
            for (word, bytes) in words.iter_mut().zip(chunk.as_chunks::<4>().0) {
                *word = u32::from_le_bytes(*bytes);
            }
            // SAFETY: The range is inside a partition that the partition table describes. Regions
            // are only made for the settings and for partitions that updates may write, which
            // leaves out the running app, so nothing here is mapped.
            unsafe { flash.write(addr, words) }.map_err(|_| FlashError::IoError)?;
            addr += chunk.len() as u32;
        }
        Ok(())
    }

    pub fn erase_region_sector(
        &mut self,
        region: Region,
        sector_index: usize,
    ) -> Result<(), FlashError> {
        let flash = self.flash.as_mut().ok_or(FlashError::IoError)?;
        let from = region.address(sector_index.saturating_mul(4096), 4096)?;
        // SAFETY: Erases one 4 KiB sector of an unmapped partition, as in `write_region`.
        unsafe { flash.erase(from, from + 4096) }.map_err(|_| FlashError::IoError)
    }
}

impl NorFlash for EspFlashStore<'_> {
    fn capacity(&self) -> usize {
        self.settings.len
    }

    fn read(&mut self, offset: usize, out: &mut [u8]) -> Result<(), FlashError> {
        self.read_region(self.settings, offset, out)
    }

    fn write(&mut self, offset: usize, data: &[u8]) -> Result<(), FlashError> {
        self.write_region(self.settings, offset, data)
    }

    fn erase_sector(&mut self, sector_index: usize) -> Result<(), FlashError> {
        self.erase_region_sector(self.settings, sector_index)
    }
}
