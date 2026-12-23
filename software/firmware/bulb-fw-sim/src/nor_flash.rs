//! NOR flash simulator with wear counters and power-loss fault injection.
//!
//! Enforces real ESP32-C3 SPI NOR flash constraints:
//! - Erased bytes are `0xFF`.
//! - Programming can only clear bits (`1 -> 0` via bitwise AND). Attempting to set a `0` bit
//!   back to `1` without erasing either flags `strict_nor_violation` or leaves it `0` just like real NOR flash.
//! - Read/write offsets and lengths must be 4-byte aligned (matching `esp_hal::flash::Flash`).
//! - Power-loss faults can be injected at any exact byte offset during a write or mid-erase.

use bulb_fw_core::{FlashError, NorFlash};

/// Configurable fault injection hook for crash-safety testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashFault {
    /// Cut power after writing `bytes_before_cut` bytes in the next write call.
    PowerLossDuringWrite { bytes_before_cut: usize },
    /// Cut power mid-erase on the next sector erase (corrupts partial sector to unpredictable bytes).
    PowerLossDuringErase,
    /// Inject a single-bit flip at `byte_offset` after the next write completes.
    BitFlipAfterWrite { byte_offset: usize, bit_mask: u8 },
    /// Fail the next read call with `FlashError::IoError`.
    ReadError,
}

/// Virtual SPI NOR flash region simulating the ESP32-C3 `bulb_cfg` partition.
#[derive(Debug, Clone)]
pub struct VirtualNorFlash {
    data: Vec<u8>,
    sector_erases: Vec<u32>,
    write_ops: u32,
    read_ops: u32,
    nor_violations: u32,
    strict_nor_check: bool,
    pending_fault: Option<FlashFault>,
}

impl VirtualNorFlash {
    /// Create a freshly erased (`0xFF`) NOR flash region with `sector_count` 4 KiB sectors.
    pub fn new(sector_count: usize) -> Self {
        let count = sector_count.max(2);
        Self {
            data: vec![0xFF; count * Self::SECTOR_SIZE],
            sector_erases: vec![0; count],
            write_ops: 0,
            read_ops: 0,
            nor_violations: 0,
            strict_nor_check: true,
            pending_fault: None,
        }
    }

    pub fn raw_bytes(&self) -> &[u8] {
        &self.data
    }

    pub fn raw_bytes_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }

    pub fn sector_erases(&self) -> &[u32] {
        &self.sector_erases
    }

    pub fn total_erases(&self) -> u32 {
        self.sector_erases.iter().copied().sum()
    }

    pub fn write_ops(&self) -> u32 {
        self.write_ops
    }

    pub fn read_ops(&self) -> u32 {
        self.read_ops
    }

    pub fn nor_violations(&self) -> u32 {
        self.nor_violations
    }

    /// Arm a one-shot fault to trigger on the next matching flash operation.
    pub fn inject_fault(&mut self, fault: FlashFault) {
        self.pending_fault = Some(fault);
    }

    pub fn clear_fault(&mut self) {
        self.pending_fault = None;
    }

    /// Directly corrupt a byte in flash (simulates radiation / retention bit rot).
    pub fn corrupt_byte(&mut self, offset: usize, xor_mask: u8) {
        if let Some(b) = self.data.get_mut(offset) {
            *b ^= xor_mask;
        }
    }
}

impl NorFlash for VirtualNorFlash {
    fn capacity(&self) -> usize {
        self.data.len()
    }

    fn read(&mut self, offset: usize, out: &mut [u8]) -> Result<(), FlashError> {
        if !offset.is_multiple_of(Self::WORD_SIZE) || !out.len().is_multiple_of(Self::WORD_SIZE) {
            return Err(FlashError::Unaligned);
        }
        if offset
            .checked_add(out.len())
            .is_none_or(|end| end > self.data.len())
        {
            return Err(FlashError::OutOfBounds);
        }
        if matches!(self.pending_fault, Some(FlashFault::ReadError)) {
            self.pending_fault = None;
            return Err(FlashError::IoError);
        }
        self.read_ops = self.read_ops.saturating_add(1);
        out.copy_from_slice(&self.data[offset..offset + out.len()]);
        Ok(())
    }

    fn write(&mut self, offset: usize, data: &[u8]) -> Result<(), FlashError> {
        if !offset.is_multiple_of(Self::WORD_SIZE) || !data.len().is_multiple_of(Self::WORD_SIZE) {
            return Err(FlashError::Unaligned);
        }
        if offset
            .checked_add(data.len())
            .is_none_or(|end| end > self.data.len())
        {
            return Err(FlashError::OutOfBounds);
        }

        let fault = self.pending_fault;
        let limit = match fault {
            Some(FlashFault::PowerLossDuringWrite { bytes_before_cut }) => {
                self.pending_fault = None;
                Some(bytes_before_cut)
            }
            _ => None,
        };

        self.write_ops = self.write_ops.saturating_add(1);

        for (i, &byte) in data.iter().enumerate() {
            if let Some(cut) = limit {
                if i >= cut {
                    return Err(FlashError::PowerLoss);
                }
            }
            let existing = self.data[offset + i];
            // NOR flash cannot turn 0 bits back into 1 bits without an erase
            if (byte & !existing) != 0 {
                self.nor_violations = self.nor_violations.saturating_add(1);
                if self.strict_nor_check {
                    return Err(FlashError::NotErased);
                }
            }
            self.data[offset + i] = existing & byte;
        }

        if let Some(FlashFault::BitFlipAfterWrite {
            byte_offset,
            bit_mask,
        }) = fault
        {
            self.pending_fault = None;
            if let Some(target) = self.data.get_mut(offset + byte_offset) {
                *target ^= bit_mask;
            }
        }

        Ok(())
    }

    fn erase_sector(&mut self, sector_index: usize) -> Result<(), FlashError> {
        let start = sector_index * Self::SECTOR_SIZE;
        let end = start + Self::SECTOR_SIZE;
        if end > self.data.len() {
            return Err(FlashError::OutOfBounds);
        }

        if matches!(self.pending_fault, Some(FlashFault::PowerLossDuringErase)) {
            self.pending_fault = None;
            // Half-erased sector leaves indeterminate corrupted bytes
            for (i, b) in self.data[start..end].iter_mut().enumerate() {
                *b = if i % 2 == 0 { 0xFF } else { 0x5A };
            }
            return Err(FlashError::PowerLoss);
        }

        self.sector_erases[sector_index] = self.sector_erases[sector_index].saturating_add(1);
        self.data[start..end].fill(0xFF);
        Ok(())
    }
}
