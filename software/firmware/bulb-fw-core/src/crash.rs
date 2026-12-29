//! Crash records: what stopped the firmware, kept across the reset that follows.
//!
//! The board fills one in while it crashes and leaves it in RTC memory, where it survives the reset
//! but not a loss of power. The next start copies it to flash, so nothing here writes flash during
//! a crash. `bulb-fw-test crash` turns the addresses into function names.

use core::fmt::{self, Write};

use crate::hal::{BoardHal, FlashError, NorFlash, ResetReason};
use crate::storage::{crc32, MIN_STORAGE_BYTES};
use bulb_core::diagnostics::CrashReport;

/// Printed at the start that follows a crash, before the record.
pub const RESTART_NOTICE: &str = "[christmas-bulb] restarted after a crash:";

/// Backtrace addresses that fit, innermost first.
pub const MAX_CRASH_FRAMES: usize = 20;
/// Bytes of location and message that fit.
pub const MAX_CRASH_TEXT: usize = 160;

/// A run this long ends a series of crashes.
const SETTLED_MS: u64 = 60_000;
/// Crashes in a row that restart without a wait.
const QUICK_RESTARTS: u8 = 2;
const FIRST_WAIT_SECS: u32 = 10;
const LONGEST_WAIT_SECS: u32 = 600;

const MAGIC: [u8; 4] = *b"BLBC";
const VERSION: u8 = 1;
const UPTIME: usize = 8;
const BUILD_ID: usize = UPTIME + 8;
const FRAME_COUNT: usize = BUILD_ID + 32;
const TEXT_LEN: usize = FRAME_COUNT + 1;
const FRAMES: usize = TEXT_LEN + 3;
const TEXT: usize = FRAMES + MAX_CRASH_FRAMES * 4;
const CRC: usize = TEXT + MAX_CRASH_TEXT;
/// Encoded length of a [`CrashRecord`]:
/// `magic[4] version kind in_a_row reported uptime[8] build[32] frame_count text_len 0[2]
/// frames[4 * 20] text[160] crc32[4]`.
pub const CRASH_RECORD_BYTES: usize = CRC + 4;

/// First flash sector after the two that hold the settings.
const FLASH_SECTOR: usize = MIN_STORAGE_BYTES / 4096;

/// Steps through the stack before a damaged chain of frames is given up.
const MAX_FRAME_STEPS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CrashKind {
    /// The firmware noticed that something was wrong.
    Panic = 1,
    /// The processor could not go on, for example after a bad memory access or a stack overflow.
    Exception = 2,
    /// The main loop stopped feeding the watchdog.
    Hang = 3,
}

impl CrashKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Panic => "panic",
            Self::Exception => "exception",
            Self::Hang => "hang",
        }
    }

    const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Panic),
            2 => Some(Self::Exception),
            3 => Some(Self::Hang),
            _ => None,
        }
    }
}

/// Text on one line. Writing fails once it is full, which stops the formatting early.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct CrashText {
    buf: [u8; MAX_CRASH_TEXT],
    len: usize,
}

impl CrashText {
    pub const EMPTY: Self = Self {
        buf: [0; MAX_CRASH_TEXT],
        len: 0,
    };

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl fmt::Debug for CrashText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_str().fmt(f)
    }
}

impl Write for CrashText {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for c in s.chars() {
            let c = if c.is_control() { ' ' } else { c };
            let end = self.len + c.len_utf8();
            let Some(space) = self.buf.get_mut(self.len..end) else {
                return Err(fmt::Error);
            };
            c.encode_utf8(space);
            self.len = end;
        }
        Ok(())
    }
}

/// Everything that is known about one crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrashRecord {
    pub kind: CrashKind,
    /// Time since the start that crashed.
    pub uptime_ms: u64,
    /// This crash and those right before it, without a minute of normal running in between.
    pub in_a_row: u8,
    /// The start after the crash has seen the record.
    pub reported: bool,
    /// SHA-256 of the ELF file that crashed. Zeros if espflash did not write one.
    pub build_id: [u8; 32],
    /// Panic location and message, or a description.
    pub text: CrashText,
    frames: [u32; MAX_CRASH_FRAMES],
    frame_count: usize,
}

