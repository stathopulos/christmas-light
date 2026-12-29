use std::{cell::RefCell, collections::VecDeque, future::ready, time::Duration};

use bulb_core::update::*;
use bulb_update::{
    confirm, confirm_in_slot, send, Error, FirmwareImage, FirmwareVersion, UpdateTransport,
};
use futures::executor::block_on;
use sha2::{Digest, Sha256};

#[test]
fn parses_only_semver_that_fits_the_wire_format() {
    for (text, expected) in [
        ("0.2.0", [0, 2, 0]),
        ("255.255.255", [255; 3]),
        ("1.3.4+build.9", [1, 3, 4]),
        ("1.3.4-beta.2+abc", [1, 3, 4]),
    ] {
        assert_eq!(FirmwareVersion::parse(text).unwrap().numbers, expected);
    }
    for text in [
        "",
        "0.2",
        "1.2.3.4",
        "v0.9.0",
        "+1.2.3",
        "01.2.3",
        "1.02.3",
        "1.2.03",
        "256.0.0",
        "1.256.0",
        "1.2.256",
        "1.2.3-",
        "1.2.3+...",
        "1.2.3-rc.01",
        "1.2.3 ",
    ] {
        assert_eq!(FirmwareVersion::parse(text), None, "{text}");
    }
}

#[test]
fn comparison_treats_an_installed_version_as_a_release() {
    let installed = [1, 9, 0];
    for (text, older) in [
        ("1.8.9", true),
        ("1.9.0", false),
        ("1.9.0+build.1", false),
        ("1.9.0-rc.1", true),
        ("1.10.0-rc.1", false),
    ] {
        let version = FirmwareVersion::parse(text).unwrap();
        assert_eq!(version.is_downgrade_from(installed), older, "{text}");
    }
}

fn image() -> FirmwareImage {
    let mut bytes = vec![0; 275];
    bytes[0] = 0xe9;
    bytes[12] = 5;
    bytes[48..53].copy_from_slice(b"1.2.3");
    bytes[80..95].copy_from_slice(b"bulb-fw-esp32c3");
    bytes.extend_from_slice(&Sha256::digest(&bytes));
    FirmwareImage::parse(bytes).unwrap()
}

fn trial(image: &FirmwareImage) -> UpdateStatus {
    UpdateStatus {
        phase: UpdatePhase::Trial,
        claimed: true,
        error: None,
        outcome: UpdateOutcome::None,
        received: 0,
        max_data: 103,
        slot: 1,
        fw_version: [1, 2, 3],
        nonce: [7; NONCE_LEN],
        image_id: image.info().id(),
    }
}

// A local-only connection, like a Web Bluetooth handle. Each write consumes one reply.
struct Link {
    reads: RefCell<VecDeque<UpdateStatus>>,
    replies: RefCell<VecDeque<Result<(), Error<&'static str>>>>,
    offline_after_reads: bool,
    writes: RefCell<Vec<Vec<u8>>>,
    max_write: usize,
}

impl Link {
    fn new(
        reads: impl Into<VecDeque<UpdateStatus>>,
        replies: impl Into<VecDeque<Result<(), Error<&'static str>>>>,
    ) -> Self {
        Self {
            reads: reads.into().into(),
            replies: replies.into().into(),
            offline_after_reads: false,
            writes: RefCell::default(),
            max_write: MAX_UPDATE_LEN,
        }
    }
}

impl UpdateTransport for Link {
    type Error = &'static str;

    fn write_limit(&self) -> usize {
        self.max_write
    }

    async fn read_update(&self) -> Result<Vec<u8>, Error<Self::Error>> {
        if self.offline_after_reads && self.reads.borrow().is_empty() {
            return Err(Error::Adapter("link gone"));
        }
        Ok(self
            .reads
            .borrow_mut()
            .pop_front()
            .unwrap()
            .encode()
            .to_vec())
    }

    async fn write_update(&self, message: &[u8]) -> Result<(), Error<Self::Error>> {
        self.writes.borrow_mut().push(message.to_vec());
        self.replies.borrow_mut().pop_front().unwrap()
    }
}

