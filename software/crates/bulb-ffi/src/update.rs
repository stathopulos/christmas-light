//! A single suspended sender. Only the completion of its outstanding action can
//! make progress, so no executor or callback into Swift is needed.
use super::ffi_guard_ptr;
use bulb_update::{
    confirm,
    owner::{OwnerFile, OwnerSigner},
    read_status, send, Error, FirmwareImage, UpdateTransport, CONFIRM_TIMEOUT,
};
use serde_json::{json, Value};
use std::{
    ffi::{c_char, CString},
    future::{poll_fn, Future},
    pin::Pin,
    ptr, slice,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};

type Failure = Error<&'static str>;
#[derive(Default)]
struct Port {
    action: Option<Value>,
    reply: Option<Result<Vec<u8>, Failure>>,
    sent: usize,
}

#[derive(Clone)]
struct Link {
    port: Arc<Mutex<Port>>,
    limit: usize,
}

impl Link {
    async fn ask(&self, action: Value) -> Result<Vec<u8>, Failure> {
        self.port.lock().unwrap().action = Some(action);
        poll_fn(|_| match self.port.lock().unwrap().reply.take() {
            Some(reply) => Poll::Ready(reply),
            None => Poll::Pending,
        })
        .await
    }
}

impl UpdateTransport for Link {
    type Error = &'static str;
    fn write_limit(&self) -> usize {
        self.limit
    }
    async fn read_update(&self) -> Result<Vec<u8>, Failure> {
        self.ask(json!({"kind":"read"})).await
    }
    async fn write_update(&self, message: &[u8]) -> Result<(), Failure> {
        self.ask(json!({"kind":"write","bytes":message}))
            .await
            .map(drop)
    }
}

async fn run(
    link: Link,
    input: Result<(FirmwareImage, OwnerSigner), Failure>,
) -> Result<(), Failure> {
    let (image, signer) = input?;
    let [a, b, c] = read_status(&link).await?.fw_version;
    link.ask(json!({"kind":"review","current":format!("{a}.{b}.{c}"),"version":image.version(),"total":image.bytes().len()})).await?;
    send(
        &link,
        &image,
        |bytes| Ok(signer.sign(bytes)),
        |n| link.port.lock().unwrap().sent = n,
    )
    .await?;
    loop {
        link.ask(json!({"kind":"reconnect","milliseconds":CONFIRM_TIMEOUT.as_millis()}))
            .await?;
        let link_ref = &link;
        let result = confirm(
            &link,
            &image,
            |duration| async move {
                let _ = link_ref
                    .ask(json!({"kind":"delay","milliseconds":duration.as_millis()}))
                    .await;
            },
            |bytes| Ok(signer.sign(bytes)),
        )
        .await;
        match result {
            Err(Error::Adapter(_) | Error::Transport(_)) => continue,
            other => return other,
        }
    }
}

pub struct BulbUpdate {
    port: Arc<Mutex<Port>>,
    task: Pin<Box<dyn Future<Output = Result<(), Failure>> + Send>>,
    started: bool,
}

impl BulbUpdate {
    fn new(image: &[u8], key: &[u8], password: &[u8], limit: usize) -> Self {
        let input = (|| {
            let image = FirmwareImage::parse(image.to_vec()).map_err(Error::Command)?;
            let password = std::str::from_utf8(password)
                .map_err(|_| Error::Adapter("Invalid password encoding"))?;
            let signer = OwnerFile::parse(key)
                .and_then(|file| file.unlock(password))
                .map_err(|e| Error::Command(e.to_string()))?;
            Ok((image, signer))
        })();
        let link = Link {
            port: Default::default(),
            limit,
        };
        Self {
            port: link.port.clone(),
            task: Box::pin(run(link, input)),
            started: false,
        }
    }

    fn step(&mut self, success: bool, data: &[u8]) -> Value {
        if self.started {
            self.port.lock().unwrap().reply = Some(if success {
                Ok(data.to_vec())
            } else {
                Err(Error::Adapter("Bluetooth update request failed"))
            });
        }
        self.started = true;
        match self
            .task
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(Ok(())) => json!({"kind":"confirmed"}),
            Poll::Ready(Err(error)) => json!({"kind":"failed","message":error.to_string()}),
            Poll::Pending => {
                let mut port = self.port.lock().unwrap();
                let mut action = port.action.take().unwrap();
                action["sent"] = json!(port.sent);
                action
            }
        }
    }
}

/// # Safety
/// Non-null inputs must be readable for their respective lengths.
#[no_mangle]
pub unsafe extern "C" fn bulb_update_start(
    image: *const u8,
    n: usize,
    key: *const u8,
    k: usize,
    password: *const u8,
    p: usize,
    limit: usize,
) -> *mut BulbUpdate {
    ffi_guard_ptr(|| {
        if image.is_null()
            || key.is_null()
            || password.is_null()
            || [n, k, p].into_iter().any(|i| i > isize::MAX as usize)
        {
            return ptr::null_mut();
        }
        let session = unsafe {
            BulbUpdate::new(
                slice::from_raw_parts(image, n),
                slice::from_raw_parts(key, k),
                slice::from_raw_parts(password, p),
                limit,
            )
        };
        Box::into_raw(Box::new(session))
    })
}

