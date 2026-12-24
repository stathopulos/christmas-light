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

use bulb_core::{
    decode_state, encode_state, BuiltinPattern, BulbState, CustomPattern, CustomStop, LightMode,
    PaintMotion, PatternParams, PresetSlot, Rgbw, TransitionMode, LED_COUNT, MAX_CUSTOM_STOPS,
    MAX_PACKET_LEN, PRESET_COUNT,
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
    dirty_since_ms: Option<u64>,
    /// When the last save failed, if none has succeeded since.
    failed_at_ms: Option<u64>,
    /// Whether the single last-chance retry before non-emergency deep sleep was already spent.
    final_retry_tried: bool,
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
            dirty_since_ms: None,
            failed_at_ms: None,
            final_retry_tried: false,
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

        if let Some((seq, sector, slot, cfg)) = best {
            self.stats.sequence = seq;
            self.stats.active_sector = sector;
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
            self.stats.sequence = 0;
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

        let next_seq = self.stats.sequence.saturating_add(1);
        let mut record = [0xFFu8; RECORD_SIZE];
        encode_record(next_seq, cfg, &mut record)?;

        // Determine destination sector/slot.
        // If current sector is full (or its next slot isn't erased), erase the peer sector FIRST
        // so the current sector's valid record remains completely intact if power fails mid-erase!
        let (target_sector, target_slot) = if self.stats.next_slot >= SLOTS_PER_SECTOR {
            let peer = 1 - self.stats.active_sector;
            flash.erase_sector(peer)?;
            self.stats.erases_this_boot = self.stats.erases_this_boot.saturating_add(1);
            (peer, 0)
        } else {
            // Double-check target slot is erased (handles unformatted flash on very first boot)
            let offset =
                self.stats.active_sector * F::SECTOR_SIZE + self.stats.next_slot * RECORD_SIZE;
            let mut probe = [0u8; RECORD_SIZE];
            flash.read(offset, &mut probe)?;
            if is_erased(&probe) {
                (self.stats.active_sector, self.stats.next_slot)
            } else {
                let peer = 1 - self.stats.active_sector;
                flash.erase_sector(peer)?;
                self.stats.erases_this_boot = self.stats.erases_this_boot.saturating_add(1);
                (peer, 0)
            }
        };

        let offset = target_sector * F::SECTOR_SIZE + target_slot * RECORD_SIZE;
        flash.write(offset, &record)?;

        // Read-back verification guarantees flash programming succeeded before updating state
        let mut verify = [0u8; RECORD_SIZE];
        flash.read(offset, &mut verify)?;
        if verify != record {
            return Err(FlashError::IoError);
        }

        self.stats.active_sector = target_sector;
        self.stats.next_slot = target_slot + 1;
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
        flash.erase_sector(1)?;
        self.stats.active_sector = 0;
        self.stats.next_slot = 0;
        self.stats.sequence = 0;
        self.stats.erases_this_boot = self.stats.erases_this_boot.saturating_add(2);
        self.stats.dirty = false;
        self.stats.scan_ok = true;
        self.dirty_since_ms = None;
        self.failed_at_ms = None;
        self.final_retry_tried = false;
        Ok(())
    }
}