#[test]
fn resumes_at_acknowledged_offset_and_sends_unaligned_tail() {
    let image = image();
    assert_eq!(image.version(), "1.2.3");
    let mut damaged = image.bytes().to_vec();
    damaged[120] ^= 1;
    assert!(FirmwareImage::parse(damaged).is_err());
    let start = UpdateStatus {
        phase: UpdatePhase::Idle,
        ..trial(&image)
    };
    let ack = UpdateStatus {
        phase: UpdatePhase::Receiving,
        received: 100,
        ..start
    };
    let link = Link::new(
        [start, ack],
        [
            Ok(()),
            Ok(()),
            Err(Error::Adapter("lost reply")),
            Ok(()),
            Ok(()),
            Ok(()),
            Ok(()),
        ],
    );
    let mut progress = Vec::new();
    block_on(send(
        &link,
        &image,
        |bytes| {
            assert_eq!(bytes, image.info().signed_bytes(&start.nonce));
            Ok([3; SIGNATURE_LEN])
        },
        |sent| progress.push(sent),
    ))
    .unwrap();
    assert_eq!(progress, [100, 200, 300, 307]);
    let writes = link.writes.borrow();
    let request = |index: usize| UpdateRequest::decode(&writes[index]).unwrap();
    assert_eq!(request(0), UpdateRequest::Challenge);
    assert_eq!(
        request(1),
        UpdateRequest::Begin {
            image: image.info(),
            signature: &[3; SIGNATURE_LEN]
        }
    );
    for (i, bytes) in image.bytes().chunks(100).enumerate() {
        assert_eq!(
            request(i + 2),
            UpdateRequest::Data {
                offset: (i * 100) as u32,
                bytes
            }
        );
    }
    assert_eq!(request(6), UpdateRequest::Install);
}

#[test]
fn refuses_to_sign_before_claim_or_with_small_packets() {
    let image = image();
    for status in [
        UpdateStatus {
            claimed: false,
            ..trial(&image)
        },
        UpdateStatus {
            max_data: 20,
            ..trial(&image)
        },
    ] {
        let link = Link::new([status], [Ok(())]);
        let result = block_on(send(
            &link,
            &image,
            |_| panic!("must not sign"),
            |_| panic!("no progress"),
        ));
        if status.claimed {
            assert!(matches!(result, Err(Error::Transport(_))));
        } else {
            assert!(matches!(result, Err(Error::Update(UpdateError::Unclaimed))));
        }
    }
}

#[test]
fn rechecks_identity_and_ownership_after_challenge() {
    let image = image();
    let status = trial(&image);
    for changed in [
        UpdateStatus {
            image_id: [0; IMAGE_ID_LEN],
            ..status
        },
        UpdateStatus {
            claimed: false,
            ..status
        },
        UpdateStatus {
            phase: UpdatePhase::Idle,
            outcome: UpdateOutcome::RolledBack,
            ..status
        },
    ] {
        let link = Link::new([status, changed], [Ok(())]);
        assert!(block_on(confirm(
            &link,
            &image,
            |_| ready(()),
            |_| panic!("must not sign")
        ))
        .is_err());
        assert_eq!(link.writes.borrow().len(), 1);
    }
}

