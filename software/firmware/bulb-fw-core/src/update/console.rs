//! `owner` and `update` on the USB serial console.

use bulb_core::update::{MAX_UPDATE_LEN, PUBLIC_KEY_LEN};

use super::owner::OwnerState;
use super::UpdateLink;
use crate::hal::BoardHal;
use crate::runtime::FirmwareApp;

/// `update <hex>` has to fit in the console's 256-character line.
pub const MAX_CONSOLE_MESSAGE: usize = 120;

/// `owner`, `owner claim <key> [replace]` or `owner release`.
pub(crate) fn owner<'a, H: BoardHal, W: core::fmt::Write>(
    app: &mut FirmwareApp<H>,
    mut args: impl Iterator<Item = &'a str>,
    out: &mut W,
) -> bool {
    let change = match (args.next(), args.next(), args.next(), args.next()) {
        (None, ..) => Ok(()),
        (Some("release"), None, ..) => app.set_owner(None),
        (Some("claim"), Some(key), replace @ (None | Some("replace")), None) => {
            let mut raw = [0; PUBLIC_KEY_LEN];
            if decode_hex(key, &mut raw) != Some(PUBLIC_KEY_LEN) {
                let _ = writeln!(out, "ERR the key must be {} hex digits", 2 * PUBLIC_KEY_LEN);
                return false;
            }
            if matches!(app.owner(), OwnerState::Key(key) if key != raw) && replace.is_none() {
                let _ = writeln!(out, "ERR somebody else owns this bulb");
                return false;
            }
            app.set_owner(Some(&raw))
        }
        _ => {
            let _ = writeln!(out, "ERR usage: owner [claim <key> [replace]|release]");
            return false;
        }
    };
    if let Err(err) = change {
        let _ = writeln!(out, "ERR owner={err:?}");
        return false;
    }
    let _ = write!(out, "OK owner=");
    match app.owner() {
        OwnerState::None => drop(write!(out, "none")),
        OwnerState::Damaged => drop(write!(out, "damaged")),
        OwnerState::Key(key) => write_hex(out, &key),
    }
    let _ = writeln!(out);
    true
}

/// `update <hex>` takes one message of the update characteristic. Both it and plain `update` answer
/// with the status in hex. Plain `update` adds the parts that a person may want to read.
pub(crate) fn update<'a, H: BoardHal, W: core::fmt::Write>(
    app: &mut FirmwareApp<H>,
    mut args: impl Iterator<Item = &'a str>,
    now_ms: u64,
    out: &mut W,
) -> bool {
    let message = args.next();
    if args.next().is_some() {
        let _ = writeln!(out, "ERR usage: update [hex]");
        return false;
    }
    let result = match message {
        None => Ok(()),
        Some(hex) => {
            let mut raw = [0; MAX_UPDATE_LEN];
            // An empty message is malformed, which is also right for bad hex.
            let len = decode_hex(hex, &mut raw).unwrap_or(0);
            app.handle_update(&raw[..len], UpdateLink::Console, now_ms)
        }
    };
    let _ = write!(out, "{} update=", if result.is_ok() { "OK" } else { "ERR" });
    let status = app.update_status(MAX_CONSOLE_MESSAGE);
    write_hex(out, &status.encode());
    if message.is_none() {
        let _ = write!(
            out,
            " slot={} phase={:?} last={:?} error={:?}",
            status.slot, status.phase, status.outcome, status.error
        );
    }
    let _ = writeln!(out);
    result.is_ok()
}

fn write_hex<W: core::fmt::Write>(out: &mut W, bytes: &[u8]) {
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
}

fn decode_hex(hex: &str, out: &mut [u8]) -> Option<usize> {
    let (pairs, []) = hex.as_bytes().as_chunks::<2>() else {
        return None;
    };
    for (pair, out) in pairs.iter().zip(out.get_mut(..pairs.len())?) {
        let digit = |c: u8| char::from(c).to_digit(16);
        *out = (digit(pair[0])? << 4 | digit(pair[1])?) as u8;
    }
    Some(pairs.len())
}
