//! The app slots, boot selection and owner partitions, for `bulb_fw_core::update`.

use bulb_fw_core::{FlashError, UpdateArea, UpdateHal};
use esp_bootloader_esp_idf::partitions::PartitionTable;
use esp_hal::rng::Rng;
use sha2::{Digest, Sha256};

use crate::flash_store::{EspFlashStore, Region, PARTITION_SUBTYPE_UNDEFINED, PARTITION_TYPE_DATA};

/// Built with rollback, unlike the one that espflash writes by default. See
/// `bootloader/README.md`. Only its length and hash end up in the firmware.
const BOOTLOADER: &[u8] = include_bytes!("../bootloader/bootloader.bin");
/// The image ends with the SHA-256 of everything before it.
const BOOTLOADER_SHA256: [u8; 32] = match BOOTLOADER.last_chunk() {
    Some(hash) => *hash,
    None => panic!("bootloader.bin is empty"),
};
const BOOTLOADER_REGION: Region = Region {
    offset: 0,
    len: BOOTLOADER.len() - BOOTLOADER_SHA256.len(),
};

/// Partitions that updates write. Missing on a bulb with another partition table.
#[derive(Clone, Copy)]
pub struct UpdateRegions {
    running_slot: u8,
    spare: Region,
    boot_select: Region,
    owner: Region,
}

impl UpdateRegions {
    pub fn find(table: &PartitionTable<'_>, chip_cap: usize) -> Option<Self> {
        let find = |label, kind| Region::find(table, chip_cap, label, kind);
        let slots = [find("ota_0", (0, 0x10))?, find("ota_1", (0, 0x11))?];
        // Go by the image that is mapped, because the bootloader can start another one than
        // `otadata` asks for.
        let running = table.booted_partition().ok()??.offset();
        let running_slot = slots.iter().position(|slot| slot.offset == running)?;
        Some(Self {
            running_slot: running_slot as u8,
            spare: slots[1 - running_slot],
            boot_select: find("otadata", (PARTITION_TYPE_DATA, 0))?,
            owner: find("owner", (PARTITION_TYPE_DATA, PARTITION_SUBTYPE_UNDEFINED))?,
        })
    }
}

impl EspFlashStore<'_> {
    fn region(&self, area: UpdateArea) -> Result<Region, FlashError> {
        let regions = self.updates.ok_or(FlashError::NotInitialized)?;
        Ok(match area {
            UpdateArea::SpareSlot => regions.spare,
            UpdateArea::BootSelect => regions.boot_select,
            UpdateArea::Owner => regions.owner,
        })
    }
}

impl UpdateHal for EspFlashStore<'_> {
    fn running_slot(&self) -> u8 {
        self.updates.map_or(0, |regions| regions.running_slot)
    }

    fn slot_len(&self) -> usize {
        self.updates.map_or(0, |regions| regions.spare.len)
    }

    fn read(&mut self, area: UpdateArea, offset: usize, out: &mut [u8]) -> Result<(), FlashError> {
        self.read_region(self.region(area)?, offset, out)
    }

    fn write(&mut self, area: UpdateArea, offset: usize, data: &[u8]) -> Result<(), FlashError> {
        self.write_region(self.region(area)?, offset, data)
    }

    fn erase_sector(&mut self, area: UpdateArea, sector: usize) -> Result<(), FlashError> {
        self.erase_region_sector(self.region(area)?, sector)
    }

    fn can_roll_back(&mut self) -> bool {
        let mut hash = Sha256::new();
        let mut buf = [0; 256];
        for offset in (0..BOOTLOADER_REGION.len).step_by(buf.len()) {
            let chunk = &mut buf[..(BOOTLOADER_REGION.len - offset).min(256)];
            if self.read_region(BOOTLOADER_REGION, offset, chunk).is_err() {
                return false;
            }
            hash.update(&*chunk);
        }
        hash.finalize()[..] == BOOTLOADER_SHA256
    }

    fn fill_random(&mut self, out: &mut [u8]) {
        Rng::new().read(out);
    }
}