#[test]
fn only_the_new_slot_can_sign_or_report_kept() {
    let image = image();
    for expected in [0, 1] {
        let running = UpdateStatus {
            slot: expected,
            ..trial(&image)
        };
        let restarting = UpdateStatus {
            phase: UpdatePhase::Restarting,
            slot: 1 - expected,
            ..running
        };
        let link = Link::new([restarting, running, running], [Ok(()), Ok(())]);
        block_on(confirm_in_slot(
            &link,
            &image,
            expected,
            |_| ready(()),
            |_| Ok([0; SIGNATURE_LEN]),
        ))
        .unwrap();
        assert_eq!(link.writes.borrow().len(), 2);

        let kept = UpdateStatus {
            phase: UpdatePhase::Idle,
            outcome: UpdateOutcome::Kept,
            ..running
        };
        for slot in [expected, 1 - expected, 2] {
            let reply = UpdateStatus { slot, ..kept };
            for status in [reply, UpdateStatus { slot, ..running }] {
                if status.phase == UpdatePhase::Trial && slot == expected {
                    continue;
                }
                for after_challenge in [false, true] {
                    let link = if after_challenge {
                        Link::new([running, status], [Ok(())])
                    } else {
                        Link::new([status], [])
                    };
                    let result = block_on(confirm_in_slot(
                        &link,
                        &image,
                        expected,
                        |_| ready(()),
                        |_| panic!("unexpected signature"),
                    ));
                    assert_eq!(result.is_ok(), slot == expected);
                    assert_eq!(link.writes.borrow().len(), usize::from(after_challenge));
                }
            }
        }
    }
}

#[test]
fn lost_confirm_reply_requires_kept_in_the_new_slot() {
    let image = image();
    let running = trial(&image);
    let kept = UpdateStatus {
        phase: UpdatePhase::Idle,
        outcome: UpdateOutcome::Kept,
        ..running
    };
    let confirm = |reply| {
        let link = Link::new(
            [running, running, reply],
            [Ok(()), Err(Error::Adapter("lost confirm reply"))],
        );
        let result = block_on(confirm_in_slot(
            &link,
            &image,
            running.slot,
            |_| ready(()),
            |_| Ok([0; SIGNATURE_LEN]),
        ));
        assert_eq!(link.writes.borrow().len(), 2);
        result
    };
    confirm(kept).unwrap();
    for slot in [0, 2] {
        assert!(matches!(
            confirm(UpdateStatus { slot, ..kept }),
            Err(Error::Command(_))
        ));
    }
    let rollback = UpdateStatus {
        slot: 0,
        outcome: UpdateOutcome::RolledBack,
        ..kept
    };
    assert!(
        matches!(confirm(rollback), Err(Error::Command(reason)) if reason.contains("went back"))
    );
    assert!(matches!(
        confirm(running),
        Err(Error::Adapter("lost confirm reply"))
    ));
}

#[test]
fn invalid_expected_slot_is_never_signed_and_rollback_keeps_its_diagnostic() {
    let image = image();
    let invalid = UpdateStatus {
        slot: 2,
        ..trial(&image)
    };
    let rollback = UpdateStatus {
        phase: UpdatePhase::Idle,
        outcome: UpdateOutcome::RolledBack,
        slot: 0,
        ..invalid
    };
    for (status, expected, message) in [(invalid, 2, "slot"), (rollback, 1, "went back")] {
        let link = Link::new([status], []);
        let err = block_on(confirm_in_slot(
            &link,
            &image,
            expected,
            |_| ready(()),
            |_| panic!("unexpected signature"),
        ))
        .unwrap_err();
        assert!(matches!(err, Error::Command(reason) if reason.contains(message)));
    }
}

#[test]
fn busy_reuses_only_the_same_trial_nonce() {
    let image = image();
    let status = trial(&image);
    let next = UpdateStatus {
        nonce: [8; NONCE_LEN],
        ..status
    };
    let busy = UpdateStatus {
        error: Some(UpdateError::Busy),
        ..status
    };
    let link = Link::new(
        [status, status, busy, status, busy, next, next],
        [
            Ok(()),
            Err(Error::Adapter("busy")),
            Err(Error::Adapter("busy")),
            Ok(()),
            Ok(()),
        ],
    );
    let mut signed = Vec::new();
    let mut waits = Vec::new();
    block_on(confirm(
        &link,
        &image,
        |delay| {
            waits.push(delay);
            ready(())
        },
        |bytes| {
            signed.push(bytes.to_vec());
            Ok([signed.len() as u8; SIGNATURE_LEN])
        },
    ))
    .unwrap();
    assert_eq!(
        signed,
        [status, next].map(|s| confirm_signed_bytes(&s.nonce, &s.image_id))
    );
    assert_eq!(
        waits,
        [
            Duration::from_secs(10),
            Duration::from_millis(500),
            Duration::from_millis(500)
        ]
    );
    let writes = link.writes.borrow();
    assert_eq!(writes[1], writes[2]);
    assert_ne!(writes[2], writes[4]);
}

