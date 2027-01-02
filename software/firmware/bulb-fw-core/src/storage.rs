//! Crash-safe, wear-leveled NOR Flash persistence engine (`no_std`, zero heap).
//!
//! Uses two 4 KiB NOR sectors in an append-only A/B ring:
//! - Each record is fixed-size (`RECORD_SIZE = 1024` bytes, 4-byte aligned, 4 slots per 4 KiB sector).
//! - Records carry a 4-byte magic, schema version, monotonic 32-bit sequence number, serialized
//!   `PersistedConfig` (`BulbState` + all 8 `PresetSlot`s + boot counter + ADC trim + sleep flag),
//!   and an IEEE 802.3 CRC32 trailer written last.
//! - On boot, both sectors are scanned; the valid CRC32 record with the highest `sequence` wins.
//! - On save, the next erased (`0xFF`) slot in the active sector is programmed. When the active
//!   sector fills up, the peer sector is erased first (leaving the previous valid record intact
//!   until the new record commits!) and the new record is written to slot 0 of the peer sector.
//! - A power loss at ANY point during write or erase preserves the previous valid record!

use bulb_core::protocol::{decode_mode, encode_mode};
use bulb_core::{
    decode_state, encode_state, BulbState, LightMode, PresetSlot, MAX_PACKET_LEN, PRESET_COUNT,
};

use crate::gauge::{GaugeCheckpoint, GAUGE_CHECKPOINT_BYTES};
use crate::hal::{FlashError, NorFlash};

/// Record magic bytes `"BLB1"`.
pub const RECORD_MAGIC: [u8; 4] = *b"BLB1";
/// Current persisted schema version.
pub const SCHEMA_VERSION: u16 = 1;
/// Fixed slot size in bytes (divides 4096 evenly: 4 slots per sector, 8 slots across A/B sectors).
/// Sized at 1024 B so worst-case `BulbState` + 8 occupied 8-stop custom-sequence presets (~540 B)
/// and the fuel gauge always fit with generous margin.
pub const RECORD_SIZE: usize = 1024;
/// Number of record slots per 4 KiB NOR flash sector.
pub const SLOTS_PER_SECTOR: usize = 4096 / RECORD_SIZE;
/// Minimum flash region required (2 sectors = 8 KiB).
pub const MIN_STORAGE_BYTES: usize = 2 * 4096;
/// Deferred flash commit debounce window (ms) to avoid flash wear during live BLE slider drags.
pub const SAVE_DEBOUNCE_MS: u64 = 2_000;

/// Full persistent firmware snapshot saved in NOR flash (durable user settings only;
/// volatile deep-sleep/clock metadata lives in RTC RAM to prevent flash wear).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedConfig {
    pub state: BulbState,
    pub presets: [PresetSlot; PRESET_COUNT],
    pub boot_count: u32,
    pub adc_gain_permille: u16,
    /// True if the previous shutdown was an intentional sleep/reboot (false implies crash/power-loss).
    pub clean_shutdown: bool,
    /// What the fuel gauge knows about the pack. `None` in records from older firmware.
    pub battery: Option<GaugeCheckpoint>,
}

impl Default for PersistedConfig {
    fn default() -> Self {
        Self {
            state: BulbState::default(),
            presets: bulb_core::default_presets(),
            boot_count: 0,
            adc_gain_permille: 1000,
            clean_shutdown: true,
            battery: None,
        }
    }
}

/// Diagnostic summary of the flash store (reported by `hw flash info` and test).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StorageStats {
    pub active_sector: usize,
    pub next_slot: usize,
    pub sequence: u32,
    pub valid_records_found: u32,
    pub corrupt_records_found: u32,
    pub commits_this_boot: u32,
    pub erases_this_boot: u32,
    pub dirty: bool,
    pub scan_ok: bool,
}

/// Wear-leveled A/B NOR flash persistence manager.
#[derive(Debug, Clone)]
pub struct StorageManager {
    stats: StorageStats,
    /// Offset of the newest record, whose sequence number is in `stats`.
    newest: Option<usize>,
    /// Highest sequence number that may be in flash. A record can have been written although
    /// reading it back failed, and a later one must not share its number.
    last_sequence: u32,
    dirty_since_ms: Option<u64>,
    /// When the last save failed, if none has succeeded since.
    failed_at_ms: Option<u64>,
    /// Whether the single last-chance retry before non-emergency deep sleep was already spent.
    final_retry_tried: bool,
    /// Next slot to try in the peer sector after a failed write there (`0` means peer needs erase).
    peer_next_slot: usize,
}

