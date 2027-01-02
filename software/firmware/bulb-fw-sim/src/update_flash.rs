//! The app slots, boot selection and owner partitions of the simulated board, with power cuts and
//! a model of ESP-IDF's bootloader.
//!
//! `bulb-fw-test` runs the real bootloader in QEMU. The model makes it cheap to cut the power at
//! every single flash operation.

use bulb_client::FirmwareImage;
use bulb_fw_core::{crc32, FlashError, NorFlash, UpdateArea, UpdateHal};
use sha2::{Digest, Sha256};

use crate::nor_flash::{FlashFault, VirtualNorFlash};

const SECTOR: usize = VirtualNorFlash::SECTOR_SIZE;
/// Sectors in each app slot. Real slots are larger.
const SLOT_SECTORS: usize = 4;

/// What the operation that loses power leaves behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tear {
    /// Nothing, as if power failed just before it.
    Skipped,
    /// Half the data, or a sector that is only partly erased.
    Half,
}

#[derive(Debug, Clone)]
pub struct VirtualUpdateFlash {
    slots: [VirtualNorFlash; 2],
    boot_select: VirtualNorFlash,
    owner: VirtualNorFlash,
    running: usize,
    /// Whether the bootloader was built with rollback. Espflash's own was not.
    pub rollback: bool,
    /// Writes and erases that still succeed before the power fails.
    cut: Option<(u32, Tear)>,
    /// Reads of the boot selection that still fail.
    pub failing_reads: u32,
    pub operations: u32,
    random: u64,
}

impl Default for VirtualUpdateFlash {
    fn default() -> Self {
        let mut flash = Self {
            slots: [SLOT_SECTORS; 2].map(VirtualNorFlash::new),
            boot_select: VirtualNorFlash::new(2),
            owner: VirtualNorFlash::new(2),
            running: 0,
            rollback: true,
            cut: None,
            failing_reads: 0,
            operations: 0,
            random: 0,
        };
        flash.install_over_usb(&test_image("0.1.0", 0));
        flash
    }
}

/// A small app image that passes the same checks as a real one.
pub fn test_image(version: &str, fill: u8) -> Vec<u8> {
    const DATA_LEN: usize = 9_000;
    let mut image = vec![0; 32 + DATA_LEN];
    image[..4].copy_from_slice(&[0xE9, 1, 2, 0x20]);
    image[12] = 5; // ESP32-C3
    image[23] = 1; // The SHA-256 is appended.
    image[28..32].copy_from_slice(&(DATA_LEN as u32).to_le_bytes());
    image[32..].fill(fill);
    image[48..112].fill(0);
    image[48..48 + version.len()].copy_from_slice(version.as_bytes());
    image[80..95].copy_from_slice(b"bulb-fw-esp32c3");
    image.resize(image.len().next_multiple_of(16), 0);
    image.extend(Sha256::digest(&image));
    image
}

impl VirtualUpdateFlash {
    /// What `espflash` and the web installer do: write the first slot and forget the selection.
    pub fn install_over_usb(&mut self, image: &[u8]) {
        self.cut = None;
        for sector in 0..SLOT_SECTORS {
            self.slots[0].erase_sector(sector).unwrap();
        }
        self.slots[0].write(0, image).unwrap();
        self.boot_select = VirtualNorFlash::new(2);
        self.power_on();
    }

    /// Fail the power at the write or erase after `operations` more of them.
    pub fn cut_power_after(&mut self, operations: u32, tear: Tear) {
        self.cut = Some((operations, tear));
    }

    pub fn has_power(&self) -> bool {
        self.cut != Some((0, Tear::Skipped))
    }

    pub fn raw_mut(&mut self, area: UpdateArea) -> &mut [u8] {
        self.area(area).raw_bytes_mut()
    }

    pub fn slot_mut(&mut self, slot: usize) -> &mut [u8] {
        self.slots[slot].raw_bytes_mut()
    }

    /// Restore power and run the bootloader. Panics if it finds nothing to start, because that is
    /// a bulb that has to be opened.
    pub fn power_on(&mut self) {
        self.cut = None;
        self.boot().unwrap();
    }

    /// `bootloader_utility_get_selected_boot_partition` and `bootloader_utility_load_boot_image`.
    /// Its own writes can lose power too.
    pub fn boot(&mut self) -> Result<(), FlashError> {
        let mut entries = [self.entry(0), self.entry(1)];
        if self.rollback {
            for (sector, entry) in entries.iter_mut().enumerate() {
                if entry.state == PENDING {
                    entry.state = ABORTED;
                    self.write_entry(sector, *entry)?;
                }
            }
        }
        let blank = entries.iter().all(|entry| !entry.selectable());
        let active = (0..2)
            .filter(|&i| entries[i].selectable() && entries[i].crc_ok())
            .max_by_key(|&i| entries[i].seq());
        let first = active.map_or(0, |i| entries[i].seq().wrapping_sub(1) as usize % 2);
        if let Some(i) = active.filter(|&i| self.rollback && entries[i].state == NEW) {
            entries[i].state = PENDING;
            self.write_entry(i, entries[i])?;
        }
        self.running = [first, 1 - first]
            .into_iter()
            .find(|&slot| self.bootable(slot))
            .expect("neither slot holds an app that starts");
        if blank {
            let mut entry = BootEntry::blank();
            entry.head[..4].copy_from_slice(&(self.running as u32 + 1).to_le_bytes());
            entry.state = VALID;
            entry.crc = entry.expected_crc();
            self.write_entry(0, entry)?;
        }
        Ok(())
    }

