//! The app slots, boot selection and owner partitions, for `bulb_fw_core::update`.

use bulb_fw_core::update::SECTOR;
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
const BOOTLOADER_HASHED_LEN: usize = BOOTLOADER.len() - BOOTLOADER_SHA256.len();

/// Append-only list of `(hashed_len, sha256)` for rollback-capable bootloaders that may be
/// installed on deployed bulbs. Never remove an older entry when updating `bootloader.bin`,
/// because Bluetooth updates never replace the bootloader.
const KNOWN_GOOD_BOOTLOADERS: &[(usize, [u8; 32])] = &[
    // ESP-IDF v5.5.7 (CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE=y)
    (
        20_928,
        [
            0x0e, 0x3a, 0x8e, 0x0f, 0x2b, 0xb7, 0x21, 0xd9, 0x92, 0x94, 0xb5, 0x03, 0x01, 0xfb,
            0xa1, 0xf6, 0x55, 0xe4, 0xc5, 0x59, 0xaa, 0x12, 0xe9, 0xec, 0x44, 0xd3, 0x78, 0x59,
            0xd5, 0x07, 0xde, 0x39,
        ],
    ),
];

const fn hashes_equal(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut i = 0;
    while i < 32 {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

const _: () = {
    let mut found = false;
    let mut i = 0;
    while i < KNOWN_GOOD_BOOTLOADERS.len() {
        let (len, hash) = KNOWN_GOOD_BOOTLOADERS[i];
        if len == BOOTLOADER_HASHED_LEN && hashes_equal(&hash, &BOOTLOADER_SHA256) {
            found = true;
            break;
        }
        i += 1;
    }
    assert!(
        found,
        "add the current bootloader.bin (hashed_len, sha256) to KNOWN_GOOD_BOOTLOADERS"
    );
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
    pub fn find(table: &PartitionTable<'_>, chip_cap: usize, settings: Region) -> Option<Self> {
        let find = |label, kind| Region::find(table, chip_cap, label, kind);
        let slots = [find("ota_0", (0, 0x10))?, find("ota_1", (0, 0x11))?];
        // Go by the image that is mapped, because the bootloader can start another one than
        // `otadata` asks for.
        let running = table.booted_partition().ok()??.offset();
        let running_slot = slots.iter().position(|slot| slot.offset == running)?;
        let running_region = slots[running_slot];
        let spare = slots[1 - running_slot];
        let boot_select = find("otadata", (PARTITION_TYPE_DATA, 0))?;
        let owner = find("owner", (PARTITION_TYPE_DATA, PARTITION_SUBTYPE_UNDEFINED))?;
        if running_region.len == 0
            || spare.len == 0
            || boot_select.len < 2 * SECTOR
            || owner.len < 2 * SECTOR
        {
            return None;
        }
        let regions = [running_region, spare, boot_select, owner, settings];
        for i in 0..regions.len() {
            for j in (i + 1)..regions.len() {
                if regions[i].overlaps(regions[j]) {
                    return None;
                }
            }
        }
        Some(Self {
            running_slot: running_slot as u8,
            spare,
            boot_select,
            owner,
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

    /// Hash the bootloader in flash once at boot against [`KNOWN_GOOD_BOOTLOADERS`].
    pub(crate) fn verify_rollback_bootloader(&mut self, chip_cap: usize) -> bool {
        let mut buf = [0; 256];
        for &(len, expected) in KNOWN_GOOD_BOOTLOADERS {
            if len == 0 || !len.is_multiple_of(4) || len > chip_cap {
                continue;
            }
            let region = Region { offset: 0, len };
            let mut hash = Sha256::new();
            let mut ok = true;
            for offset in (0..len).step_by(buf.len()) {
                let n = (len - offset).min(buf.len());
                let chunk = &mut buf[..n];
                if self.read_region(region, offset, chunk).is_err() {
                    ok = false;
                    break;
                }
                hash.update(&*chunk);
            }
            if ok && hash.finalize()[..] == expected {
                return true;
            }
        }
        false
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
        self.rollback_ok
    }

    fn fill_random(&mut self, out: &mut [u8]) {
        Rng::new().read(out);
    }
}