impl Default for StorageManager {
    fn default() -> Self {
        Self::new()
    }
}

impl StorageManager {
    pub const fn new() -> Self {
        Self {
            stats: StorageStats {
                active_sector: 0,
                next_slot: 0,
                sequence: 0,
                valid_records_found: 0,
                corrupt_records_found: 0,
                commits_this_boot: 0,
                erases_this_boot: 0,
                dirty: false,
                scan_ok: false,
            },
            newest: None,
            last_sequence: 0,
            dirty_since_ms: None,
            failed_at_ms: None,
            final_retry_tried: false,
            peer_next_slot: 0,
        }
    }

    pub const fn stats(&self) -> StorageStats {
        self.stats
    }

    /// True after a boot scan (`load`) or explicit wipe (`erase_all`) established valid sector state.
    pub const fn is_initialized(&self) -> bool {
        self.stats.scan_ok
    }

    /// Mark state as needing persistence (will commit after `SAVE_DEBOUNCE_MS`).
    pub fn mark_dirty(&mut self, now_ms: u64) {
        if !self.stats.scan_ok {
            return;
        }
        self.stats.dirty = true;
        self.dirty_since_ms = Some(now_ms);
        self.final_retry_tried = false;
    }

    /// Returns `true` when deferred write debounce has elapsed and flash should be committed.
    pub fn should_flush(&self, now_ms: u64) -> bool {
        if !self.has_unsaved(now_ms) {
            return false;
        }
        match self.dirty_since_ms {
            Some(ts) => now_ms.saturating_sub(ts) >= SAVE_DEBOUNCE_MS,
            None => false,
        }
    }

    /// Returns `true` when there are changes to save before sleeping. After a failed save it waits
    /// for `SAVE_DEBOUNCE_MS`, because each try can erase a sector.
    pub fn has_unsaved(&self, now_ms: u64) -> bool {
        self.stats.scan_ok
            && self.stats.dirty
            && self
                .failed_at_ms
                .is_none_or(|ts| now_ms.saturating_sub(ts) >= SAVE_DEBOUNCE_MS)
    }

    /// Returns `true` when there is a dirty change backed off from an earlier tick that has not
    /// yet used its single last-chance retry before non-emergency deep sleep.
    pub fn has_final_deep_sleep_retry(&self, now_ms: u64) -> bool {
        self.stats.scan_ok
            && self.stats.dirty
            && !self.final_retry_tried
            && self.failed_at_ms.is_some_and(|ts| now_ms > ts)
    }

    /// Spend the single last-chance retry before non-emergency deep sleep.
    pub fn note_final_deep_sleep_retry_used(&mut self) {
        self.final_retry_tried = true;
    }

    /// Record that a deferred save failed, so that it isn't tried again right away.
    pub fn note_failed_save(&mut self, now_ms: u64) {
        self.failed_at_ms = Some(now_ms);
    }

    /// Scan sectors 0 and 1 on boot and return the newest CRC-valid [`PersistedConfig`], if any.
    pub fn load<F: NorFlash>(
        &mut self,
        flash: &mut F,
    ) -> Result<Option<PersistedConfig>, FlashError> {
        self.stats.scan_ok = false;
        if flash.capacity() < MIN_STORAGE_BYTES {
            return Err(FlashError::OutOfBounds);
        }

        let mut buf = [0u8; RECORD_SIZE];
        let mut best: Option<(u32, usize, usize, PersistedConfig)> = None;
        let mut valid_count = 0u32;
        let mut corrupt_count = 0u32;

        for sector in 0..2 {
            for slot in 0..SLOTS_PER_SECTOR {
                let offset = sector * F::SECTOR_SIZE + slot * RECORD_SIZE;
                flash.read(offset, &mut buf)?;
                if is_erased(&buf) {
                    continue;
                }
                match decode_record(&buf) {
                    Some((seq, cfg)) => {
                        valid_count += 1;
                        let is_newer = match &best {
                            None => true,
                            Some((best_seq, _, _, _)) => seq > *best_seq,
                        };
                        if is_newer {
                            best = Some((seq, sector, slot, cfg));
                        }
                    }
                    None => {
                        corrupt_count += 1;
                    }
                }
            }
        }

        self.stats.valid_records_found = valid_count;
        self.stats.corrupt_records_found = corrupt_count;
        self.stats.dirty = false;
        self.dirty_since_ms = None;
        self.failed_at_ms = None;
        self.final_retry_tried = false;
        self.peer_next_slot = 0;

        if let Some((seq, sector, slot, cfg)) = best {
            self.stats.sequence = seq;
            self.last_sequence = seq;
            self.stats.active_sector = sector;
            self.newest = Some(sector * F::SECTOR_SIZE + slot * RECORD_SIZE);
            // Find the first truly erased slot AFTER `slot` in `active_sector` so a torn tail slot is skipped!
            let mut next = SLOTS_PER_SECTOR;
            for candidate in (slot + 1)..SLOTS_PER_SECTOR {
                let offset = sector * F::SECTOR_SIZE + candidate * RECORD_SIZE;
                flash.read(offset, &mut buf)?;
                if is_erased(&buf) {
                    next = candidate;
                    break;
                }
            }
            self.stats.next_slot = next;
            self.stats.scan_ok = true;
            Ok(Some(cfg))
        } else {
            // Nothing valid found; start cleanly on sector 0 (erasing if dirty/corrupt)
            self.newest = None;
            self.stats.sequence = 0;
            self.last_sequence = 0;
            self.stats.active_sector = 0;
            self.stats.next_slot = if corrupt_count > 0 {
                SLOTS_PER_SECTOR
            } else {
                0
            };
            self.stats.scan_ok = true;
            Ok(None)
        }
    }

