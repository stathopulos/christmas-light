//! Drive the real worker and Web Bluetooth adapter with a scripted radio.
use super::{run_page, Duration, Path, Result, Router};
use bulb_core::{update::*, SERVICE_UUID};
use bulb_update::{owner::OwnerFile, FirmwareImage};
use sha2::{Digest, Sha256};
use ssh_key::{
    private::{Ed25519Keypair, KeypairData, PrivateKey},
    Cipher, Kdf, LineEnding,
};

pub async fn check(dist: &Path) -> Result {
    // Public, deterministic test vector. No user key or file system access.
    let pair = KeypairData::from(Ed25519Keypair::from_seed(&[0; 32]));
    let key = PrivateKey::new(pair, "smoke test")?
        .encrypt_with(
            Cipher::Aes256Ctr,
            Kdf::Bcrypt {
                salt: vec![0; 16],
                rounds: 1,
            },
            1,
            "test",
        )?
        .to_openssh(LineEnding::LF)?;
    let signer = OwnerFile::parse(key.as_bytes())?.unlock("test")?;
    let app = |version: &str| {
        let mut bytes = vec![0; 512];
        bytes[0] = 0xe9;
        bytes[12] = 5;
        bytes[48..48 + version.len()].copy_from_slice(version.as_bytes());
        bytes[80..95].copy_from_slice(b"bulb-fw-esp32c3");
        bytes.extend_from_slice(&Sha256::digest(&bytes));
        bytes
    };
    let image = FirmwareImage::parse(app("1.2.3"))?;
    let info = image.info();
    let mut status = UpdateStatus {
        phase: UpdatePhase::Idle,
        claimed: true,
        error: None,
        outcome: UpdateOutcome::None,
        received: 0,
        max_data: 128,
        slot: 0,
        fw_version: [1, 2, 2],
        nonce: [1; 16],
        image_id: [0; 20],
    };
    let installed = status.encode();
    let switched = UpdateStatus { slot: 1, ..status };
    let receiving = UpdateStatus {
        phase: UpdatePhase::Receiving,
        ..status
    };
    status.fw_version = [1, 2, 4];
    let newer = status.encode();
    let begin = signer.sign(&info.signed_bytes(&status.nonce));
    status.phase = UpdatePhase::Trial;
    status.fw_version = [1, 2, 3];
    status.slot = 1;
    status.nonce = [2; 16];
    status.image_id = info.id();
    let trial = status.encode();
    // Reinstalling the same app can leave a matching Kept response from a previous boot.
    let mut stale = status;
    stale.phase = UpdatePhase::Idle;
    stale.slot = 0;
    stale.nonce = [1; 16];
    stale.outcome = UpdateOutcome::Kept;
    let mut small = status;
    small.max_data = 16;
    let mut wrong = status;
    wrong.image_id[0] ^= 1;
    let mut rollback = status;
    rollback.phase = UpdatePhase::Idle;
    rollback.outcome = UpdateOutcome::RolledBack;
    rollback.fw_version = [1, 2, 2];
    rollback.slot = 0;
    let mut prior = rollback;
    prior.image_id[0] ^= 1;
    let mut busy = status;
    busy.error = Some(UpdateError::Busy);
    let confirm = signer.sign(&confirm_signed_bytes(&status.nonce, &status.image_id));
    status.phase = UpdatePhase::Idle;
    status.outcome = UpdateOutcome::Kept;
    let mut writes = vec![
        packet(UpdateRequest::Challenge),
        packet(UpdateRequest::Begin {
            image: info,
            signature: &begin,
        }),
    ];
    for (i, bytes) in image.bytes().chunks(128).enumerate() {
        writes.push(packet(UpdateRequest::Data {
            offset: (i * 128) as u32,
            bytes,
        }));
    }
    writes.extend([
        packet(UpdateRequest::Install),
        packet(UpdateRequest::Challenge),
        packet(UpdateRequest::Confirm {
            signature: &confirm,
        }),
    ]);
    let fixture = serde_json::json!({
        "service": SERVICE_UUID, "characteristic": CHAR_UPDATE_UUID, "writes": writes,
        "installed": installed.as_slice(), "trial": trial.as_slice(), "kept": status.encode().as_slice(),
        "stale": stale.encode().as_slice(), "small": small.encode().as_slice(),
        "prior": prior.encode().as_slice(),
        "wrong": wrong.encode().as_slice(), "rollback": rollback.encode().as_slice(),
        "busy": busy.encode().as_slice(), "newer": newer.as_slice(),
        "switched": switched.encode().as_slice(), "receiving": receiving.encode().as_slice(),
        "image": image.bytes(), "key": key.as_str(),
        "candidate": app("1.2.2-rc.1"), "invalid": app("1.2.3-")
    });
    for scenario in [
        "switched",
        "newer",
        "receiving",
        "stale",
        "small",
        "picker",
        "older",
        "candidate",
        "invalid",
        "interrupt",
        "cancel",
        "pagehide",
        "wrong",
        "prior",
        "rollback",
        "stalled",
        "success",
    ] {
        let script = format!(
            "const fixture = {fixture}, scenario = {scenario:?};{}",
            include_str!("updater.js")
        );
        let result = run_page(dist, &script, Router::new(), Duration::from_secs(45)).await?;
        if result.as_deref() != Some("passed") {
            return Err(format!("updater smoke failed ({scenario}): {result:?}").into());
        }
    }
    Ok(())
}

fn packet(request: UpdateRequest<'_>) -> Vec<u8> {
    let mut buf = [0; MAX_UPDATE_LEN];
    let len = request.encode(&mut buf).unwrap();
    buf[..len].to_vec()
}
