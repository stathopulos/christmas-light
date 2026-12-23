//! Lightweight lowercase hex encoding & decoding for binary GATT payloads.

use crate::error::BulbError;

/// Encode raw bytes into a lowercase hex string.
pub fn encode_hex(bytes: &[u8]) -> String {
    bulb_core::text_cmd::bytes_to_hex(bytes)
}

/// Decode a hex string (optionally whitespace-separated or prefixed with `0x`) into bytes.
pub fn decode_hex(input: &str) -> Result<Vec<u8>, BulbError> {
    let cleaned: String = input
        .trim()
        .strip_prefix("0x")
        .or_else(|| input.trim().strip_prefix("0X"))
        .unwrap_or(input.trim())
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();

    if !cleaned.len().is_multiple_of(2) {
        return Err(BulbError::InvalidHex(format!(
            "odd hex string length ({})",
            cleaned.len()
        )));
    }

    let bytes = cleaned.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = nibble(pair[0])?;
        let lo = nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn nibble(b: u8) -> Result<u8, BulbError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        other => Err(BulbError::InvalidHex(format!(
            "invalid hex character '{}'",
            other as char
        ))),
    }
}