    /// Atomically append `cfg` to NOR flash with wear-leveling across sectors 0 and 1.
    // Inlined into its only caller, a save takes 3% more instructions.
    #[inline(never)]
    pub fn save<F: NorFlash>(
        &mut self,
        flash: &mut F,
        cfg: &PersistedConfig,
    ) -> Result<u32, FlashError> {
        if !self.stats.scan_ok {
            return Err(FlashError::NotInitialized);
        }
        if flash.capacity() < MIN_STORAGE_BYTES {
            return Err(FlashError::OutOfBounds);
        }

        let next_seq = self.last_sequence.saturating_add(1);
        let mut record = [0xFFu8; RECORD_SIZE];
        // One buffer for everything read back here, because three don't fit in the stack budget.
        let mut buf = [0u8; RECORD_SIZE];
        let previous = if cfg.presets.iter().any(is_newer) {
            let offset = self.newest.ok_or(FlashError::IoError)?;
            flash.read(offset, &mut buf)?;
            Some((&buf, self.stats.sequence))
        } else {
            None
        };
        encode_record(next_seq, cfg, previous, &mut record)?;

        // Find an erased slot in the active sector, skipping any dirty/damaged slots.
        let active_sector = self.stats.active_sector;
        let target = find_erased_slot(flash, active_sector, &mut self.stats.next_slot, &mut buf)?;

        // If the active sector has no erased slot left, write into the peer sector without
        // touching the active sector (so the previous valid record survives power loss).
        // If an earlier write into the freshly erased peer sector failed, try its next erased
        // slot before erasing the peer sector again.
        let (target_sector, target_slot, using_peer) = if let Some(slot) = target {
            (active_sector, slot, false)
        } else {
            let peer = 1 - active_sector;
            let peer_slot = if self.peer_next_slot > 0 {
                find_erased_slot(flash, peer, &mut self.peer_next_slot, &mut buf)?
            } else {
                None
            };
            if let Some(slot) = peer_slot {
                (peer, slot, true)
            } else {
                flash.erase_sector(peer)?;
                self.stats.erases_this_boot = self.stats.erases_this_boot.saturating_add(1);
                self.peer_next_slot = 0;
                let slot = find_erased_slot(flash, peer, &mut self.peer_next_slot, &mut buf)?
                    .ok_or(FlashError::IoError)?;
                (peer, slot, true)
            }
        };

        let offset = target_sector * F::SECTOR_SIZE + target_slot * RECORD_SIZE;
        self.last_sequence = next_seq;
        let write_ok = match flash.write(offset, &record) {
            Ok(()) => {
                // Read-back verification guarantees flash programming succeeded before updating state
                match flash.read(offset, &mut buf) {
                    Ok(()) if buf == record => Ok(()),
                    Ok(()) => Err(FlashError::IoError),
                    Err(err) => Err(err),
                }
            }
            Err(err) => Err(err),
        };
        if let Err(err) = write_ok {
            // Advance past this slot so a permanently broken cell does not block subsequent saves.
            if using_peer {
                self.peer_next_slot = target_slot + 1;
            } else {
                self.stats.next_slot = target_slot + 1;
            }
            return Err(err);
        }

        self.stats.active_sector = target_sector;
        self.stats.next_slot = target_slot + 1;
        self.peer_next_slot = 0;
        self.newest = Some(offset);
        self.stats.sequence = next_seq;
        self.stats.commits_this_boot = self.stats.commits_this_boot.saturating_add(1);
        self.stats.dirty = false;
        self.dirty_since_ms = None;
        self.failed_at_ms = None;
        self.final_retry_tried = false;
        Ok(next_seq)
    }