impl CrashRecord {
    pub const fn new(kind: CrashKind, uptime_ms: u64, build_id: [u8; 32]) -> Self {
        Self {
            kind,
            uptime_ms,
            in_a_row: 1,
            reported: false,
            build_id,
            text: CrashText::EMPTY,
            frames: [0; MAX_CRASH_FRAMES],
            frame_count: 0,
        }
    }

    /// Count this crash as one of a series, unless the bulb ran normally for `ran_ms` first.
    pub fn follow(&mut self, crashes_before: u8, ran_ms: u64) {
        self.in_a_row = if ran_ms < SETTLED_MS {
            crashes_before.saturating_add(1)
        } else {
            1
        };
    }

    /// How long the next start waits, so that a bulb that always crashes does not restart nonstop.
    pub fn restart_wait_secs(&self) -> u32 {
        match self.in_a_row.checked_sub(QUICK_RESTARTS + 1) {
            None => 0,
            Some(doublings) => FIRST_WAIT_SECS
                .checked_shl(doublings.into())
                .filter(|&secs| doublings < 8 && secs < LONGEST_WAIT_SECS)
                .unwrap_or(LONGEST_WAIT_SECS),
        }
    }

    /// Return addresses of the calls that led to the crash, innermost first. For an exception or a
    /// hang, two more come before them: where the processor was, and what `ra` held there.
    pub fn frames(&self) -> &[u32] {
        &self.frames[..self.frame_count]
    }

    /// Add an address. Returns `false` once the record is full.
    pub fn push_frame(&mut self, address: u32) -> bool {
        if let Some(slot) = self.frames.get_mut(self.frame_count) {
            *slot = address;
            self.frame_count += 1;
        }
        self.frame_count < MAX_CRASH_FRAMES
    }

    pub fn encode(&self) -> [u8; CRASH_RECORD_BYTES] {
        let mut buf = [0; CRASH_RECORD_BYTES];
        buf[..4].copy_from_slice(&MAGIC);
        buf[4] = VERSION;
        buf[5] = self.kind as u8;
        buf[6] = self.in_a_row;
        buf[7] = self.reported.into();
        buf[UPTIME..BUILD_ID].copy_from_slice(&self.uptime_ms.to_le_bytes());
        buf[BUILD_ID..FRAME_COUNT].copy_from_slice(&self.build_id);
        buf[FRAME_COUNT] = self.frame_count as u8;
        buf[TEXT_LEN] = self.text.len as u8;
        for (bytes, frame) in buf[FRAMES..TEXT]
            .as_chunks_mut()
            .0
            .iter_mut()
            .zip(self.frames)
        {
            *bytes = frame.to_le_bytes();
        }
        buf[TEXT..CRC].copy_from_slice(&self.text.buf);
        let sum = crc32(&buf[..CRC]);
        buf[CRC..].copy_from_slice(&sum.to_le_bytes());
        buf
    }

    /// Read a record back. Anything but a complete record is `None`, including memory that was
    /// never written, writes that a reset cut short, and records of other versions.
    pub fn decode(raw: &[u8; CRASH_RECORD_BYTES]) -> Option<Self> {
        if raw[..4] != MAGIC || raw[4] != VERSION || crc32(&raw[..CRC]).to_le_bytes() != raw[CRC..]
        {
            return None;
        }
        let mut record = Self::new(
            CrashKind::from_byte(raw[5])?,
            u64::from_le_bytes(raw[UPTIME..BUILD_ID].try_into().ok()?),
            raw[BUILD_ID..FRAME_COUNT].try_into().ok()?,
        );
        record.in_a_row = raw[6];
        record.reported = raw[7] != 0;
        let frame_count = usize::from(raw[FRAME_COUNT]);
        for bytes in raw[FRAMES..TEXT].as_chunks().0.iter().take(frame_count) {
            record.push_frame(u32::from_le_bytes(*bytes));
        }
        let text = raw[TEXT..CRC].get(..raw[TEXT_LEN].into())?;
        record
            .text
            .write_str(core::str::from_utf8(text).ok()?)
            .ok()?;
        (record.frame_count == frame_count).then_some(record)
    }
}

