//! Read-only, public subset of the crash record. Never send free-form text over BLE.
use core::fmt;

pub const CHAR_DIAGNOSTICS_UUID: &str = "c1050007-b01b-4c48-9a54-786d61730001";
pub const CHAR_DIAGNOSTICS_UUID_BYTES: [u8; 16] = [
    0xc1, 0x05, 0x00, 0x07, 0xb0, 0x1b, 0x4c, 0x48, 0x9a, 0x54, 0x78, 0x6d, 0x61, 0x73, 0x00, 0x01,
];
pub const MAX_FRAMES: usize = 20;
pub const MAX_DIAGNOSTICS_LEN: usize = 53 + MAX_FRAMES * 4;

#[derive(Debug, PartialEq, Eq)]
pub struct Diagnostics {
    pub recovery: bool,
    pub crash: Option<CrashReport>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CrashReport {
    pub kind: u8,
    pub in_a_row: u8,
    pub event_id: [u8; 8],
    pub uptime_ms: u64,
    pub build_id: [u8; 32],
    pub frames: [u32; MAX_FRAMES],
    pub count: usize,
}

impl Diagnostics {
    /// Key for a locally acknowledged report, scoped to one bulb by the caller.
    /// Legacy reports lack an event ID. Canonicalize them to ignore new extension
    /// bytes, and leave out the version and the independently changing recovery bit.
    #[cfg(feature = "alloc")]
    pub fn token(&self) -> Option<alloc::string::String> {
        use crate::text_cmd::bytes_to_hex;
        let crash = self.crash.as_ref()?;
        Some(if crash.event_id == [0; 8] {
            bytes_to_hex(&self.encode(&mut [0; MAX_DIAGNOSTICS_LEN])[2..])
        } else {
            bytes_to_hex(&crash.event_id)
        })
    }

    pub fn encode<'a>(&self, out: &'a mut [u8; MAX_DIAGNOSTICS_LEN]) -> &'a [u8] {
        out[..3].copy_from_slice(&[1, self.recovery.into(), 0]);
        let Some(c) = &self.crash else {
            return &out[..3];
        };
        out[2] = c.kind;
        out[3] = c.in_a_row;
        out[4..12].copy_from_slice(&c.event_id);
        out[12..20].copy_from_slice(&c.uptime_ms.to_le_bytes());
        out[20..52].copy_from_slice(&c.build_id);
        let n = c.count.min(MAX_FRAMES);
        out[52] = n as u8;
        for (chunk, frame) in out[53..]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(&c.frames[..n])
        {
            chunk.copy_from_slice(&frame.to_le_bytes());
        }
        &out[..53 + n * 4]
    }

    pub fn decode(raw: &[u8]) -> Option<Self> {
        let [1, flags, kind, ..] = raw else {
            return None;
        };
        let recovery = flags & 1 != 0;
        if *kind == 0 {
            return Some(Self {
                recovery,
                crash: None,
            });
        }
        let count = usize::from(*raw.get(52)?);
        if count > MAX_FRAMES || raw[3] == 0 || !matches!(kind, 1..=3) {
            return None;
        }
        let mut frames = [0; MAX_FRAMES];
        for (frame, chunk) in frames
            .iter_mut()
            .zip(raw.get(53..53 + 4 * count)?.as_chunks::<4>().0)
        {
            *frame = u32::from_le_bytes(*chunk);
        }
        Some(Self {
            recovery,
            crash: Some(CrashReport {
                kind: *kind,
                in_a_row: raw[3],
                event_id: raw[4..12].try_into().ok()?,
                uptime_ms: u64::from_le_bytes(raw[12..20].try_into().ok()?),
                build_id: raw[20..52].try_into().ok()?,
                frames,
                count,
            }),
        })
    }
}

/// Compatible with bulb-fw-test crash --log.
impl fmt::Display for CrashReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.kind {
            1 => "panic",
            2 => "exception",
            3 => "hang",
            _ => "unknown",
        };
        write!(
            f,
            "crash={kind} uptime_ms={} in_a_row={} build_id=",
            self.uptime_ms, self.in_a_row
        )?;
        if self.build_id == [0; 32] {
            f.write_str("none")?;
        } else {
            for byte in self.build_id {
                write!(f, "{byte:02x}")?;
            }
        }
        f.write_str("\nCRASH text withheld\nCRASH pc")?;
        for frame in self.frames.iter().take(self.count) {
            write!(f, " 0x{frame:08x}")?;
        }
        Ok(())
    }
}