    /// Erase both persistence sectors (factory reset / test wipe).
    pub fn erase_all<F: NorFlash>(&mut self, flash: &mut F) -> Result<(), FlashError> {
        if flash.capacity() < MIN_STORAGE_BYTES {
            return Err(FlashError::OutOfBounds);
        }
        flash.erase_sector(0)?;
        if self.newest.is_some_and(|offset| offset < F::SECTOR_SIZE) {
            self.newest = None;
        }
        flash.erase_sector(1)?;
        self.newest = None;
        self.stats.active_sector = 0;
        self.stats.next_slot = 0;
        self.peer_next_slot = 0;
        self.stats.sequence = 0;
        self.last_sequence = 0;
        self.stats.erases_this_boot = self.stats.erases_this_boot.saturating_add(2);
        self.stats.dirty = false;
        self.stats.scan_ok = true;
        self.dirty_since_ms = None;
        self.failed_at_ms = None;
        self.final_retry_tried = false;
        Ok(())
    }
}

fn find_erased_slot<F: NorFlash>(
    flash: &mut F,
    sector: usize,
    cursor: &mut usize,
    buf: &mut [u8; RECORD_SIZE],
) -> Result<Option<usize>, FlashError> {
    while *cursor < SLOTS_PER_SECTOR {
        let slot = *cursor;
        let offset = sector * F::SECTOR_SIZE + slot * RECORD_SIZE;
        flash.read(offset, buf)?;
        if is_erased(buf) {
            return Ok(Some(slot));
        }
        *cursor += 1;
    }
    Ok(None)
}

fn is_erased(buf: &[u8]) -> bool {
    let (chunks, remainder) = buf.as_chunks::<4>();
    chunks.iter().all(|&c| u32::from_le_bytes(c) == u32::MAX)
        && remainder.iter().all(|&b| b == 0xFF)
}

/// Standard IEEE 802.3 CRC32 (no_std, zero lookup table overhead: 16 bytes of code).
pub const fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    let mut i = 0;
    while i < data.len() {
        crc ^= data[i] as u32;
        let mut b = 0;
        while b < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            b += 1;
        }
        i += 1;
    }
    !crc
}

// Record layout (1024 bytes total):
// [0..4]      magic = "BLB1"
// [4..6]      schema_version (u16 LE)
// [6..8]      payload_len (u16 LE)
// [8..12]     sequence (u32 LE)
// [12..16]    boot_count (u32 LE)
// [16..18]    adc_gain_permille (u16 LE)
// [18]        flags (bit0=clean_shutdown)
// [19]        reserved (0)
// [20..20+N]  payload = [state_len:u8][encoded BulbState][8 * encoded PresetSlot][gauge, optional]
// [1020..1024] crc32 over bytes [0..1020] (written last!)
const HEADER_LEN: usize = 20;
const CRC_OFFSET: usize = RECORD_SIZE - 4;
const MAX_PAYLOAD_LEN: usize = CRC_OFFSET - HEADER_LEN;

fn encode_record(
    sequence: u32,
    cfg: &PersistedConfig,
    previous: Option<(&[u8; RECORD_SIZE], u32)>,
    out: &mut [u8; RECORD_SIZE],
) -> Result<(), FlashError> {
    let payload = &mut out[HEADER_LEN..CRC_OFFSET];
    let mut pos = 0usize;

    // Encode BulbState via canonical bulb_core::encode_state
    let mut state_buf = [0u8; MAX_PACKET_LEN];
    let state_len = encode_state(&cfg.state, &mut state_buf).map_err(|_| FlashError::IoError)?;
    if 1 + state_len > payload.len() {
        return Err(FlashError::OutOfBounds);
    }
    payload[pos] = state_len as u8;
    pos += 1;
    payload[pos..pos + state_len].copy_from_slice(&state_buf[..state_len]);
    pos += state_len;

    // Encode all 8 PresetSlots compactly
    if let Some((record, expected_seq)) = previous {
        pos = encode_presets_with_newer(cfg, record, expected_seq, payload, pos)?;
    } else {
        for slot in &cfg.presets {
            if is_newer(slot) {
                return Err(FlashError::IoError);
            }
            pos = encode_preset_slot(slot, payload, pos)?;
        }
    }

    if let Some(battery) = &cfg.battery {
        let end = pos + GAUGE_CHECKPOINT_BYTES;
        payload
            .get_mut(pos..end)
            .ok_or(FlashError::OutOfBounds)?
            .copy_from_slice(&battery.0);
        pos = end;
    }

    payload[pos..].fill(0xFF);

    // Populate header
    out[0..4].copy_from_slice(&RECORD_MAGIC);
    out[4..6].copy_from_slice(&SCHEMA_VERSION.to_le_bytes());
    out[6..8].copy_from_slice(&(pos as u16).to_le_bytes());
    out[8..12].copy_from_slice(&sequence.to_le_bytes());
    out[12..16].copy_from_slice(&cfg.boot_count.to_le_bytes());
    out[16..18].copy_from_slice(&cfg.adc_gain_permille.to_le_bytes());
    out[18] = u8::from(cfg.clean_shutdown);
    out[19] = 0;

    let checksum = crc32(&out[..CRC_OFFSET]);
    out[CRC_OFFSET..RECORD_SIZE].copy_from_slice(&checksum.to_le_bytes());
    Ok(())
}