/// The lines that `hw crash` prints and `bulb-fw-test crash` reads.
impl fmt::Display for CrashRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "crash={} uptime_ms={} in_a_row={} build_id=",
            self.kind.as_str(),
            self.uptime_ms,
            self.in_a_row
        )?;
        if self.build_id == [0; 32] {
            f.write_str("none")?;
        }
        for byte in self.build_id.iter().filter(|_| self.build_id != [0; 32]) {
            write!(f, "{byte:02x}")?;
        }
        write!(f, "\nCRASH text {}\nCRASH pc", self.text.as_str())?;
        for frame in self.frames() {
            write!(f, " 0x{frame:08x}")?;
        }
        Ok(())
    }
}

/// `path` from the crate's directory on, without the build machine's directories before it.
pub fn crate_path(path: &str) -> &str {
    let bytes = path.as_bytes();
    // `str::rfind` would add a kilobyte of search code to the firmware.
    let src = bytes.windows(5).rposition(|part| part == b"/src/");
    let krate = src.and_then(|src| bytes[..src].iter().rposition(|&byte| byte == b'/'));
    krate.map_or(path, |slash| &path[slash + 1..])
}

/// Visit the functions on the stack, each with its frame pointer and its return address. Starts
/// with the function that `fp` belongs to. All of them must be built with frame pointers.
///
/// `read` returns `None` for anything but an aligned word of the stack's memory, and the walk only
/// moves toward the caller. So a damaged stack ends it instead of causing another crash or an
/// endless loop.
pub fn walk_stack(
    mut fp: u32,
    read: impl Fn(u32) -> Option<u32>,
    mut visit: impl FnMut(u32, u32) -> bool,
) {
    for _ in 0..MAX_FRAME_STEPS {
        // The return address and the caller's frame pointer are right below `fp`.
        let saved = (read(fp.wrapping_sub(4)), read(fp.wrapping_sub(8)));
        let (Some(return_address), Some(caller)) = saved else {
            return;
        };
        if return_address == 0 || !visit(fp, return_address) || caller <= fp {
            return;
        }
        fp = caller;
    }
}

/// Waits for a button to be pressed and let go. One that is held or stuck from the start does not
/// count until it was released once, and release must hold for two samples so contact bounce during
/// a press does not end the wait early.
#[derive(Debug, Default)]
pub struct PressWatch(u8);

impl PressWatch {
    /// Returns `true` once a whole press is over.
    pub fn poll(&mut self, pressed: bool) -> bool {
        // Released, pressed, released twice consecutively.
        self.0 = match (self.0, pressed) {
            (0, false) => 1,
            (1, true) => 2,
            (2, false) => 3,
            (3, false) => 4,
            (3, true) => 2,
            (state, _) => state,
        };
        self.0 >= 4
    }
}

impl CrashRecord {
    pub(crate) fn public_report(&self, event_id: [u8; 8]) -> CrashReport {
        let mut frames = [0; MAX_CRASH_FRAMES];
        for (dst, &pc) in frames.iter_mut().zip(self.frames()) {
            // Corrupted frame chains can point into data. Only expose plausible
            // instruction addresses, preserving the position of interrupted PC and ra.
            if matches!(pc, 0x4000_0000..0x4006_0000 | 0x4037_0000..0x403e_0000 | 0x4200_0000..0x4280_0000)
            {
                *dst = pc;
            }
        }
        CrashReport {
            kind: self.kind as u8,
            in_a_row: self.in_a_row,
            uptime_ms: self.uptime_ms,
            build_id: self.build_id,
            frames,
            count: self.frame_count,
            event_id,
        }
    }
}

pub(crate) struct History {
    pub record: Option<CrashRecord>,
    pub event_id: [u8; 8],
    pub error: bool,
}

/// Only the record responsible for this reset can trigger recovery. Old records
/// in flash or retained across a deliberate restart are for display only.
pub(crate) fn needs_recovery(reason: ResetReason, rtc: Option<&CrashRecord>) -> bool {
    matches!(reason, ResetReason::Crash | ResetReason::Watchdog)
        && rtc.is_some_and(|record| record.in_a_row > QUICK_RESTARTS)
}

