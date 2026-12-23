//! BLE GATT Protocol Adapter & Legacy Advertising Packet Builder (`no_std`, zero alloc).
//!
//! Ensures 100% wire compatibility with:
//! - `bulb-client::ble` (`btleplug` on macOS/Linux/Windows)
//! - `bulb-web` (Web Bluetooth)
//! - `apps/ios` (CoreBluetooth)
//!
//! ## Advertising Packet Layout (<= 31 bytes per Bluetooth Core Spec Vol 3 Part C)
//! - **Adv Data (21 bytes)**:
//!   - `[2, 0x01, 0x06]` — Flags: LE General Discoverable Mode + BR/EDR Not Supported
//!   - `[17, 0x07, <16-byte SERVICE_UUID in little-endian wire order>]` — Complete 128-bit Service UUID
//! - **Scan Response (2 + name_len <= 26 bytes)**:
//!   - `[1 + len, 0x09, <UTF-8 BulbName bytes (<= 24 bytes)>]` — Complete Local Name
//!
//! Putting the 128-bit Service UUID in Primary Advertising Data guarantees `btleplug`,
//! CoreBluetooth, and Web Bluetooth find the bulb immediately with `ScanFilter { services: [SERVICE_UUID] }`,
//! while Scan Response carries the full up-to-24-byte user-editable `BulbName` without truncation!

use bulb_core::protocol::SERVICE_UUID_BYTES;
use bulb_core::{BulbName, Command, MAX_NAME_LEN, MAX_PACKET_LEN, TELEMETRY_LEN};

/// Maximum length of a Bluetooth Legacy Advertising or Scan Response payload.
pub const MAX_LEGACY_ADV_LEN: usize = 31;

/// Fixed length of the primary advertising payload (`3` flags + `18` complete 128-bit UUID = 21 B).
pub const ADV_DATA_LEN: usize = 21;

/// AD Type: Flags.
pub const AD_TYPE_FLAGS: u8 = 0x01;
/// AD Type: Complete List of 128-bit Service Class UUIDs.
pub const AD_TYPE_COMPLETE_UUID128: u8 = 0x07;
/// AD Type: Complete Local Name.
pub const AD_TYPE_COMPLETE_LOCAL_NAME: u8 = 0x09;

/// LE General Discoverable (bit 1) | BR/EDR Not Supported (bit 2).
pub const ADV_FLAGS_LE_ONLY: u8 = 0x06;

/// Convert a big-endian RFC 4122 UUID (`bulb_core::protocol::*_UUID_BYTES`) to
/// Bluetooth ATT / Advertising little-endian wire byte order.
pub const fn uuid_be_to_le(be: [u8; 16]) -> [u8; 16] {
    [
        be[15], be[14], be[13], be[12], be[11], be[10], be[9], be[8], be[7], be[6], be[5], be[4],
        be[3], be[2], be[1], be[0],
    ]
}

/// Build the 21-byte Legacy Advertising Data packet advertising `SERVICE_UUID`.
pub const fn build_adv_data() -> [u8; ADV_DATA_LEN] {
    let le = uuid_be_to_le(SERVICE_UUID_BYTES);
    [
        2,
        AD_TYPE_FLAGS,
        ADV_FLAGS_LE_ONLY,
        17,
        AD_TYPE_COMPLETE_UUID128,
        le[0],
        le[1],
        le[2],
        le[3],
        le[4],
        le[5],
        le[6],
        le[7],
        le[8],
        le[9],
        le[10],
        le[11],
        le[12],
        le[13],
        le[14],
        le[15],
    ]
}

/// Build the Scan Response payload carrying the bulb's Complete Local Name (<= 26 bytes).
/// Returns `(buffer, valid_len)`.
pub fn build_scan_response(name: &BulbName) -> ([u8; MAX_LEGACY_ADV_LEN], usize) {
    let mut out = [0u8; MAX_LEGACY_ADV_LEN];
    let bytes = name.as_bytes();
    let len = bytes.len().min(MAX_NAME_LEN).min(MAX_LEGACY_ADV_LEN - 2);
    if len == 0 {
        return (out, 0);
    }
    out[0] = (len + 1) as u8;
    out[1] = AD_TYPE_COMPLETE_LOCAL_NAME;
    out[2..2 + len].copy_from_slice(&bytes[..len]);
    (out, 2 + len)
}

/// Decoded Legacy Advertising + Scan Response snapshot for protocol verification tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedAdvertising {
    pub flags: Option<u8>,
    pub service_uuid_be: Option<[u8; 16]>,
    pub local_name: Option<BulbName>,
}