#[cfg(feature = "owner")]
#[test]
fn import_encrypted_owner_and_verify_both_signatures() {
    use bulb_update::owner::{OwnerError, OwnerFile};
    use ed25519_dalek::{Signature, VerifyingKey};
    use ssh_key::{
        private::{Ed25519Keypair, KeypairData, PrivateKey},
        Cipher, Kdf, LineEnding,
    };
    let key = PrivateKey::new(
        KeypairData::from(Ed25519Keypair::from_seed(&[9; 32])),
        "test",
    )
    .unwrap();
    let plain = key.to_openssh(LineEnding::LF).unwrap();
    assert!(matches!(
        OwnerFile::parse(plain.as_bytes()),
        Err(OwnerError::Unencrypted)
    ));
    assert!(matches!(
        OwnerFile::parse(b"invalid"),
        Err(OwnerError::Invalid)
    ));
    let encrypted = key
        .encrypt_with(
            Cipher::Aes256Ctr,
            Kdf::Bcrypt {
                salt: vec![1; 16],
                rounds: 1,
            },
            42,
            "test password",
        )
        .unwrap()
        .to_openssh(LineEnding::LF)
        .unwrap();
    let file = OwnerFile::parse(encrypted.as_bytes()).unwrap();
    assert!(file.unlock("wrong").is_err());
    let signer = file.unlock("test password").unwrap();
    let public = VerifyingKey::from_bytes(&file.public_key()).unwrap();
    let info = image().info();
    let nonce = [2; NONCE_LEN];
    for message in [
        info.signed_bytes(&nonce).as_slice(),
        confirm_signed_bytes(&nonce, &info.id()).as_slice(),
    ] {
        let signature = Signature::from_bytes(&signer.sign(message));
        public.verify_strict(message, &signature).unwrap();
        assert!(public.verify_strict(b"other", &signature).is_err());
    }
}

#[test]
fn local_and_remote_packet_limits_are_checked_before_signing() {
    let image = image();
    let mut link = Link::new([], []);
    link.max_write = BEGIN_LEN - 1;
    assert!(matches!(
        block_on(send(&link, &image, |_| panic!("signed"), |_| {})),
        Err(Error::Transport(_))
    ));
    assert!(link.writes.borrow().is_empty());

    for (local, remote) in [
        (CONFIRM_LEN - 1, 100),
        (200, CONFIRM_LEN - DATA_HEADER_LEN - 1),
    ] {
        let mut status = trial(&image);
        status.max_data = remote as u8;
        let mut link = Link::new([status], []);
        link.max_write = local;
        assert!(matches!(
            block_on(confirm(
                &link,
                &image,
                |_| async { panic!("waited") },
                |_| panic!("signed")
            )),
            Err(Error::Transport(_))
        ));
        assert!(link.writes.borrow().is_empty());
    }
}

#[test]
fn an_acknowledgement_cannot_skip_bytes_or_continue_a_busy_transfer() {
    let image = image();
    let start = UpdateStatus {
        phase: UpdatePhase::Idle,
        ..trial(&image)
    };
    for (received, error) in [
        (4, None),
        (104, None),
        (u32::MAX, None),
        (0, Some(UpdateError::Busy)),
    ] {
        let status = UpdateStatus {
            phase: UpdatePhase::Receiving,
            received,
            error,
            ..start
        };
        let link = Link::new(
            [start, status],
            [Ok(()), Ok(()), Err(Error::Adapter("lost reply"))],
        );
        let result = block_on(send(
            &link,
            &image,
            |_| Ok([4; SIGNATURE_LEN]),
            |_| panic!("invalid progress"),
        ));
        if let Some(reason) = error {
            assert!(matches!(result, Err(Error::Update(x)) if x == reason));
        } else {
            assert!(matches!(result, Err(Error::Transport(_))));
        }
        assert_eq!(link.writes.borrow().len(), 3);
    }
}

