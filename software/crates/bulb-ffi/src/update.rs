//! A single suspended sender. Only the completion of its outstanding action can
//! make progress, so no executor or callback into Swift is needed.
use super::ffi_guard_ptr;
use bulb_core::update::{UpdateError, UpdatePhase, BEGIN_LEN, DATA_HEADER_LEN, MAX_UPDATE_LEN};
use bulb_update::{
    confirm_in_slot,
    owner::{OwnerFile, OwnerSigner},
    read_status, send_with_status, Error, FirmwareImage, UpdateTransport, CONFIRM_TIMEOUT,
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
type UpdateFuture = Pin<Box<dyn Future<Output = Result<(), Failure>> + Send>>;

/// Consecutive transport-level failures (such as a link that keeps negotiating too
/// small an MTU) before stopping confirmation retries and surfacing the real error.
const MAX_CONFIRM_TRANSPORT_FAILURES: u32 = 2;

#[derive(Default)]
struct Port {
    action: Option<Value>,
    reply: Option<Result<Vec<u8>, Failure>>,
    sent: usize,
    total: usize,
    trial: bool,
    limit: usize,
}

#[derive(Clone)]
struct Link {
    port: Arc<Mutex<Port>>,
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
        self.port.lock().unwrap().limit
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

/// Strictly parse `x.y.z` (with optional `-prerelease` / `+build` suffix) into
/// numeric `u8` components, matching `bulb-cli`.
fn parse_version(version: &str) -> Option<[u8; 3]> {
    let core = version.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|part| {
        (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            .then(|| part.parse().ok())
            .flatten()
    });
    let version = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(version)
}

async fn run(
    link: Link,
    input: Result<(FirmwareImage, [u8; 3], OwnerSigner), Failure>,
) -> Result<(), Failure> {
    let (image, target, signer) = input?;
    if link.write_limit() < BEGIN_LEN {
        return Err(Error::Transport(
            "this connection's packets are too small for an update".into(),
        ));
    }
    let status = read_status(&link).await?;
    if !status.claimed {
        return Err(Error::Update(UpdateError::Unclaimed));
    }
    if status.phase != UpdatePhase::Idle {
        return Err(Error::Update(UpdateError::Busy));
    }
    if status.slot > 1 {
        return Err(Error::Command("Unsupported firmware slot. Use USB.".into()));
    }
    let step = usize::from(status.max_data).min(
        link.write_limit()
            .min(MAX_UPDATE_LEN)
            .saturating_sub(DATA_HEADER_LEN),
    ) & !3;
    if step + DATA_HEADER_LEN < BEGIN_LEN {
        return Err(Error::Transport(
            "this connection's packets are too small for an update".into(),
        ));
    }
    let [a, b, c] = status.fw_version;
    let total = image.bytes().len();
    link.port.lock().unwrap().total = total;
    link.ask(json!({
        "kind": "review",
        "current": format!("{a}.{b}.{c}"),
        "version": image.version(),
        "total": total,
        "downgrade": target < status.fw_version,
    }))
    .await?;
    send_with_status(
        &link,
        &image,
        |challenge, bytes| {
            if challenge.phase != status.phase
                || challenge.slot != status.slot
                || challenge.fw_version != status.fw_version
            {
                return Err(Error::Command(
                    "Firmware status changed. Review the update again.".into(),
                ));
            }
            Ok(signer.sign(bytes))
        },
        |n| link.port.lock().unwrap().sent = n,
    )
    .await?;
    link.port.lock().unwrap().trial = true;
    let mut last_error: Option<String> = None;
    let mut transport_failures: u32 = 0;
    loop {
        let mut action = json!({
            "kind": "reconnect",
            "milliseconds": CONFIRM_TIMEOUT.as_millis(),
        });
        if let Some(message) = last_error.take() {
            action["message"] = json!(message);
        }
        let reply = link.ask(action).await?;
        if let Ok(bytes) = <[u8; 4]>::try_from(reply.as_slice()) {
            let new_limit = u32::from_le_bytes(bytes) as usize;
            if new_limit > 0 {
                link.port.lock().unwrap().limit = new_limit;
            }
        }
        // Read status even on a small link. Only a live trial requires
        // another write, and the sender checks the limit before signing.
        let link_ref = &link;
        let result = confirm_in_slot(
            &link,
            &image,
            1 - status.slot,
            |duration| async move {
                let _ = link_ref
                    .ask(json!({"kind":"delay","milliseconds":duration.as_millis()}))
                    .await;
            },
            |bytes| Ok(signer.sign(bytes)),
        )
        .await;
        match result {
            Ok(()) => return Ok(()),
            Err(Error::Adapter(msg)) => {
                transport_failures = 0;
                last_error = Some(msg.to_string());
                continue;
            }
            Err(Error::Transport(msg)) => {
                transport_failures += 1;
                if transport_failures >= MAX_CONFIRM_TRANSPORT_FAILURES {
                    return Err(Error::Transport(msg));
                }
                last_error = Some(msg);
                continue;
            }
            Err(other) => return Err(other),
        }
    }
}

pub struct BulbUpdate {
    port: Arc<Mutex<Port>>,
    task: Option<UpdateFuture>,
    done: Option<Value>,
    started: bool,
}

impl BulbUpdate {
    fn new(image: &[u8], key: &[u8], password: &[u8], limit: usize) -> Self {
        let input = (|| {
            let image = FirmwareImage::parse(image.to_vec()).map_err(Error::Command)?;
            let target = parse_version(image.version())
                .ok_or_else(|| Error::Command("Invalid firmware version in app.bin".into()))?;
            let password = std::str::from_utf8(password)
                .map_err(|_| Error::Adapter("Invalid password encoding"))?;
            let signer = OwnerFile::parse(key)
                .and_then(|file| file.unlock(password))
                .map_err(|e| Error::Command(e.to_string()))?;
            Ok((image, target, signer))
        })();
        let port = Arc::new(Mutex::new(Port {
            limit,
            ..Port::default()
        }));
        let link = Link { port: port.clone() };
        Self {
            port,
            task: Some(Box::pin(run(link, input))),
            done: None,
            started: false,
        }
    }

    fn step(&mut self, success: bool, data: &[u8]) -> Value {
        if let Some(done) = &self.done {
            return done.clone();
        }
        if self.started {
            self.port.lock().unwrap().reply = Some(if success {
                Ok(data.to_vec())
            } else {
                Err(Error::Adapter("Bluetooth update request failed"))
            });
        }
        self.started = true;
        let Some(task) = self.task.as_mut() else {
            return json!({"kind":"failed","message":"Firmware sender stopped.","uncertain":false});
        };
        match task.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(Ok(())) => {
                let value = json!({"kind":"confirmed"});
                self.task = None;
                self.done = Some(value.clone());
                value
            }
            Poll::Ready(Err(error)) => {
                let port = self.port.lock().unwrap();
                let uncertain = if port.trial {
                    !matches!(error, Error::Command(_))
                } else {
                    port.total > 0
                        && port.sent == port.total
                        && matches!(error, Error::Adapter(_) | Error::Transport(_))
                };
                drop(port);
                let value = json!({
                    "kind": "failed",
                    "message": error.to_string(),
                    "uncertain": uncertain,
                });
                self.task = None;
                self.done = Some(value.clone());
                value
            }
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
    use crate::bulb_string_free;
    use bulb_core::update::{UpdateOutcome, UpdatePhase, UpdateRequest, UpdateStatus, NONCE_LEN};
    use sha2::{Digest, Sha256};
    use ssh_key::{private::Ed25519Keypair, Cipher, Kdf, LineEnding, PrivateKey};
    use std::ffi::CStr;

    fn image_with_version(version: &str) -> Vec<u8> {
        let mut bytes = vec![0; 275];
        bytes[0] = 0xe9;
        bytes[12] = 5;
        bytes[48..48 + version.len()].copy_from_slice(version.as_bytes());
        bytes[80..95].copy_from_slice(b"bulb-fw-esp32c3");
        bytes.extend_from_slice(&Sha256::digest(&bytes));
        bytes
    }

    fn image() -> Vec<u8> {
        image_with_version("1.2.3")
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

    fn idle_status(bytes: &[u8]) -> UpdateStatus {
        UpdateStatus {
            phase: UpdatePhase::Idle,
            claimed: true,
            error: None,
            outcome: UpdateOutcome::None,
            received: 0,
            max_data: 240,
            slot: 1,
            fw_version: [1, 0, 0],
            nonce: [7; NONCE_LEN],
            image_id: FirmwareImage::parse(bytes.to_vec()).unwrap().info().id(),
        }
    }

    fn drive_to_reconnect(session: &mut BulbUpdate, status: &UpdateStatus) -> Value {
        assert_eq!(session.step(true, &[])["kind"], "read");
        let review = session.step(true, &status.encode());
        assert_eq!(review["kind"], "review");
        let mut next = session.step(true, &[]);
        while next["kind"] != "reconnect" {
            next = if next["kind"] == "read" {
                session.step(true, &status.encode())
            } else {
                assert_eq!(next["kind"], "write");
                session.step(true, &[])
            };
        }
        next
    }

    fn after_trial_read(session: &mut BulbUpdate, trial: &UpdateStatus) -> Value {
        let action = session.step(true, &trial.encode());
        if action["kind"] == "delay" {
            session.step(true, &[])
        } else {
            action
        }
    }

    unsafe fn step_c(session: *mut BulbUpdate, success: bool, data: &[u8]) -> Value {
        let ptr = unsafe { bulb_update_step(session, success, data.as_ptr(), data.len()) };
        assert!(!ptr.is_null());
        let json = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
        unsafe { bulb_string_free(ptr) };
        serde_json::from_str(&json).unwrap()
    }

    #[test]
    fn invalid_credentials_never_issue_io() {
        for (encrypted, password) in [(false, "fixture"), (true, "wrong")] {
            let mut session = BulbUpdate::new(&image(), &key(encrypted), password.as_bytes(), 128);
            let result = session.step(true, &[]);
            assert_eq!(result["kind"], "failed");
            assert_eq!(result["uncertain"], false);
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
            let mut status = idle_status(&bytes);
            let mut session = BulbUpdate::new(&bytes, &key(true), b"fixture", 128);
            assert_eq!(session.step(true, &[])["kind"], "read");
            let review = session.step(true, &status.encode());
            assert_eq!(review["current"], "1.0.0");
            assert_eq!(review["version"], "1.2.3");
            assert_eq!(review["downgrade"], false);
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
            status.slot ^= 1;
            if !matching {
                status.image_id[0] ^= 1;
            }
            let action = after_trial_read(&mut session, &status);
            if !matching {
                assert_eq!(action["kind"], "failed");
                assert_eq!(action["uncertain"], false);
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

    #[test]
    fn parses_numeric_versions_strictly_like_cli() {
        assert_eq!(parse_version("0.2.0"), Some([0, 2, 0]));
        assert_eq!(parse_version("0.2.0-rc.1"), Some([0, 2, 0]));
        assert_eq!(parse_version("1.3.4+build.9"), Some([1, 3, 4]));
        assert_eq!(parse_version("1.3.4-beta.2+abc"), Some([1, 3, 4]));
        assert_eq!(parse_version("0.2"), None);
        assert_eq!(parse_version("1.2.3.4"), None);
        assert_eq!(parse_version("v0.9.0"), None);
        assert_eq!(parse_version("1.256.0"), None);
        assert_eq!(parse_version("+1.2.3"), None);
    }

    #[test]
    fn review_compares_numeric_version_components() {
        for (current, version, downgrade) in [
            ([1, 10, 0], "1.2.0", true),
            ([1, 2, 0], "1.10.0", false),
            ([1, 2, 1], "1.2.0-rc.1", true),
            ([1, 2, 0], "1.2.0-rc.1", false),
        ] {
            let bytes = image_with_version(version);
            let mut status = idle_status(&bytes);
            status.fw_version = current;
            let mut session = BulbUpdate::new(&bytes, &key(true), b"fixture", 128);
            assert_eq!(session.step(true, &[])["kind"], "read");
            let review = session.step(true, &status.encode());
            assert_eq!(review["kind"], "review");
            let [a, b, c] = current;
            assert_eq!(review["current"], format!("{a}.{b}.{c}"));
            assert_eq!(review["version"], version);
            assert_eq!(review["downgrade"], downgrade);
        }
    }

    #[test]
    fn invalid_target_version_fails_before_io() {
        let mut session =
            BulbUpdate::new(&image_with_version("v0.9.0"), &key(true), b"fixture", 128);
        let result = session.step(true, &[]);
        assert_eq!(result["kind"], "failed");
        assert_eq!(result["uncertain"], false);
        assert!(result["message"]
            .as_str()
            .unwrap()
            .contains("firmware version"));
    }

    #[test]
    fn changed_challenge_after_approval_never_sends_begin() {
        let bytes = image();
        let status = idle_status(&bytes);
        for challenge in [
            UpdateStatus { slot: 0, ..status },
            UpdateStatus {
                fw_version: [1, 2, 4],
                ..status
            },
            UpdateStatus {
                phase: UpdatePhase::Receiving,
                ..status
            },
        ] {
            let mut session = BulbUpdate::new(&bytes, &key(true), b"fixture", 128);
            assert_eq!(session.step(true, &[])["kind"], "read");
            assert_eq!(session.step(true, &status.encode())["kind"], "review");
            let raw = packet(&session.step(true, &[]));
            assert!(matches!(
                UpdateRequest::decode(&raw),
                Some(UpdateRequest::Challenge)
            ));
            assert_eq!(session.step(true, &[])["kind"], "read");
            let result = session.step(true, &challenge.encode());
            assert_eq!(result["kind"], "failed");
            assert_eq!(result["uncertain"], false);
            assert!(result["message"].as_str().unwrap().contains("changed"));
        }
    }

    #[test]
    fn rejects_small_mtu_and_unclaimed_before_review() {
        let bytes = image();
        for limit in [20, BEGIN_LEN - 1] {
            let mut session = BulbUpdate::new(&bytes, &key(true), b"fixture", limit);
            let result = session.step(true, &[]);
            assert_eq!(result["kind"], "failed");
            assert_eq!(result["uncertain"], false);
            assert!(result["message"].as_str().unwrap().contains("too small"));
        }

        let mut small_peer = idle_status(&bytes);
        small_peer.max_data = 20;
        let mut session = BulbUpdate::new(&bytes, &key(true), b"fixture", 128);
        assert_eq!(session.step(true, &[])["kind"], "read");
        let result = session.step(true, &small_peer.encode());
        assert_eq!(result["kind"], "failed");
        assert_eq!(result["uncertain"], false);
        assert!(result["message"].as_str().unwrap().contains("too small"));

        let mut unclaimed = idle_status(&bytes);
        unclaimed.claimed = false;
        let mut session = BulbUpdate::new(&bytes, &key(true), b"fixture", 128);
        assert_eq!(session.step(true, &[])["kind"], "read");
        let result = session.step(true, &unclaimed.encode());
        assert_eq!(result["kind"], "failed");
        assert_eq!(result["uncertain"], false);
        assert!(result["message"].as_str().unwrap().contains("Claim"));
    }

    #[test]
    fn rejects_in_progress_updates_and_unknown_slots_before_review() {
        let bytes = image();
        let owner = key(true);
        for (phase, slot) in [
            (UpdatePhase::Trial, 1),
            (UpdatePhase::Restarting, 0),
            (UpdatePhase::Receiving, 1),
            (UpdatePhase::Idle, 2),
        ] {
            let status = UpdateStatus {
                phase,
                slot,
                ..idle_status(&bytes)
            };
            let mut session = BulbUpdate::new(&bytes, &owner, b"fixture", 128);
            assert_eq!(session.step(true, &[])["kind"], "read");
            let result = session.step(true, &status.encode());
            assert_eq!(result["kind"], "failed", "{phase:?} in slot {slot}");
            assert_eq!(result["uncertain"], false);
        }
    }

    #[test]
    fn an_old_copy_of_the_same_image_cannot_confirm_a_reinstall() {
        let bytes = image();
        let owner = key(true);
        for slot in [0, 1] {
            let old = UpdateStatus {
                slot,
                outcome: UpdateOutcome::Kept,
                ..idle_status(&bytes)
            };
            for phase in [UpdatePhase::Idle, UpdatePhase::Trial] {
                let mut session = BulbUpdate::new(&bytes, &owner, b"fixture", 182);
                drive_to_reconnect(&mut session, &old);
                assert_eq!(session.step(true, &[])["kind"], "read");
                let result = session.step(true, &UpdateStatus { phase, ..old }.encode());
                assert_eq!(result["kind"], "failed");
                assert_eq!(result["uncertain"], false);
                assert!(result["message"].as_str().unwrap().contains("slot"));
            }
        }
    }

    #[test]
    fn small_writes_do_not_hide_a_definitive_rollback_or_a_kept_image() {
        let bytes = image();
        let status = idle_status(&bytes);
        let owner = key(true);
        for outcome in [UpdateOutcome::RolledBack, UpdateOutcome::Kept] {
            let mut session = BulbUpdate::new(&bytes, &owner, b"fixture", 182);
            drive_to_reconnect(&mut session, &status);
            assert_eq!(session.step(true, &20u32.to_le_bytes())["kind"], "read");
            let reply = UpdateStatus {
                slot: if outcome == UpdateOutcome::Kept {
                    1 - status.slot
                } else {
                    status.slot
                },
                outcome,
                ..status
            };
            let result = session.step(true, &reply.encode());
            if outcome == UpdateOutcome::Kept {
                assert_eq!(result["kind"], "confirmed");
            } else {
                assert_eq!(result["kind"], "failed");
                assert_eq!(result["uncertain"], false);
                assert!(result["message"].as_str().unwrap().contains("previous one"));
            }
        }
    }

    #[test]
    fn post_reconnect_small_mtu_surfaces_error_or_recovers_on_retry() {
        let bytes = image();
        let status = idle_status(&bytes);

        let trial = UpdateStatus {
            phase: UpdatePhase::Trial,
            slot: 1 - status.slot,
            ..status
        };

        // Persistent small MTU after reboot fails cleanly after one retry.
        let mut session = BulbUpdate::new(&bytes, &key(true), b"fixture", 182);
        drive_to_reconnect(&mut session, &status);
        assert_eq!(session.step(true, &20u32.to_le_bytes())["kind"], "read");
        let first = session.step(true, &trial.encode());
        assert_eq!(first["kind"], "reconnect");
        assert!(first["message"].as_str().unwrap().contains("too small"));
        assert_eq!(session.step(true, &20u32.to_le_bytes())["kind"], "read");
        let second = session.step(true, &trial.encode());
        assert_eq!(second["kind"], "failed");
        assert_eq!(second["uncertain"], true);
        assert!(second["message"].as_str().unwrap().contains("too small"));

        // Transient small MTU on first reconnect recovers when second reconnect negotiates larger MTU.
        let mut session = BulbUpdate::new(&bytes, &key(true), b"fixture", 182);
        drive_to_reconnect(&mut session, &status);
        assert_eq!(session.step(true, &20u32.to_le_bytes())["kind"], "read");
        let retry = session.step(true, &trial.encode());
        assert_eq!(retry["kind"], "reconnect");
        let read = session.step(true, &182u32.to_le_bytes());
        assert_eq!(read["kind"], "read");
        assert_eq!(after_trial_read(&mut session, &trial)["kind"], "write");
        assert_eq!(session.step(true, &[])["kind"], "read");
        assert_eq!(session.step(true, &trial.encode())["kind"], "write");
        assert_eq!(session.step(true, &[])["kind"], "confirmed");
    }

    #[test]
    fn distinguishes_definitive_rollback_from_uncertain_refusal_and_install_errors() {
        let bytes = image();
        let status = idle_status(&bytes);

        // Definitive rollback reported by bulb: uncertain == false.
        let mut session = BulbUpdate::new(&bytes, &key(true), b"fixture", 128);
        drive_to_reconnect(&mut session, &status);
        assert_eq!(session.step(true, &[])["kind"], "read");
        let mut rolled_back = status;
        rolled_back.phase = UpdatePhase::Idle;
        rolled_back.outcome = UpdateOutcome::RolledBack;
        let failed = session.step(true, &rolled_back.encode());
        assert_eq!(failed["kind"], "failed");
        assert_eq!(failed["uncertain"], false);

        // Unconfirmed trial refusal (BadSignature on Confirm): uncertain == true.
        let mut session = BulbUpdate::new(&bytes, &key(true), b"fixture", 128);
        drive_to_reconnect(&mut session, &status);
        assert_eq!(session.step(true, &[])["kind"], "read");
        let mut trial = status;
        trial.phase = UpdatePhase::Trial;
        trial.slot ^= 1;
        assert_eq!(after_trial_read(&mut session, &trial)["kind"], "write"); // Challenge
        assert_eq!(session.step(true, &[])["kind"], "read");
        assert_eq!(session.step(true, &trial.encode())["kind"], "write"); // Confirm
        assert_eq!(session.step(false, &[])["kind"], "read");
        let mut bad_sig = trial;
        bad_sig.error = Some(UpdateError::BadSignature);
        let failed = session.step(true, &bad_sig.encode());
        assert_eq!(failed["kind"], "failed");
        assert_eq!(failed["uncertain"], true);

        // Explicit Install refusal (Corrupt): uncertain == false.
        let mut session = BulbUpdate::new(&bytes, &key(true), b"fixture", 128);
        assert_eq!(session.step(true, &[])["kind"], "read");
        assert_eq!(session.step(true, &status.encode())["kind"], "review");
        let mut next = session.step(true, &[]);
        loop {
            if next["kind"] == "write" {
                let raw = packet(&next);
                if matches!(UpdateRequest::decode(&raw), Some(UpdateRequest::Install)) {
                    assert_eq!(session.step(false, &[])["kind"], "read");
                    let mut corrupt = status;
                    corrupt.error = Some(UpdateError::Corrupt);
                    let failed = session.step(true, &corrupt.encode());
                    assert_eq!(failed["kind"], "failed");
                    assert_eq!(failed["uncertain"], false);
                    break;
                }
                next = session.step(true, &[]);
            } else {
                next = session.step(true, &status.encode());
            }
        }

        // Adapter drop on Install (no refusal read): uncertain == true.
        let mut session = BulbUpdate::new(&bytes, &key(true), b"fixture", 128);
        assert_eq!(session.step(true, &[])["kind"], "read");
        assert_eq!(session.step(true, &status.encode())["kind"], "review");
        let mut next = session.step(true, &[]);
        loop {
            if next["kind"] == "write" {
                let raw = packet(&next);
                if matches!(UpdateRequest::decode(&raw), Some(UpdateRequest::Install)) {
                    assert_eq!(session.step(false, &[])["kind"], "read");
                    let failed = session.step(false, &[]);
                    assert_eq!(failed["kind"], "failed");
                    assert_eq!(failed["uncertain"], true);
                    break;
                }
                next = session.step(true, &[]);
            } else {
                next = session.step(true, &status.encode());
            }
        }
    }

    #[test]
    fn c_abi_guards_busy_delay_and_post_completion_step() {
        let bytes = image();
        let owner = key(true);
        let password = b"fixture";
        let status = idle_status(&bytes);

        unsafe {
            // NULL and overflow length guards on start.
            assert!(bulb_update_start(
                ptr::null(),
                bytes.len(),
                owner.as_ptr(),
                owner.len(),
                password.as_ptr(),
                password.len(),
                128
            )
            .is_null());
            assert!(bulb_update_start(
                bytes.as_ptr(),
                bytes.len(),
                ptr::null(),
                owner.len(),
                password.as_ptr(),
                password.len(),
                128
            )
            .is_null());
            assert!(bulb_update_start(
                bytes.as_ptr(),
                bytes.len(),
                owner.as_ptr(),
                owner.len(),
                ptr::null(),
                password.len(),
                128
            )
            .is_null());
            assert!(bulb_update_start(
                bytes.as_ptr(),
                isize::MAX as usize + 1,
                owner.as_ptr(),
                owner.len(),
                password.as_ptr(),
                password.len(),
                128
            )
            .is_null());
            assert!(bulb_update_step(ptr::null_mut(), true, ptr::null(), 0).is_null());
            bulb_update_free(ptr::null_mut());

            // Non-UTF-8 password returns failed without panicking and survives repeated step.
            let bad_utf8 = [0xffu8, 0xfe];
            let bad_session = bulb_update_start(
                bytes.as_ptr(),
                bytes.len(),
                owner.as_ptr(),
                owner.len(),
                bad_utf8.as_ptr(),
                bad_utf8.len(),
                128,
            );
            assert!(!bad_session.is_null());
            assert!(bulb_update_step(bad_session, true, ptr::null(), 1).is_null());
            assert!(
                bulb_update_step(bad_session, true, bytes.as_ptr(), isize::MAX as usize + 1)
                    .is_null()
            );
            let failed = step_c(bad_session, true, &[]);
            assert_eq!(failed["kind"], "failed");
            assert_eq!(failed["uncertain"], false);
            assert_eq!(step_c(bad_session, true, &[]), failed);
            bulb_update_free(bad_session);

            // Full C-ABI flow with Busy -> delay -> confirmed -> repeated step safety.
            let session = bulb_update_start(
                bytes.as_ptr(),
                bytes.len(),
                owner.as_ptr(),
                owner.len(),
                password.as_ptr(),
                password.len(),
                128,
            );
            assert!(!session.is_null());
            assert_eq!(step_c(session, true, &[])["kind"], "read");
            assert_eq!(step_c(session, true, &status.encode())["kind"], "review");
            let mut next = step_c(session, true, &[]);
            while next["kind"] != "reconnect" {
                next = if next["kind"] == "read" {
                    step_c(session, true, &status.encode())
                } else {
                    step_c(session, true, &[])
                };
            }
            assert_eq!(step_c(session, true, &128u32.to_le_bytes())["kind"], "read");
            let mut trial = status;
            trial.phase = UpdatePhase::Trial;
            trial.slot ^= 1;
            let mut action = step_c(session, true, &trial.encode());
            if action["kind"] == "delay" {
                action = step_c(session, true, &[]);
            }
            assert_eq!(action["kind"], "write"); // Challenge
            assert_eq!(step_c(session, true, &[])["kind"], "read");
            assert_eq!(step_c(session, true, &trial.encode())["kind"], "write"); // Confirm
            assert_eq!(step_c(session, false, &[])["kind"], "read");
            let mut busy = trial;
            busy.error = Some(UpdateError::Busy);
            let delay = step_c(session, true, &busy.encode());
            assert_eq!(delay["kind"], "delay");
            assert_eq!(delay["milliseconds"], 500);
            assert_eq!(step_c(session, true, &[])["kind"], "read");
            assert_eq!(step_c(session, true, &trial.encode())["kind"], "write"); // Confirm retry
            let confirmed = step_c(session, true, &[]);
            assert_eq!(confirmed["kind"], "confirmed");
            // Calling step again after confirmation returns confirmed without panicking.
            assert_eq!(step_c(session, true, &[]), confirmed);
            bulb_update_free(session);
        }
    }
}
