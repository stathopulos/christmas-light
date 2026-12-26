//! Tie a running board to the image it was built from.
//!
//! The build ID is the SHA-256 of `firmware.elf`. espflash writes it into the app descriptor, and
//! the firmware reports it in `hw info` and `diag selfcheck`.

use std::{fs, path::Path};

use sha2::{Digest, Sha256};

/// Offset of the ID in an app image: the image and segment headers, then `app_elf_sha256` in
/// `esp_app_desc_t`.
const IN_APP: usize = 0x20 + 0x90;

/// The ID that firmware from this bundle reports.
pub fn of_bundle(dir: &Path) -> Result<String, String> {
    of_elf(&dir.join("firmware.elf"))
}

pub fn of_elf(elf: &Path) -> Result<String, String> {
    let bytes = fs::read(elf).map_err(|err| format!("{}: {err}", elf.display()))?;
    Ok(hex(&Sha256::digest(bytes)))
}

/// The ID stored in an app image.
pub fn in_app(app: &[u8]) -> Result<String, String> {
    match app.get(IN_APP..IN_APP + 32) {
        Some(id) if id != [0; 32] => Ok(hex(id)),
        _ => Err("the image has no build ID. Package it with espflash 4.4 or newer".into()),
    }
}

/// The ID in a `hw info` response.
pub fn reported(hw_info: &str) -> Option<&str> {
    hw_info
        .split_whitespace()
        .find_map(|field| field.strip_prefix("build_id="))
        .filter(|id| id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// Check the ID that a board reported against the image it should run, if there is one.
pub fn check(reported: Option<&str>, expected: Option<&str>) -> Result<(), String> {
    match (reported, expected) {
        (None, _) => Err(
            "the board reports no build ID. Its firmware is too old, or espflash was older than 4.4"
                .into(),
        ),
        (Some(reported), Some(expected)) if reported != expected => Err(format!(
            "WRONG FIRMWARE: the board runs build {reported}, but the given image is {expected}"
        )),
        _ => Ok(()),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn only_the_given_image_passes() {
    let id = "7e30cc09".repeat(8);
    let info = format!("OK fw=0.1.0 build_id={id} hw_rev=1\r\n");
    assert_eq!(reported(&info), Some(&*id));
    assert_eq!(check(Some(&id), Some(&id)), Ok(()));
    assert_eq!(check(Some(&id), None), Ok(()));
    let err = check(Some(&id), Some(&"0".repeat(64))).unwrap_err();
    assert!(err.contains(&id));

    // Firmware from before build IDs, firmware that an old espflash wrote, and serial noise.
    for info in [
        "OK fw=0.1.0 hw_rev=1",
        "OK fw=0.1.0 build_id=none hw_rev=1",
        &info.replace("7e30", "7e3?"),
    ] {
        assert_eq!(reported(info), None);
        assert!(check(reported(info), None).is_err());
    }
    assert!(in_app(&[0; 0x200]).is_err());
}