fn is_erased(buf: &[u8]) -> bool {
    let mut i = 0;
    while i < buf.len() {
        if buf[i] != 0xFF {
            return false;
        }
        i += 1;
    }
    true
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
    out: &mut [u8; RECORD_SIZE],
) -> Result<(), FlashError> {
    out.fill(0xFF);

    let mut payload = [0u8; MAX_PAYLOAD_LEN];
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
    for slot in &cfg.presets {
        pos = encode_preset_slot(slot, &mut payload, pos)?;
    }

    if let Some(battery) = &cfg.battery {
        let end = pos + GAUGE_CHECKPOINT_BYTES;
        payload
            .get_mut(pos..end)
            .ok_or(FlashError::OutOfBounds)?
            .copy_from_slice(&battery.0);
        pos = end;
    }

    // Populate header
    out[0..4].copy_from_slice(&RECORD_MAGIC);
    out[4..6].copy_from_slice(&SCHEMA_VERSION.to_le_bytes());
    out[6..8].copy_from_slice(&(pos as u16).to_le_bytes());
    out[8..12].copy_from_slice(&sequence.to_le_bytes());
    out[12..16].copy_from_slice(&cfg.boot_count.to_le_bytes());
    out[16..18].copy_from_slice(&cfg.adc_gain_permille.to_le_bytes());
    out[18] = u8::from(cfg.clean_shutdown);
    out[19] = 0;
    out[HEADER_LEN..HEADER_LEN + pos].copy_from_slice(&payload[..pos]);

    let checksum = crc32(&out[..CRC_OFFSET]);
    out[CRC_OFFSET..RECORD_SIZE].copy_from_slice(&checksum.to_le_bytes());
    Ok(())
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
    let state = decode_state(&payload[1..1 + state_len]).ok()?;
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

fn push_rgbw(buf: &mut [u8], pos: &mut usize, c: Rgbw) -> Result<(), FlashError> {
    push_u8(buf, pos, c.r)?;
    push_u8(buf, pos, c.g)?;
    push_u8(buf, pos, c.b)?;
    push_u8(buf, pos, c.w)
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
    match slot.mode {
        LightMode::Solid { color } => {
            push_u8(buf, &mut pos, 0)?;
            push_rgbw(buf, &mut pos, color)?;
        }
        LightMode::Builtin { pattern, params } => {
            push_u8(buf, &mut pos, 1)?;
            push_u8(buf, &mut pos, pattern.id())?;
            push_u8(buf, &mut pos, params.speed)?;
            push_u8(buf, &mut pos, params.intensity)?;
            push_rgbw(buf, &mut pos, params.primary)?;
            push_rgbw(buf, &mut pos, params.secondary)?;
        }
        LightMode::Custom { custom } => {
            push_u8(buf, &mut pos, 2)?;
            match custom {
                CustomPattern::Sequence {
                    stops,
                    len,
                    transition,
                    speed,
                } => {
                    let count = (len as usize).clamp(1, MAX_CUSTOM_STOPS);
                    push_u8(buf, &mut pos, 0)?;
                    push_u8(buf, &mut pos, transition as u8)?;
                    push_u8(buf, &mut pos, speed)?;
                    push_u8(buf, &mut pos, count as u8)?;
                    for stop in stops.iter().take(count) {
                        push_rgbw(buf, &mut pos, stop.color)?;
                        let d = stop.duration_ds.to_le_bytes();
                        push_u8(buf, &mut pos, d[0])?;
                        push_u8(buf, &mut pos, d[1])?;
                    }
                }
                CustomPattern::Paint3x3 {
                    leds,
                    motion,
                    speed,
                } => {
                    push_u8(buf, &mut pos, 1)?;
                    push_u8(buf, &mut pos, motion as u8)?;
                    push_u8(buf, &mut pos, speed)?;
                    for c in leds {
                        push_rgbw(buf, &mut pos, c)?;
                    }
                }
            }
        }
    }
    Ok(pos)
}

fn take_u8(buf: &[u8], pos: &mut usize) -> Option<u8> {
    let v = *buf.get(*pos)?;
    *pos += 1;
    Some(v)
}

fn take_rgbw(buf: &[u8], pos: &mut usize) -> Option<Rgbw> {
    Some(Rgbw::new(
        take_u8(buf, pos)?,
        take_u8(buf, pos)?,
        take_u8(buf, pos)?,
        take_u8(buf, pos)?,
    ))
}

fn decode_preset_slot(buf: &[u8], mut pos: usize) -> Option<(PresetSlot, usize)> {
    let occupied = take_u8(buf, &mut pos)? != 0;
    if !occupied {
        return Some((PresetSlot::default(), pos));
    }
    let brightness = take_u8(buf, &mut pos)?;
    let mode = match take_u8(buf, &mut pos)? {
        0 => LightMode::Solid {
            color: take_rgbw(buf, &mut pos)?,
        },
        1 => {
            let pattern = BuiltinPattern::from_u8(take_u8(buf, &mut pos)?)?;
            let speed = take_u8(buf, &mut pos)?;
            let intensity = take_u8(buf, &mut pos)?;
            let primary = take_rgbw(buf, &mut pos)?;
            let secondary = take_rgbw(buf, &mut pos)?;
            LightMode::Builtin {
                pattern,
                params: PatternParams {
                    speed,
                    intensity,
                    primary,
                    secondary,
                },
            }
        }
        2 => match take_u8(buf, &mut pos)? {
            0 => {
                let transition = TransitionMode::from_u8(take_u8(buf, &mut pos)?)?;
                let speed = take_u8(buf, &mut pos)?;
                let len = take_u8(buf, &mut pos)?;
                if len == 0 || (len as usize) > MAX_CUSTOM_STOPS {
                    return None;
                }
                let mut stops = [CustomStop::default(); MAX_CUSTOM_STOPS];
                for stop in stops.iter_mut().take(len as usize) {
                    let color = take_rgbw(buf, &mut pos)?;
                    let lo = take_u8(buf, &mut pos)?;
                    let hi = take_u8(buf, &mut pos)?;
                    *stop = CustomStop {
                        color,
                        duration_ds: u16::from_le_bytes([lo, hi]),
                    };
                }
                LightMode::Custom {
                    custom: CustomPattern::Sequence {
                        stops,
                        len,
                        transition,
                        speed,
                    },
                }
            }
            1 => {
                let motion = PaintMotion::from_u8(take_u8(buf, &mut pos)?)?;
                let speed = take_u8(buf, &mut pos)?;
                let mut leds = [Rgbw::BLACK; LED_COUNT];
                for c in &mut leds {
                    *c = take_rgbw(buf, &mut pos)?;
                }
                LightMode::Custom {
                    custom: CustomPattern::Paint3x3 {
                        leds,
                        motion,
                        speed,
                    },
                }
            }
            _ => return None,
        },
        _ => return None,
    };
    Some((
        PresetSlot {
            occupied: true,
            mode,
            brightness,
        },
        pos,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MemNorFlash {
        bytes: [u8; 8192],
        fail_write_after: Option<usize>,
    }

    impl MemNorFlash {
        fn new() -> Self {
            Self {
                bytes: [0xFF; 8192],
                fail_write_after: None,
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
                // NOR flash behavior: programming only clears bits (1 -> 0)
                self.bytes[offset + i] &= b;
            }
            Ok(())
        }

        fn erase_sector(&mut self, sector_index: usize) -> Result<(), FlashError> {
            let start = sector_index * Self::SECTOR_SIZE;
            if start + Self::SECTOR_SIZE > self.bytes.len() {
                return Err(FlashError::OutOfBounds);
            }
            self.bytes[start..start + Self::SECTOR_SIZE].fill(0xFF);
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
}