/// Keep downgrade preset recovery out of the hot save frame so normal saves stay within the
/// instruction and stack budgets.
#[cold]
#[inline(never)]
fn encode_presets_with_newer(
    cfg: &PersistedConfig,
    record: &[u8; RECORD_SIZE],
    expected_seq: u32,
    payload: &mut [u8],
    mut pos: usize,
) -> Result<usize, FlashError> {
    let saved_newer = newer_presets(record, expected_seq)?;
    for (slot, newer) in cfg.presets.iter().zip(saved_newer) {
        if is_newer(slot) {
            if newer.is_empty() {
                return Err(FlashError::IoError);
            }
            let end = pos + newer.len();
            payload
                .get_mut(pos..end)
                .ok_or(FlashError::OutOfBounds)?
                .copy_from_slice(newer);
            pos = end;
        } else {
            pos = encode_preset_slot(slot, payload, pos)?;
        }
    }
    Ok(pos)
}

fn decode_record(raw: &[u8; RECORD_SIZE]) -> Option<(u32, PersistedConfig)> {
    if raw[0..4] != RECORD_MAGIC {
        return None;
    }
    let expected_crc = u32::from_le_bytes([
        raw[CRC_OFFSET],
        raw[CRC_OFFSET + 1],
        raw[CRC_OFFSET + 2],
        raw[CRC_OFFSET + 3],
    ]);
    if crc32(&raw[..CRC_OFFSET]) != expected_crc {
        return None;
    }
    let version = u16::from_le_bytes([raw[4], raw[5]]);
    if version != SCHEMA_VERSION {
        return None;
    }
    let payload_len = u16::from_le_bytes([raw[6], raw[7]]) as usize;
    if payload_len == 0 || payload_len > MAX_PAYLOAD_LEN {
        return None;
    }
    let sequence = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
    let boot_count = u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]);
    let adc_gain_permille = u16::from_le_bytes([raw[16], raw[17]]).clamp(850, 1150);
    let clean_shutdown = (raw[18] & 0x01) != 0;

    let payload = &raw[HEADER_LEN..HEADER_LEN + payload_len];
    let state_len = *payload.first()? as usize;
    if 1 + state_len > payload.len() {
        return None;
    }
    let mut state = decode_state(&payload[1..1 + state_len]).ok()?;
    if state.mode == LightMode::Unknown {
        // Saved by newer firmware. This one can't play it, but the other settings still apply.
        state.mode = LightMode::default();
        state.active_preset = None;
    }
    let mut pos = 1 + state_len;

    let mut presets = [PresetSlot::default(); PRESET_COUNT];
    for slot in &mut presets {
        let (decoded, next_pos) = decode_preset_slot(payload, pos)?;
        *slot = decoded;
        pos = next_pos;
    }
    let battery = payload[pos..].try_into().ok().map(GaugeCheckpoint);

    Some((
        sequence,
        PersistedConfig {
            state,
            presets,
            boot_count,
            adc_gain_permille,
            clean_shutdown,
            battery,
        },
    ))
}

fn push_u8(buf: &mut [u8], pos: &mut usize, v: u8) -> Result<(), FlashError> {
    if *pos >= buf.len() {
        return Err(FlashError::OutOfBounds);
    }
    buf[*pos] = v;
    *pos += 1;
    Ok(())
}