#[test]
fn lost_install_reply_requires_the_matching_image_to_be_restarting_or_on_trial() {
    let image = image();
    let start = UpdateStatus {
        phase: UpdatePhase::Idle,
        ..trial(&image)
    };
    for (phase, ours, accepted) in [
        (UpdatePhase::Restarting, true, true),
        (UpdatePhase::Trial, true, true),
        (UpdatePhase::Restarting, false, false),
        (UpdatePhase::Idle, true, false),
        (UpdatePhase::Receiving, true, false),
    ] {
        let report = UpdateStatus {
            phase,
            outcome: if phase == UpdatePhase::Idle {
                UpdateOutcome::Kept
            } else {
                UpdateOutcome::None
            },
            image_id: if ours {
                start.image_id
            } else {
                [0; IMAGE_ID_LEN]
            },
            ..start
        };
        let link = Link::new(
            [start, report],
            [
                Ok(()),
                Ok(()),
                Ok(()),
                Ok(()),
                Ok(()),
                Ok(()),
                Err(Error::Adapter("lost install reply")),
            ],
        );
        let result = block_on(send(&link, &image, |_| Ok([4; SIGNATURE_LEN]), |_| {}));
        assert_eq!(result.is_ok(), accepted, "{phase:?} {ours}");
        if !accepted {
            // An answering bulb that did not install must never look like a lost connection.
            assert!(matches!(result, Err(Error::Command(_))), "{result:?}");
        }
        assert_eq!(link.writes.borrow().len(), 7);
    }
}

#[test]
fn lost_link_only_allows_slot_checked_recovery_after_the_last_chunk() {
    let image = image();
    let start = UpdateStatus {
        phase: UpdatePhase::Idle,
        ..trial(&image)
    };
    for (reviewed, successes, recover) in [(true, 5, false), (true, 6, true), (false, 6, false)] {
        let mut replies = (0..successes).map(|_| Ok(())).collect::<VecDeque<_>>();
        replies.push_back(Err(Error::Adapter("lost write")));
        let mut link = Link::new([start], replies);
        link.offline_after_reads = true;
        let result = if reviewed {
            block_on(bulb_update::send_with_status(
                &link,
                &image,
                |_, _| Ok([4; SIGNATURE_LEN]),
                |_| {},
            ))
        } else {
            block_on(send(&link, &image, |_| Ok([4; SIGNATURE_LEN]), |_| {}))
        };
        assert_eq!(result.is_ok(), recover);
        assert_eq!(link.writes.borrow().len(), successes + 1);
    }
}

#[test]
fn smallest_transport_handles_aligned_packets_and_exact_confirmation_limit() {
    let image = image();
    let mut start = trial(&image);
    start.max_data = 236;
    let mut link = Link::new([start], (0..7).map(|_| Ok(())).collect::<VecDeque<_>>());
    link.max_write = BEGIN_LEN;
    let mut sent = Vec::new();
    block_on(send(
        &link,
        &image,
        |_| Ok([1; SIGNATURE_LEN]),
        |n| sent.push(n),
    ))
    .unwrap();
    assert_eq!(sent, [96, 192, 288, 307]);
    assert!(link.writes.borrow().iter().all(|m| m.len() <= BEGIN_LEN));

    start.max_data = (CONFIRM_LEN - DATA_HEADER_LEN) as u8;
    let mut link = Link::new([start, start], [Ok(()), Ok(())]);
    link.max_write = CONFIRM_LEN;
    block_on(confirm(
        &link,
        &image,
        |_| ready(()),
        |_| Ok([2; SIGNATURE_LEN]),
    ))
    .unwrap();
    assert_eq!(link.writes.borrow()[1].len(), CONFIRM_LEN);
}