/// Keep the latest crash in flash even after the batteries are removed.
pub(crate) fn recover<H: BoardHal>(hal: &mut H, rtc: Option<CrashRecord>) -> History {
    let mut event_id = [0; 8];
    let saved = load(hal.flash(), &mut event_id);
    let Some(record) = rtc else {
        return History {
            record: saved.unwrap_or_default(),
            event_id,
            error: saved.is_err(),
        };
    };
    let fresh = matches!(
        hal.reset_reason(),
        ResetReason::Crash | ResetReason::Watchdog
    );
    let mut error = false;
    if fresh || saved != Ok(Some(record)) {
        // Even identical crashes on different boots must be distinguishable.
        event_id = [0; 8];
        if let Some(source) = hal.update_hal() {
            source.fill_random(&mut event_id);
        }
        error = save(hal.flash(), &record, event_id).is_err();
    }
    History {
        record: Some(record),
        event_id,
        error,
    }
}

/// Forget the crash everywhere.
pub(crate) fn clear<H: BoardHal>(hal: &mut H) -> Result<(), FlashError> {
    hal.clear_crash_record();
    match load(hal.flash(), &mut [0; 8]) {
        Ok(None) => Ok(()),
        _ => hal.flash().erase_sector(FLASH_SECTOR),
    }
}

fn load<F: NorFlash>(
    flash: &mut F,
    event_id: &mut [u8; 8],
) -> Result<Option<CrashRecord>, FlashError> {
    if flash.capacity() < (FLASH_SECTOR + 1) * F::SECTOR_SIZE {
        return Ok(None);
    }
    let mut raw = [0; CRASH_RECORD_BYTES];
    flash.read(FLASH_SECTOR * F::SECTOR_SIZE, &mut raw)?;
    let record = CrashRecord::decode(&raw);
    if record.is_some() {
        // Optional trailer. Older firmware leaves the rest of this sector erased.
        let mut trailer = [0; 12];
        flash.read(
            FLASH_SECTOR * F::SECTOR_SIZE + CRASH_RECORD_BYTES,
            &mut trailer,
        )?;
        if crc32(&trailer[..8]).to_le_bytes() == trailer[8..] {
            event_id.copy_from_slice(&trailer[..8]);
        }
    }
    Ok(record)
}