fn encode_preset_slot(
    slot: &PresetSlot,
    buf: &mut [u8],
    mut pos: usize,
) -> Result<usize, FlashError> {
    push_u8(buf, &mut pos, u8::from(slot.occupied))?;
    if !slot.occupied {
        return Ok(pos);
    }
    push_u8(buf, &mut pos, slot.brightness)?;
    let len = encode_mode(&slot.mode, &mut buf[pos..]).map_err(|_| FlashError::OutOfBounds)?;
    Ok(pos + len)
}

fn take_u8(buf: &[u8], pos: &mut usize) -> Option<u8> {
    let v = *buf.get(*pos)?;
    *pos += 1;
    Some(v)
}

/// A preset that only newer firmware can play acts as an empty one. Its mode still tells it apart,
/// because saving has to copy what that firmware wrote.
fn is_newer(slot: &PresetSlot) -> bool {
    slot.mode == LightMode::Unknown
}

fn decode_preset_slot(buf: &[u8], mut pos: usize) -> Option<(PresetSlot, usize)> {
    let occupied = take_u8(buf, &mut pos)? != 0;
    if !occupied {
        return Some((PresetSlot::default(), pos));
    }
    let brightness = take_u8(buf, &mut pos)?;
    let (mode, len) = decode_mode(buf.get(pos..)?).ok()?;
    let slot = PresetSlot {
        occupied: mode != LightMode::Unknown,
        mode,
        brightness,
    };
    Some((slot, pos + len))
}