/// # Safety
/// Exclusive live handle, readable data for len bytes when nonempty.
#[no_mangle]
pub unsafe extern "C" fn bulb_update_step(
    session: *mut BulbUpdate,
    success: bool,
    data: *const u8,
    len: usize,
) -> *mut c_char {
    ffi_guard_ptr(|| {
        if session.is_null() || len > isize::MAX as usize || (len != 0 && data.is_null()) {
            return ptr::null_mut();
        }
        let data = if len == 0 {
            &[]
        } else {
            unsafe { slice::from_raw_parts(data, len) }
        };
        let value = unsafe { &mut *session }.step(success, data);
        json_to_c_ptr!(&value)
    })
}

/// # Safety
/// Pass a handle returned by start exactly once, with no concurrent calls.
#[no_mangle]
pub unsafe extern "C" fn bulb_update_free(session: *mut BulbUpdate) {
    if !session.is_null() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            drop(Box::from_raw(session))
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bulb_core::update::{UpdateOutcome, UpdatePhase, UpdateRequest, UpdateStatus, NONCE_LEN};
    use sha2::{Digest, Sha256};
    use ssh_key::{private::Ed25519Keypair, Cipher, Kdf, LineEnding, PrivateKey};

    fn image() -> Vec<u8> {
        let mut bytes = vec![0; 275];
        bytes[0] = 0xe9;
        bytes[12] = 5;
        bytes[48..53].copy_from_slice(b"1.2.3");
        bytes[80..95].copy_from_slice(b"bulb-fw-esp32c3");
        bytes.extend_from_slice(&Sha256::digest(&bytes));
        bytes
    }

    fn key(encrypt: bool) -> Vec<u8> {
        let mut key = PrivateKey::new(Ed25519Keypair::from_seed(&[9; 32]).into(), "test").unwrap();
        if encrypt {
            key = key
                .encrypt_with(
                    Cipher::Aes256Ctr,
                    Kdf::Bcrypt {
                        salt: vec![1; 16],
                        rounds: 1,
                    },
                    42,
                    "fixture",
                )
                .unwrap();
        }
        key.to_openssh(LineEnding::LF).unwrap().as_bytes().to_vec()
    }

    #[test]
    fn invalid_credentials_never_issue_io() {
        for (encrypted, password) in [(false, "fixture"), (true, "wrong")] {
            let mut session = BulbUpdate::new(&image(), &key(encrypted), password.as_bytes(), 128);
            let result = session.step(true, &[]);
            assert_eq!(result["kind"], "failed");
            assert!(!result.to_string().contains("OPENSSH"));
            assert!(!result.to_string().contains("fixture"));
        }
    }

    fn packet(action: &Value) -> Vec<u8> {
        assert_eq!(action["kind"], "write");
        serde_json::from_value(action["bytes"].clone()).unwrap()
    }

    #[test]
    fn install_requires_reconnection_and_matching_trial() {
        for matching in [true, false] {
            let bytes = image();
            let mut status = UpdateStatus {
                phase: UpdatePhase::Idle,
                claimed: true,
                error: None,
                outcome: UpdateOutcome::None,
                received: 0,
                max_data: 240,
                slot: 1,
                fw_version: [1, 0, 0],
                nonce: [7; NONCE_LEN],
                image_id: FirmwareImage::parse(bytes.clone()).unwrap().info().id(),
            };
            let mut session = BulbUpdate::new(&bytes, &key(true), b"fixture", 128);
            assert_eq!(session.step(true, &[])["kind"], "read");
            let review = session.step(true, &status.encode());
            assert_eq!(review["current"], "1.0.0");
            assert_eq!(review["version"], "1.2.3");
            let mut next = session.step(true, &[]);
            let mut sent = Vec::new();
            while next["kind"] != "reconnect" {
                next = if next["kind"] == "read" {
                    session.step(true, &status.encode())
                } else {
                    let raw = packet(&next);
                    assert!(raw.len() <= 128);
                    if let UpdateRequest::Data { bytes, .. } = UpdateRequest::decode(&raw).unwrap()
                    {
                        sent.extend_from_slice(bytes);
                    }
                    session.step(true, &[])
                };
            }
            assert_eq!(sent, bytes);
            assert_eq!(next["sent"], bytes.len());
            assert_eq!(session.step(true, &[])["kind"], "read");
            assert_eq!(session.step(false, &[])["kind"], "reconnect");
            assert_eq!(session.step(true, &[])["kind"], "read");
            status.phase = UpdatePhase::Trial;
            if !matching {
                status.image_id[0] ^= 1;
            }
            let action = session.step(true, &status.encode());
            if !matching {
                assert_eq!(action["kind"], "failed");
                continue;
            }
            assert_eq!(action["kind"], "write");
            assert_eq!(session.step(true, &[])["kind"], "read");
            let raw = packet(&session.step(true, &status.encode()));
            assert!(matches!(
                UpdateRequest::decode(&raw),
                Some(UpdateRequest::Confirm { .. })
            ));
            assert_eq!(session.step(true, &[])["kind"], "confirmed");
        }
    }
}