fn save<F: NorFlash>(
    flash: &mut F,
    record: &CrashRecord,
    event_id: [u8; 8],
) -> Result<(), FlashError> {
    if flash.capacity() < (FLASH_SECTOR + 1) * F::SECTOR_SIZE {
        return Ok(());
    }
    flash.erase_sector(FLASH_SECTOR)?;
    let offset = FLASH_SECTOR * F::SECTOR_SIZE;
    flash.write(offset, &record.encode())?;
    let mut trailer = [0; 12];
    trailer[..8].copy_from_slice(&event_id);
    trailer[8..].copy_from_slice(&crc32(&event_id).to_le_bytes());
    flash.write(offset + CRASH_RECORD_BYTES, &trailer)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    fn record() -> CrashRecord {
        let mut record = CrashRecord::new(CrashKind::Exception, 604_800_123, [0xA5; 32]);
        for address in 1..=MAX_CRASH_FRAMES as u32 {
            assert_eq!(
                record.push_frame(0x4200_0000 + address),
                address < MAX_CRASH_FRAMES as u32
            );
        }
        record.text.write_str("src/main.rs:7: 5 °C").unwrap();
        record.follow(6, 59_999);
        record
    }

    #[test]
    fn only_a_complete_record_decodes() {
        let record = record();
        let raw = record.encode();
        assert_eq!(CrashRecord::decode(&raw), Some(record));

        for fill in [0x00, 0xFF, 0x5A] {
            let mut memory = [fill; CRASH_RECORD_BYTES];
            assert_eq!(CrashRecord::decode(&memory), None);
            // A reset cuts the write short.
            for (at, byte) in raw[..CRASH_RECORD_BYTES - 1].iter().enumerate() {
                memory[at] = *byte;
                assert_eq!(
                    CrashRecord::decode(&memory),
                    None,
                    "{at} bytes over {fill:#x}"
                );
            }
        }
        for bit in 0..CRASH_RECORD_BYTES * 8 {
            let mut damaged = raw;
            damaged[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(CrashRecord::decode(&damaged), None, "bit {bit}");
        }
        // A checksum that fits does not excuse lengths that don't.
        for field in [FRAME_COUNT, TEXT_LEN] {
            let mut impossible = raw;
            impossible[field] = 0xFF;
            let sum = crc32(&impossible[..CRC]);
            impossible[CRC..].copy_from_slice(&sum.to_le_bytes());
            assert_eq!(CrashRecord::decode(&impossible), None);
        }
    }

    #[test]
    fn a_damaged_stack_ends_the_walk() {
        let walk = |stack: &[u32], fp: u32| {
            let mut found = std::vec::Vec::new();
            let read = |address: u32| {
                let offset = address.checked_sub(0x100)? as usize;
                stack
                    .get(offset / 4)
                    .copied()
                    .filter(|_| offset.is_multiple_of(4))
            };
            walk_stack(fp, read, |fp, return_address| {
                found.push((fp, return_address));
                true
            });
            found
        };
        // Saved frame pointer and return address of two functions, then the end of the chain.
        let good = [0x110, 0xA1, 0x118, 0xA2, 0, 0];
        assert_eq!(walk(&good, 0x108), [(0x108, 0xA1), (0x110, 0xA2)]);
        // Points at itself, back, out of memory, and between two words.
        for caller in [0x108, 0x100, 0xFFFF_FFFC, 0x111] {
            let bad = [caller, 0xA1, 0x118, 0xA2, 0, 0];
            assert_eq!(walk(&bad, 0x108), [(0x108, 0xA1)]);
        }
        for fp in [0, 4, 0x100, 0x104, 0x109, 0x11C, u32::MAX] {
            assert_eq!(walk(&good, fp), []);
        }
        let endless: std::vec::Vec<u32> = (0..1_000).map(|word| 0x100 + 4 * (word + 4)).collect();
        assert_eq!(walk(&endless, 0x108).len(), MAX_FRAME_STEPS);
    }

    #[test]
    fn only_a_whole_press_ends_the_wait() {
        let presses = |levels: &[bool]| {
            let mut watch = PressWatch::default();
            levels
                .iter()
                .map(|&pressed| watch.poll(pressed))
                .collect::<std::vec::Vec<_>>()
        };
        assert_eq!(
            presses(&[false, false, true, true, false, false, false]),
            [false, false, false, false, false, true, true]
        );
        // Contact bounce while still held does not finish early.
        assert_eq!(
            presses(&[false, true, false, true, false, false]),
            [false, false, false, false, false, true]
        );
        // Held or stuck since before the wait, then a real press.
        assert_eq!(presses(&[true; 5]), [false; 5]);
        assert_eq!(
            presses(&[true, false, true, false, false]),
            [false, false, false, false, true]
        );
        // Repeated polling after completion never overflows `u8` or flips back to `false`.
        let mut watch = PressWatch::default();
        for &pressed in &[false, true, false, false] {
            watch.poll(pressed);
        }
        for _ in 0..300 {
            assert!(watch.poll(false));
            assert!(watch.poll(true));
        }
    }

    #[test]
    fn only_quick_repeats_make_the_restart_wait() {
        let wait_after = |crashes_before, ran_ms| {
            let mut record = record();
            record.follow(crashes_before, ran_ms);
            record.restart_wait_secs()
        };
        assert_eq!(
            [0, 1, 2, 3, 7].map(|n| wait_after(n, 0)),
            [0, 0, 10, 20, 320]
        );
        assert_eq!([8, 9, 100, 255].map(|n| wait_after(n, 0)), [600; 4]);
        assert_eq!(wait_after(255, SETTLED_MS), 0);
    }

    #[test]
    fn text_fits_on_one_line() {
        let mut record = CrashRecord::new(CrashKind::Panic, 0, [0; 32]);
        assert!(record.text.write_str("left: 1\r\n right: 2").is_ok());
        assert_eq!(record.text.as_str(), "left: 1   right: 2");
        assert!(write!(record.text, "{}", "é".repeat(MAX_CRASH_TEXT)).is_err());
        assert_eq!(record.text.as_str().chars().last(), Some('é'));
        assert_eq!(CrashRecord::decode(&record.encode()), Some(record));

        for (path, short) in [
            (
                "/home/me/.cargo/registry/src/x-1a/esp-hal-1.3.0/src/gpio/mod.rs",
                "esp-hal-1.3.0/src/gpio/mod.rs",
            ),
            (
                "/build/source/firmware/bulb-fw-core/src/power.rs",
                "bulb-fw-core/src/power.rs",
            ),
            ("src/main.rs", "src/main.rs"),
            ("", ""),
        ] {
            assert_eq!(crate_path(path), short);
        }
    }
}