/// Parse AD LTV structures from raw advertising and scan-response byte slices.
pub fn parse_advertising_packets(adv: &[u8], scan_rsp: &[u8]) -> Option<DecodedAdvertising> {
    if adv.len() > MAX_LEGACY_ADV_LEN || scan_rsp.len() > MAX_LEGACY_ADV_LEN {
        return None;
    }
    let mut out = DecodedAdvertising {
        flags: None,
        service_uuid_be: None,
        local_name: None,
    };

    for slice in [adv, scan_rsp] {
        let mut i = 0usize;
        while i < slice.len() {
            let len = slice[i] as usize;
            if len == 0 {
                break;
            }
            if i + 1 + len > slice.len() {
                return None;
            }
            let ad_type = slice[i + 1];
            let body = &slice[i + 2..i + 1 + len];
            match ad_type {
                AD_TYPE_FLAGS if body.len() == 1 => {
                    out.flags = Some(body[0]);
                }
                AD_TYPE_COMPLETE_UUID128 if body.len() == 16 => {
                    let mut le = [0u8; 16];
                    le.copy_from_slice(body);
                    out.service_uuid_be = Some(uuid_be_to_le(le));
                }
                AD_TYPE_COMPLETE_LOCAL_NAME => {
                    out.local_name = BulbName::from_utf8_bytes(body);
                }
                _ => {}
            }
            i += 1 + len;
        }
    }

    Some(out)
}

/// Encoded GATT characteristic cache and dirty notification flags.
#[derive(Debug, Clone)]
pub struct BleGattSnapshot {
    pub state_buf: [u8; MAX_PACKET_LEN],
    pub state_len: usize,
    pub telemetry_buf: [u8; TELEMETRY_LEN],
    pub frame_buf: [u8; 36],
    pub state_dirty: bool,
    pub telemetry_dirty: bool,
    pub frame_dirty: bool,
    pub state_seq: u32,
    pub telemetry_seq: u32,
    pub frame_seq: u32,
    pub adv_name_dirty: bool,
}

impl Default for BleGattSnapshot {
    fn default() -> Self {
        Self::new()
    }
}

impl BleGattSnapshot {
    pub const fn new() -> Self {
        Self {
            state_buf: [0; MAX_PACKET_LEN],
            state_len: 0,
            telemetry_buf: [0; TELEMETRY_LEN],
            frame_buf: [0; 36],
            state_dirty: true,
            telemetry_dirty: true,
            frame_dirty: true,
            state_seq: 0,
            telemetry_seq: 0,
            frame_seq: 0,
            adv_name_dirty: true,
        }
    }

    #[inline]
    pub fn state_bytes(&self) -> &[u8] {
        &self.state_buf[..self.state_len]
    }
}

/// Live BLE link & protocol counters reported by `hw ble` and test suites.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BleStats {
    pub connected: bool,
    pub advertising: bool,
    pub commands_received: u32,
    pub command_errors: u32,
    pub state_notifications: u32,
    pub telemetry_notifications: u32,
    pub frame_notifications: u32,
    pub last_command: Option<u8>,
}

impl BleStats {
    pub fn record_command(&mut self, cmd: &Command) {
        self.commands_received = self.commands_received.saturating_add(1);
        self.last_command = Some(command_opcode(cmd));
    }
}

/// Map a decoded [`Command`] back to its protocol opcode byte for diagnostics.
pub const fn command_opcode(cmd: &Command) -> u8 {
    match cmd {
        Command::SetPower { .. } => 0x01,
        Command::SetBrightness { .. } => 0x02,
        Command::SetSolidColor { .. } => 0x03,
        Command::SetBuiltinPattern { .. } => 0x04,
        Command::SetCustomPattern { .. } => 0x05,
        Command::SetSleepConfig { .. } => 0x06,
        Command::SleepNow { .. } => 0x07,
        Command::Wake => 0x08,
        Command::SyncClock { .. } => 0x09,
        Command::SetName { .. } => 0x0A,
        Command::SavePreset { .. } => 0x0B,
        Command::RecallPreset { .. } => 0x0C,
        Command::Identify => 0x0D,
        Command::SetPowerLimit { .. } => 0x0E,
        Command::SetBatteryCapacity { .. } => 0x0F,
        Command::RequestState => 0x10,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advertising_and_scan_response_roundtrip_within_31_bytes() {
        let adv = build_adv_data();
        assert!(adv.len() <= MAX_LEGACY_ADV_LEN);

        let name = BulbName::from_str_trunc("Porch Christmas Bulb 001");
        let (sr, sr_len) = build_scan_response(&name);
        assert!(sr_len <= MAX_LEGACY_ADV_LEN);

        let decoded = parse_advertising_packets(&adv, &sr[..sr_len]).unwrap();
        assert_eq!(decoded.flags, Some(ADV_FLAGS_LE_ONLY));
        assert_eq!(decoded.service_uuid_be, Some(SERVICE_UUID_BYTES));
        assert_eq!(decoded.local_name, Some(name));
    }
}