    /// The image at the start of `slot`, going by its segment lengths.
    pub fn image(&self, slot: usize) -> Option<FirmwareImage> {
        let raw = self.slots[slot].raw_bytes();
        let mut end = 24;
        for _ in 0..raw[1] {
            let len = u32::from_le_bytes(*raw.get(end + 4..)?.first_chunk()?);
            end = end.checked_add(8 + len as usize)?;
        }
        let end = end.checked_next_multiple_of(16)? + 32;
        FirmwareImage::parse(raw.get(..end)?.to_vec()).ok()
    }

    fn bootable(&self, slot: usize) -> bool {
        self.image(slot).is_some()
    }

    fn area(&mut self, area: UpdateArea) -> &mut VirtualNorFlash {
        match area {
            UpdateArea::SpareSlot => &mut self.slots[1 - self.running],
            UpdateArea::BootSelect => &mut self.boot_select,
            UpdateArea::Owner => &mut self.owner,
        }
    }

    /// Whether to let the next operation through, run half of it, or refuse because power is out.
    fn next_operation(&mut self) -> Result<Option<Tear>, FlashError> {
        self.operations += 1;
        match &mut self.cut {
            None => Ok(None),
            Some((0, tear @ Tear::Half)) => {
                *tear = Tear::Skipped;
                Ok(Some(Tear::Half))
            }
            Some((0, Tear::Skipped)) => Err(FlashError::PowerLoss),
            Some((left, _)) => {
                *left -= 1;
                Ok(None)
            }
        }
    }

    fn entry(&self, sector: usize) -> BootEntry {
        let raw = &self.boot_select.raw_bytes()[sector * SECTOR..];
        let word = |at: usize| u32::from_le_bytes(*raw[at..].first_chunk().unwrap());
        BootEntry {
            head: *raw.first_chunk().unwrap(),
            state: word(24),
            crc: word(28),
        }
    }

    fn write_entry(&mut self, sector: usize, entry: BootEntry) -> Result<(), FlashError> {
        let mut raw = entry.head.to_vec();
        raw.extend(entry.state.to_le_bytes());
        raw.extend(entry.crc.to_le_bytes());
        self.erase_sector(UpdateArea::BootSelect, sector)?;
        UpdateHal::write(self, UpdateArea::BootSelect, sector * SECTOR, &raw)
    }
}

const NEW: u32 = 0;
const PENDING: u32 = 1;
const VALID: u32 = 2;
const INVALID: u32 = 3;
const ABORTED: u32 = 4;

/// `esp_ota_select_entry_t`, with the sequence number and label in `head`.
#[derive(Clone, Copy)]
struct BootEntry {
    head: [u8; 24],
    state: u32,
    crc: u32,
}

impl BootEntry {
    fn blank() -> Self {
        Self {
            head: [0xFF; 24],
            state: u32::MAX,
            crc: u32::MAX,
        }
    }

    fn seq(&self) -> u32 {
        u32::from_le_bytes(*self.head.first_chunk().unwrap())
    }

    fn selectable(&self) -> bool {
        self.seq() != 0 && self.seq() != u32::MAX && self.state != INVALID && self.state != ABORTED
    }

    fn expected_crc(&self) -> u32 {
        crc32(&(!self.seq()).to_le_bytes())
    }

    fn crc_ok(&self) -> bool {
        self.crc == self.expected_crc()
    }
}

impl UpdateHal for VirtualUpdateFlash {
    fn running_slot(&self) -> u8 {
        self.running as u8
    }

    fn slot_len(&self) -> usize {
        SLOT_SECTORS * SECTOR
    }

    fn read(&mut self, area: UpdateArea, offset: usize, out: &mut [u8]) -> Result<(), FlashError> {
        if !self.has_power() {
            return Err(FlashError::PowerLoss);
        }
        if area == UpdateArea::BootSelect && self.failing_reads > 0 {
            self.failing_reads -= 1;
            return Err(FlashError::IoError);
        }
        self.area(area).read(offset, out)
    }

    fn write(&mut self, area: UpdateArea, offset: usize, data: &[u8]) -> Result<(), FlashError> {
        let torn = self.next_operation()?.is_some();
        let flash = self.area(area);
        if torn {
            flash.inject_fault(FlashFault::PowerLossDuringWrite {
                bytes_before_cut: data.len() / 2,
            });
        }
        flash.write(offset, data)
    }

    fn erase_sector(&mut self, area: UpdateArea, sector: usize) -> Result<(), FlashError> {
        let torn = self.next_operation()?.is_some();
        let flash = self.area(area);
        if torn {
            flash.inject_fault(FlashFault::PowerLossDuringErase);
        }
        flash.erase_sector(sector)
    }

    fn can_roll_back(&mut self) -> bool {
        self.rollback
    }

    /// Not random, but never the same twice.
    fn fill_random(&mut self, out: &mut [u8]) {
        self.random += 1;
        out.copy_from_slice(&Sha256::digest(self.random.to_le_bytes())[..out.len()]);
    }
}