/// The bytes of every preset in a validated record that only newer firmware can play.
fn newer_presets(
    record: &[u8; RECORD_SIZE],
    expected_seq: u32,
) -> Result<[&[u8]; PRESET_COUNT], FlashError> {
    if record[0..4] != RECORD_MAGIC {
        return Err(FlashError::IoError);
    }
    let expected_crc = u32::from_le_bytes([
        record[CRC_OFFSET],
        record[CRC_OFFSET + 1],
        record[CRC_OFFSET + 2],
        record[CRC_OFFSET + 3],
    ]);
    if crc32(&record[..CRC_OFFSET]) != expected_crc {
        return Err(FlashError::IoError);
    }
    if u16::from_le_bytes([record[4], record[5]]) != SCHEMA_VERSION {
        return Err(FlashError::IoError);
    }
    let payload_len = u16::from_le_bytes([record[6], record[7]]) as usize;
    if payload_len == 0 || payload_len > MAX_PAYLOAD_LEN {
        return Err(FlashError::IoError);
    }
    let seq = u32::from_le_bytes([record[8], record[9], record[10], record[11]]);
    if seq != expected_seq {
        return Err(FlashError::IoError);
    }
    let payload = &record[HEADER_LEN..HEADER_LEN + payload_len];
    let state_len = usize::from(*payload.first().ok_or(FlashError::IoError)?);
    let mut pos = 1 + state_len;
    if pos > payload.len() {
        return Err(FlashError::IoError);
    }

    let mut found = [&payload[..0]; PRESET_COUNT];
    for bytes in &mut found {
        let (slot, end) = decode_preset_slot(payload, pos).ok_or(FlashError::IoError)?;
        if is_newer(&slot) {
            *bytes = &payload[pos..end];
        }
        pos = end;
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bulb_core::{CustomPattern, CustomStop, Rgbw, TransitionMode, MAX_CUSTOM_STOPS};

    struct MemNorFlash {
        bytes: [u8; 8192],
        fail_write_after: Option<usize>,
        /// Fail the first read after the next write.
        fail_read_back: bool,
        fail_read: bool,
        /// Byte offsets whose bit 0 stays 1 (cannot program to 0).
        stuck_high: &'static [usize],
        /// Byte offsets whose bit 0 stays 0 (cannot erase to 1).
        stuck_low: &'static [usize],
    }

    impl MemNorFlash {
        fn new() -> Self {
            Self {
                bytes: [0xFF; 8192],
                fail_write_after: None,
                fail_read_back: false,
                fail_read: false,
                stuck_high: &[],
                stuck_low: &[],
            }
        }

        fn apply_stuck_cells(&mut self) {
            for &offset in self.stuck_high {
                self.bytes[offset] |= 0x01;
            }
            for &offset in self.stuck_low {
                self.bytes[offset] &= !0x01;
            }
        }
    }

    impl NorFlash for MemNorFlash {
        fn capacity(&self) -> usize {
            self.bytes.len()
        }

        fn read(&mut self, offset: usize, out: &mut [u8]) -> Result<(), FlashError> {
            if !offset.is_multiple_of(4) || offset + out.len() > self.bytes.len() {
                return Err(FlashError::OutOfBounds);
            }
            if core::mem::take(&mut self.fail_read) {
                return Err(FlashError::IoError);
            }
            out.copy_from_slice(&self.bytes[offset..offset + out.len()]);
            Ok(())
        }

        fn write(&mut self, offset: usize, data: &[u8]) -> Result<(), FlashError> {
            if !offset.is_multiple_of(4) || offset + data.len() > self.bytes.len() {
                return Err(FlashError::OutOfBounds);
            }
            let limit = self.fail_write_after.unwrap_or(data.len());
            for (i, &b) in data.iter().enumerate() {
                if i >= limit {
                    return Err(FlashError::PowerLoss);
                }
                let existing = self.bytes[offset + i];
                if (b & !existing) != 0 {
                    return Err(FlashError::NotErased);
                }
                // NOR flash behavior: programming only clears bits (1 -> 0)
                self.bytes[offset + i] = existing & b;
            }
            self.apply_stuck_cells();
            self.fail_read = core::mem::take(&mut self.fail_read_back);
            Ok(())
        }

        fn erase_sector(&mut self, sector_index: usize) -> Result<(), FlashError> {
            let start = sector_index * Self::SECTOR_SIZE;
            if start + Self::SECTOR_SIZE > self.bytes.len() {
                return Err(FlashError::OutOfBounds);
            }
            self.bytes[start..start + Self::SECTOR_SIZE].fill(0xFF);
            self.apply_stuck_cells();
            Ok(())
        }
    }

    #[test]
    fn wear_levels_across_sectors_and_survives_torn_write() {
        let mut flash = MemNorFlash::new();
        let mut mgr = StorageManager::new();
        assert_eq!(mgr.load(&mut flash).unwrap(), None);

        // Save 20 times to wrap across sectors A -> B -> A
        let mut cfg = PersistedConfig::default();
        for i in 1..=20u32 {
            cfg.boot_count = i;
            cfg.state.brightness = (i as u8).wrapping_mul(11);
            let seq = mgr.save(&mut flash, &cfg).unwrap();
            assert_eq!(seq, i);
        }
        assert!(mgr.stats().erases_this_boot >= 2);

        // Inject power loss halfway through write #21
        let mut torn_cfg = cfg.clone();
        torn_cfg.boot_count = 999;
        flash.fail_write_after = Some(120);
        assert_eq!(mgr.save(&mut flash, &torn_cfg), Err(FlashError::PowerLoss));

        // Reboot and reload: must recover valid record #20 cleanly and ignore torn record #21!
        flash.fail_write_after = None;
        let mut rebooted = StorageManager::new();
        let loaded = rebooted.load(&mut flash).unwrap().unwrap();
        assert_eq!(loaded, cfg);
        assert_eq!(rebooted.stats().sequence, 20);
        assert_eq!(rebooted.stats().corrupt_records_found, 1);

        // Subsequent save #21 skips torn slot cleanly
        let mut next = loaded;
        next.boot_count = 21;
        assert_eq!(rebooted.save(&mut flash, &next).unwrap(), 21);
    }

    /// The record of the failed save is complete, so it competes with the next one.
    #[test]
    fn a_save_wins_over_an_earlier_one_that_could_not_be_read_back() {
        let mut flash = MemNorFlash::new();
        let mut mgr = StorageManager::new();
        mgr.load(&mut flash).unwrap();
        let mut cfg = PersistedConfig::default();
        mgr.save(&mut flash, &cfg).unwrap();

        cfg.state.brightness = 33;
        flash.fail_read_back = true;
        assert_eq!(mgr.save(&mut flash, &cfg), Err(FlashError::IoError));
        cfg.state.brightness = 88;
        mgr.save(&mut flash, &cfg).unwrap();

        let loaded = StorageManager::new().load(&mut flash).unwrap();
        assert_eq!(loaded, Some(cfg));
    }

    #[test]
    fn roundtrips_worst_case_eight_custom_sequence_presets() {
        let mut flash = MemNorFlash::new();
        let mut mgr = StorageManager::new();
        assert_eq!(mgr.load(&mut flash).unwrap(), None);

        let mut stops = [CustomStop::default(); MAX_CUSTOM_STOPS];
        for (i, s) in stops.iter_mut().enumerate() {
            *s = CustomStop {
                color: Rgbw::new((i as u8) * 30, 120, 255 - (i as u8) * 20, 40),
                duration_ds: 10 + (i as u16) * 5,
            };
        }
        let max_custom = LightMode::Custom {
            custom: CustomPattern::Sequence {
                stops,
                len: MAX_CUSTOM_STOPS as u8,
                transition: TransitionMode::Ripple,
                speed: 200,
            },
        };
        let mut cfg = PersistedConfig::default();
        cfg.state.name = bulb_core::BulbName::from_str_trunc("123456789012345678901234");
        cfg.state.mode = max_custom;
        cfg.presets = [PresetSlot {
            occupied: true,
            mode: max_custom,
            brightness: 250,
        }; PRESET_COUNT];
        cfg.battery = Some(GaugeCheckpoint([0xA5; GAUGE_CHECKPOINT_BYTES]));

        mgr.save(&mut flash, &cfg).unwrap();
        let mut reloader = StorageManager::new();
        assert_eq!(reloader.load(&mut flash).unwrap(), Some(cfg));
    }

    #[test]
    fn skips_permanently_broken_slots_in_both_sectors() {
        // Break sector 0 slot 1 (stuck high -> fails read-back), sector 0 slot 2 (stuck low ->
        // fails active-sector erased check), sector 1 slot 0 (stuck low -> fails erased check
        // immediately after sector erase), and sector 1 slot 1 (stuck high -> fails read-back).
        const SECTOR1: usize = 4096;
        let mut flash = MemNorFlash::new();
        flash.stuck_high = &[RECORD_SIZE + 19, SECTOR1 + RECORD_SIZE + 19];
        flash.stuck_low = &[2 * RECORD_SIZE + 4, SECTOR1 + 4];
        flash.apply_stuck_cells();

        let mut mgr = StorageManager::new();
        assert_eq!(mgr.load(&mut flash).unwrap(), None);

        let mut cfg = PersistedConfig::default();
        for i in 1..=20u32 {
            cfg.boot_count = i;
            cfg.state.brightness = (i as u8).wrapping_mul(9);
            let saved = (0..3).any(|_| mgr.save(&mut flash, &cfg).is_ok());
            assert!(saved, "save {i} stayed stuck on a broken slot");

            let mut rebooted = StorageManager::new();
            let loaded = rebooted.load(&mut flash).unwrap().unwrap();
            assert_eq!(loaded, cfg, "reload after save {i}");
        }

        // If every slot in the peer sector refuses to erase, fail cleanly without writing to it.
        let mut dead_peer = MemNorFlash::new();
        let mut mgr = StorageManager::new();
        mgr.load(&mut dead_peer).unwrap();
        for i in 1..=4u32 {
            cfg.boot_count = i;
            mgr.save(&mut dead_peer, &cfg).unwrap();
        }
        dead_peer.stuck_low = &[
            SECTOR1 + 4,
            SECTOR1 + RECORD_SIZE + 4,
            SECTOR1 + 2 * RECORD_SIZE + 4,
            SECTOR1 + 3 * RECORD_SIZE + 4,
        ];
        dead_peer.apply_stuck_cells();
        assert_eq!(mgr.save(&mut dead_peer, &cfg), Err(FlashError::IoError));

        // Failing before programming any bits in an active-sector slot still advances `next_slot`.
        let mut flash = MemNorFlash::new();
        let mut mgr = StorageManager::new();
        mgr.load(&mut flash).unwrap();
        mgr.save(&mut flash, &cfg).unwrap();
        assert_eq!(mgr.stats().next_slot, 1);
        flash.fail_write_after = Some(0);
        assert_eq!(mgr.save(&mut flash, &cfg), Err(FlashError::PowerLoss));
        assert_eq!(mgr.stats().next_slot, 2);
        flash.fail_write_after = None;
        cfg.boot_count = 2;
        mgr.save(&mut flash, &cfg).unwrap();
        assert_eq!(mgr.stats().next_slot, 3);

        // Transient failure across all 4 peer slots wraps back to re-erase once flash recovers.
        let mut flash = MemNorFlash::new();
        let mut mgr = StorageManager::new();
        mgr.load(&mut flash).unwrap();
        for i in 1..=4u32 {
            cfg.boot_count = i;
            mgr.save(&mut flash, &cfg).unwrap();
        }
        let erases_before = mgr.stats().erases_this_boot;
        flash.fail_write_after = Some(16);
        for _ in 0..SLOTS_PER_SECTOR {
            assert_eq!(mgr.save(&mut flash, &cfg), Err(FlashError::PowerLoss));
        }
        // Only one peer erase across all 4 peer-slot tries.
        assert_eq!(mgr.stats().erases_this_boot, erases_before + 1);
        flash.fail_write_after = None;
        cfg.boot_count = 5;
        mgr.save(&mut flash, &cfg).unwrap();
        assert_eq!(mgr.stats().erases_this_boot, erases_before + 2);
    }
}
