use std::{cell::RefCell, collections::VecDeque, future::ready};

use bulb_core::update::*;
use bulb_update::{confirm, send, Error, FirmwareImage, UpdateTransport};
use futures::executor::block_on;
use sha2::{Digest, Sha256};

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
    writes: RefCell<Vec<Vec<u8>>>,
}

impl Link {
    fn new(
        reads: impl Into<VecDeque<UpdateStatus>>,
        replies: impl Into<VecDeque<Result<(), Error<&'static str>>>>,
    ) -> Self {
        Self {
            reads: reads.into().into(),
            replies: replies.into().into(),
            writes: RefCell::default(),
        }
    }
}

impl UpdateTransport for Link {
    type Error = &'static str;

    async fn read_update(&self) -> Result<Vec<u8>, Error<Self::Error>> {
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
        [start, ack, ack],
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
    assert_eq!(waits, [std::time::Duration::from_millis(500); 2]);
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
