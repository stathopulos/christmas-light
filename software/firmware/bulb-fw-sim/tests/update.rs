//! Firmware updates on the simulated board, through the code that `bulb update` uses.

use std::sync::Mutex;

use async_trait::async_trait;
use bulb_client::update::{confirm, read_status, send};
use bulb_client::{BulbError, FirmwareImage, UpdateTransport};
use bulb_core::update::*;
use bulb_core::Command;
use bulb_fw_core::update::owner::OwnerState;
use bulb_fw_core::update::{IDLE_TIMEOUT_MS, TRIAL_MAX_MS, TRIAL_MIN_MS};
use bulb_fw_core::{ResetReason, UpdateArea, UpdateHal, UpdateLink};
use bulb_fw_sim::{test_image, Tear, VirtualBoard, VirtualUpdateFlash};
use ed25519_dalek::{Signer, SigningKey};

/// A board that a client can reach over Bluetooth. Handling a message takes one loop interval.
struct Bulb(Mutex<Option<VirtualBoard>>);

impl Bulb {
    fn new() -> Self {
        Self(Mutex::new(Some(VirtualBoard::new())))
    }

    fn claimed_by(owner: &SigningKey) -> Self {
        let bulb = Self::new();
        bulb.with(|board| {
            let (ok, reply) = board.console_cmd(&format!("owner claim {}", hex(owner)));
            assert!(ok, "{reply}");
        });
        bulb
    }

    fn with<T>(&self, f: impl FnOnce(&mut VirtualBoard) -> T) -> T {
        f(self.0.lock().unwrap().as_mut().unwrap())
    }

    fn flash<T>(&self, f: impl FnOnce(&mut VirtualUpdateFlash) -> T) -> T {
        self.with(|board| f(&mut board.app.hal_mut().updates))
    }

    fn restart(&self, reason: ResetReason) {
        let mut board = self.0.lock().unwrap();
        *board = board.take().map(|board| board.reboot(reason));
    }

    fn wait(&self, ms: u64) {
        self.with(|board| board.advance(ms, 16));
    }

    fn message(&self, link: UpdateLink, request: UpdateRequest) -> Result<(), UpdateError> {
        let mut raw = [0; MAX_UPDATE_LEN];
        let len = request.encode(&mut raw).unwrap();
        self.with(|board| {
            board.advance(16, 16);
            let now = board.now_ms();
            board.app.handle_update(&raw[..len], link, now)
        })
    }

    fn ble(&self, request: UpdateRequest) -> Result<(), UpdateError> {
        self.message(UpdateLink::Bluetooth, request)
    }

    fn status(&self) -> UpdateStatus {
        self.with(|board| board.app.update_status(MAX_UPDATE_LEN))
    }

    fn running(&self) -> FirmwareImage {
        self.flash(|flash| flash.image(flash.running_slot().into()).unwrap())
    }

    /// Get as far as `Begin` with an image that `key` signs.
    fn offer(&self, info: ImageInfo, key: &SigningKey) -> Result<(), UpdateError> {
        self.ble(UpdateRequest::Challenge)?;
        let signature = sign(key, &info.signed_bytes(&self.status().nonce));
        self.ble(UpdateRequest::Begin {
            image: info,
            signature: &signature,
        })
    }

    /// Returns the status from before.
    async fn send(
        &self,
        image: &FirmwareImage,
        key: &SigningKey,
    ) -> Result<UpdateStatus, BulbError> {
        let before = self.status();
        send(self, image, &before, |bytes| sign(key, bytes), |_| {}).await?;
        self.wait(1_000);
        self.with(|board| assert_eq!(board.app.hal().reboot_count, 1));
        self.restart(ResetReason::Software);
        Ok(before)
    }

    /// Send, restart and confirm.
    async fn update(&self, image: &FirmwareImage, key: &SigningKey) -> Result<(), BulbError> {
        let before = self.send(image, key).await?;
        self.wait(TRIAL_MIN_MS);
        confirm(self, image, &before, |bytes| sign(key, bytes)).await
    }

    fn confirm_signed(&self, key: &SigningKey) -> Result<(), UpdateError> {
        self.ble(UpdateRequest::Challenge)?;
        let status = self.status();
        let signature = sign(key, &confirm_signed_bytes(&status.nonce, &status.image_id));
        self.ble(UpdateRequest::Confirm {
            signature: &signature,
        })
    }
}

#[async_trait]
impl UpdateTransport for Bulb {
    async fn write_update(&self, message: &[u8]) -> Result<(), BulbError> {
        self.with(|board| {
            board.advance(16, 16);
            let now = board.now_ms();
            let link = UpdateLink::Bluetooth;
            board.app.handle_update(message, link, now)
        })
        .map_err(|_| BulbError::Transport("write rejected".into()))
    }

    async fn read_update(&self) -> Result<Vec<u8>, BulbError> {
        Ok(self.status().encode().to_vec())
    }
}

/// Keys for tests only.
fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn sign(key: &SigningKey, bytes: &[u8]) -> [u8; SIGNATURE_LEN] {
    key.sign(bytes).to_bytes()
}

fn hex(key: &SigningKey) -> String {
    bulb_client::encode_hex(key.verifying_key().as_bytes())
}

fn image(fill: u8) -> FirmwareImage {
    FirmwareImage::parse(test_image("0.2.0", fill)).unwrap()
}

fn refused<T: std::fmt::Debug>(result: Result<T, BulbError>) -> UpdateError {
    match result {
        Err(BulbError::Update(reason)) => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn updates_alternate_between_the_slots_and_keep_settings_and_owner() {
    let owner = key(1);
    let bulb = Bulb::claimed_by(&owner);
    let command = Command::SetBrightness { brightness: 77 };
    bulb.with(|board| board.send_ble_command(&command).unwrap());
    for (fill, slot) in [(1, 1), (2, 0), (3, 1)] {
        let image = image(fill);
        bulb.update(&image, &owner).await.unwrap();
        assert_eq!(bulb.running().bytes(), image.bytes());
        // Confirmed, so later restarts keep it.
        bulb.restart(ResetReason::Watchdog);
        assert_eq!(bulb.running().bytes(), image.bytes());
        let status = bulb.status();
        assert_eq!((status.slot, status.claimed), (slot, true));
        assert_eq!(status.outcome, UpdateOutcome::Kept);
        assert_eq!(status.image_id, image.info().id());
        bulb.with(|board| assert_eq!(board.app.state().brightness, 77));
    }
    // The settings partition was not involved.
    bulb.with(|board| assert_eq!(board.app.hal().flash_ref().nor_violations(), 0));
}

#[tokio::test]
async fn only_the_owner_can_update() {
    let (owner, stranger, image) = (key(1), key(2), image(1));
    let bulb = Bulb::new();
    assert_eq!(
        refused(bulb.send(&image, &owner).await),
        UpdateError::Unclaimed
    );
    // The bulb itself refuses too, whatever the client does.
    assert_eq!(
        bulb.offer(image.info(), &owner),
        Err(UpdateError::Unclaimed)
    );

    let bulb = Bulb::claimed_by(&owner);
    assert_eq!(
        refused(bulb.send(&image, &stranger).await),
        UpdateError::BadSignature
    );
    // Nothing was erased for a stranger.
    bulb.flash(|flash| assert_eq!(flash.slot_mut(1)[0], 0xFF));
    bulb.update(&image, &owner).await.unwrap();

    // Damage of any kind leaves a bulb that nobody can update.
    for at in 0..48 {
        let bulb = Bulb::claimed_by(&owner);
        bulb.flash(|flash| flash.raw_mut(UpdateArea::Owner)[at] ^= 0x10);
        bulb.restart(ResetReason::PowerOn);
        bulb.with(|board| assert_eq!(board.app.owner(), OwnerState::Damaged));
        assert_eq!(
            bulb.offer(image.info(), &owner),
            Err(UpdateError::Unclaimed)
        );
    }
}

#[test]
fn a_recorded_update_cannot_be_replayed() {
    let (owner, info) = (key(1), image(1).info());
    let bulb = Bulb::claimed_by(&owner);
    bulb.ble(UpdateRequest::Challenge).unwrap();
    let signature = sign(&owner, &info.signed_bytes(&bulb.status().nonce));
    let begin = UpdateRequest::Begin {
        image: info,
        signature: &signature,
    };
    bulb.ble(begin).unwrap();
    // The nonce is used up, also after a new challenge or a restart.
    assert_eq!(bulb.ble(begin), Err(UpdateError::OutOfOrder));
    bulb.ble(UpdateRequest::Challenge).unwrap();
    assert_eq!(bulb.ble(begin), Err(UpdateError::BadSignature));
    assert_eq!(bulb.ble(begin), Err(UpdateError::OutOfOrder));

    // A signature for one image doesn't cover another.
    bulb.ble(UpdateRequest::Challenge).unwrap();
    let signature = sign(&owner, &info.signed_bytes(&bulb.status().nonce));
    let begin = UpdateRequest::Begin {
        image: image(2).info(),
        signature: &signature,
    };
    assert_eq!(bulb.ble(begin), Err(UpdateError::BadSignature));
}

#[tokio::test]
async fn unsafe_updates_are_refused() {
    let (owner, info) = (key(1), image(1).info());
    let bulb = Bulb::claimed_by(&owner);
    let offer = |info| bulb.offer(info, &owner);

    let slot_len = bulb.flash(|flash| flash.slot_len()) as u32;
    for len in [0, 4, info.len + 1, slot_len + 4, u32::MAX - 3] {
        let info = ImageInfo { len, ..info };
        assert_eq!(offer(info), Err(UpdateError::WrongImage), "{len}");
    }

    // A bootloader without rollback would restart a broken image for ever.
    bulb.flash(|flash| flash.rollback = false);
    assert_eq!(offer(info), Err(UpdateError::Unsupported));
    bulb.flash(|flash| flash.rollback = true);

    // Between the low-battery cutoff and 20%.
    bulb.with(|board| board.app.hal_mut().set_battery_ocv_mv(3_460));
    bulb.restart(ResetReason::PowerOn);
    bulb.wait(1_000);
    bulb.with(|board| {
        let battery = board.app.battery_reading();
        assert!(
            !battery.low_battery_cutoff && (1..20).contains(&battery.battery_pct),
            "{battery:?}"
        );
    });
    assert_eq!(offer(info), Err(UpdateError::LowBattery));
    bulb.with(|board| {
        board.app.hal_mut().usb_vbus_present = true;
        board.app.hal_mut().usb_host_attached = true;
    });
    assert_eq!(offer(info), Ok(()));
    bulb.ble(UpdateRequest::Cancel).unwrap();

    // Firmware for another chip has a valid signature but must not start.
    let mut other = image(1).bytes().to_vec();
    other[12] = 9;
    let info = ImageInfo {
        len: other.len() as u32,
        digest: sha256(&other),
    };
    offer(info).unwrap();
    transfer(&bulb, &other);
    assert_eq!(
        bulb.ble(UpdateRequest::Install),
        Err(UpdateError::WrongImage)
    );
    bulb.restart(ResetReason::PowerOn);
    assert_eq!(bulb.status().slot, 0);
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).into()
}

fn transfer(bulb: &Bulb, bytes: &[u8]) {
    for (i, chunk) in bytes.chunks(236).enumerate() {
        let offset = i as u32 * 236;
        let data = UpdateRequest::Data {
            offset,
            bytes: chunk,
        };
        bulb.ble(data).unwrap();
    }
}

#[tokio::test]
async fn a_damaged_image_never_becomes_startable() {
    let (owner, image) = (key(1), image(1));
    let bulb = Bulb::claimed_by(&owner);
    for at in [0, 100, 300, 5_000, image.bytes().len() - 1] {
        let mut damaged = image.bytes().to_vec();
        damaged[at] ^= 1;
        bulb.offer(image.info(), &owner).unwrap();
        transfer(&bulb, &damaged);
        assert_eq!(bulb.ble(UpdateRequest::Install), Err(UpdateError::Corrupt));
        bulb.flash(|flash| assert_eq!(flash.slot_mut(1)[..256], [0xFF; 256]));
    }
    // Neither does a complete one before `Install`, or part of one.
    bulb.offer(image.info(), &owner).unwrap();
    transfer(&bulb, &image.bytes()[..4_720]);
    assert_eq!(
        bulb.ble(UpdateRequest::Install),
        Err(UpdateError::OutOfOrder)
    );
    bulb.offer(image.info(), &owner).unwrap();
    transfer(&bulb, image.bytes());
    bulb.flash(|flash| assert_eq!(flash.slot_mut(1)[..256], [0xFF; 256]));
}

#[tokio::test]
async fn firmware_that_fails_its_trial_is_replaced_by_the_old_one() {
    let (owner, image) = (key(1), image(1));
    let bulb = Bulb::claimed_by(&owner);
    let old = bulb.running();
    let went_back = || {
        assert_eq!(bulb.running().bytes(), old.bytes());
        let status = bulb.status();
        assert_eq!(status.outcome, UpdateOutcome::RolledBack);
        assert_eq!(status.image_id, image.info().id());
    };

    // It crashes, hangs or loses power.
    for reason in [ResetReason::Watchdog, ResetReason::PowerOn] {
        let before = bulb.send(&image, &owner).await.unwrap();
        assert_eq!(bulb.status().phase, UpdatePhase::Trial);
        bulb.restart(reason);
        went_back();
        assert!(confirm(&bulb, &image, &before, |bytes| sign(&owner, bytes))
            .await
            .is_err());
    }

    // It runs, but the sender never reaches it over Bluetooth.
    bulb.send(&image, &owner).await.unwrap();
    bulb.wait(TRIAL_MAX_MS - 100);
    bulb.with(|board| assert_eq!(board.app.hal().reboot_count, 0));
    bulb.wait(200);
    bulb.with(|board| assert_ne!(board.app.hal().reboot_count, 0));
    bulb.restart(ResetReason::Software);
    went_back();

    // A confirmation before TRIAL_MIN_MS is refused (never latched) even if the client leaves
    // and the bulb stays up past TRIAL_MIN_MS.
    bulb.send(&image, &owner).await.unwrap();
    assert_eq!(bulb.confirm_signed(&owner), Err(UpdateError::Busy));
    bulb.with(|board| board.app.set_ble_connection_state(false, true));
    bulb.wait(TRIAL_MIN_MS + 1_000);
    assert_eq!(bulb.status().phase, UpdatePhase::Trial);
    bulb.restart(ResetReason::Watchdog);
    went_back();

    // A stranger cannot confirm a trial image even after TRIAL_MIN_MS.
    let stranger = key(2);
    bulb.send(&image, &owner).await.unwrap();
    bulb.wait(TRIAL_MIN_MS);
    assert_eq!(
        bulb.confirm_signed(&stranger),
        Err(UpdateError::BadSignature)
    );
    assert_eq!(bulb.status().phase, UpdatePhase::Trial);
    bulb.restart(ResetReason::Watchdog);
    went_back();

    // If the new firmware loses owner storage, both client and bulb refuse to confirm it.
    let before = bulb.send(&image, &owner).await.unwrap();
    bulb.flash(|flash| flash.raw_mut(UpdateArea::Owner)[0] ^= 0x10);
    bulb.with(|board| {
        let hal = board.app.hal().clone();
        *board = VirtualBoard::boot_with_hal(hal, board.now_ms());
    });
    bulb.wait(TRIAL_MIN_MS);
    assert!(!bulb.status().claimed);
    assert_eq!(
        refused(confirm(&bulb, &image, &before, |bytes| sign(&owner, bytes)).await),
        UpdateError::Unclaimed
    );
    assert_eq!(bulb.confirm_signed(&owner), Err(UpdateError::Unclaimed));
    assert_eq!(bulb.status().phase, UpdatePhase::Trial);
}

#[tokio::test]
async fn a_failed_read_cannot_cost_the_way_back() {
    let (owner, image) = (key(1), image(1));
    for (failing_reads, phase) in [(1, UpdatePhase::Trial), (3, UpdatePhase::Idle)] {
        let bulb = Bulb::claimed_by(&owner);
        let old = bulb.running();
        bulb.send(&image, &owner).await.unwrap();
        bulb.flash(|flash| flash.failing_reads = failing_reads);
        bulb.with(|board| {
            let hal = board.app.hal().clone();
            *board = VirtualBoard::boot_with_hal(hal, board.now_ms());
        });
        assert_eq!(bulb.status().phase, phase);
        // Another update would replace the only image that is known to work.
        assert_eq!(bulb.offer(image.info(), &owner), Err(UpdateError::Busy));
        bulb.restart(ResetReason::Watchdog);
        assert_eq!(bulb.running().bytes(), old.bytes());
    }
}

#[tokio::test]
async fn restart_keeps_the_clock_and_power_of_the_firmware_that_won() {
    let owner = key(1);
    for keep in [false, true] {
        let bulb = Bulb::claimed_by(&owner);
        bulb.with(|board| {
            assert!(board.console_cmd("clock 12:00").0);
            assert!(board.console_cmd("on").0);
        });
        bulb.send(&image(1), &owner).await.unwrap();
        bulb.wait(TRIAL_MIN_MS);
        bulb.with(|board| {
            assert!(board.app.state().power);
            assert!(board.console_cmd("clock 19:00").0);
            assert!(board.console_cmd("off").0);
        });
        if keep {
            bulb.confirm_signed(&owner).unwrap();
        }
        bulb.with(|board| assert!(board.console_cmd("reboot").0));
        bulb.restart(ResetReason::Software);
        bulb.with(|board| {
            assert_eq!(board.app.state().power, !keep);
            assert_eq!(
                board.app.clock_ms_of_day().unwrap() / 3_600_000,
                if keep { 19 } else { 12 }
            );
        });
    }
}

#[tokio::test]
async fn firmware_on_trial_leaves_settings_alone_and_stays_awake() {
    let (owner, new) = (key(1), image(1));
    let bulb = Bulb::claimed_by(&owner);
    bulb.wait(5_000);
    bulb.send(&new, &owner).await.unwrap();
    let saved = bulb.with(|board| board.app.hal().flash_ref().raw_bytes().to_vec());
    bulb.with(|board| {
        let mut sleep = board.app.state().sleep;
        sleep.wake_on_button = false;
        for command in [
            Command::SetBrightness { brightness: 9 },
            Command::SetSleepConfig { sleep },
            Command::SleepNow { fade_out_secs: 0 },
        ] {
            board.send_ble_command(&command).unwrap();
        }
    });
    bulb.wait(60_000);
    bulb.with(|board| {
        assert!(board.app.hal().sleep_log.is_empty(), "deep sleep restarts");
        assert!(board.app.should_ble_advertise());
        assert!(board.app.hal().flash_ref().raw_bytes() == saved);
    });
    // No other update can start, because the way back is still needed.
    assert_eq!(bulb.offer(image(2).info(), &owner), Err(UpdateError::Busy));
    bulb.with(|board| {
        let before = *board.app.state();
        for command in [
            "hw flash save",
            "hw flash verify",
            "hw flash erase",
            "hw flash factory-reset",
        ] {
            let (ok, reply) = board.console_cmd(command);
            assert!(
                !ok && reply.contains("FirmwareOnTrial"),
                "{command}: {reply}"
            );
        }
        assert_eq!(board.app.state(), &before);
        assert!(board.console_cmd("reboot").0);
        assert!(board.app.reboot_requested());
        assert!(board.app.hal().flash_ref().raw_bytes() == saved);
    });
    // A radio-recovery restart during trial must not flush dirty settings to flash either.
    bulb.with(|board| {
        board.app.request_radio_restart();
        assert_eq!(board.app.hal().reboot_count, 1);
        assert!(board.app.hal().flash_ref().raw_bytes() == saved);
    });

    bulb.confirm_signed(&owner).unwrap();
    bulb.wait(10_000);
    bulb.with(|board| {
        assert!(board.app.hal().flash_ref().raw_bytes() != saved);
        assert!(!board.app.hal().sleep_log.is_empty());
    });
}

#[test]
fn ble_disconnect_does_not_wipe_console_challenge_nonce() {
    let (owner, info) = (key(1), image(1).info());
    let bulb = Bulb::claimed_by(&owner);
    bulb.message(UpdateLink::Console, UpdateRequest::Challenge)
        .unwrap();
    let nonce = bulb.status().nonce;
    let signature = sign(&owner, &info.signed_bytes(&nonce));
    // A BLE peer connecting and disconnecting must not wipe the console's pending challenge.
    bulb.with(|board| {
        board.app.set_ble_connection_state(true, false);
        board.app.set_ble_connection_state(false, true);
    });
    // BLE cannot consume the console's nonce either.
    assert_eq!(
        bulb.ble(UpdateRequest::Begin {
            image: info,
            signature: &signature,
        }),
        Err(UpdateError::OutOfOrder)
    );
    // The console can still use its own nonce.
    bulb.message(
        UpdateLink::Console,
        UpdateRequest::Begin {
            image: info,
            signature: &signature,
        },
    )
    .unwrap();
}

#[tokio::test]
async fn a_sender_that_leaves_can_start_over() {
    let (owner, image) = (key(1), image(1));
    let bulb = Bulb::claimed_by(&owner);
    let connect =
        |connected| bulb.with(|board| board.app.set_ble_connection_state(connected, !connected));
    let begin = || {
        connect(true);
        bulb.offer(image.info(), &owner).unwrap();
        transfer(&bulb, &image.bytes()[..4_720]);
        assert_eq!(bulb.status().received, 4_720);
    };

    begin();
    // Only the link that started the transfer can continue or end it.
    for request in [UpdateRequest::Challenge, UpdateRequest::Cancel] {
        let result = bulb.message(UpdateLink::Console, request);
        assert_eq!(result, Err(UpdateError::Busy));
    }
    // Lost or repeated messages don't end it.
    for offset in [0, 4_716, 4_724] {
        let bytes = &[0; 4];
        let result = bulb.ble(UpdateRequest::Data { offset, bytes });
        assert_eq!(result, Err(UpdateError::OutOfOrder));
    }
    assert_eq!(bulb.status().received, 4_720);
    connect(false);
    assert_eq!(bulb.status().phase, UpdatePhase::Idle);

    begin();
    bulb.wait(IDLE_TIMEOUT_MS - 100);
    assert_eq!(bulb.status().phase, UpdatePhase::Receiving);
    bulb.wait(200);
    assert_eq!(bulb.status().phase, UpdatePhase::Idle);

    connect(true);
    bulb.update(&image, &owner).await.unwrap();
}

/// Restore power and check what must hold after any interruption. `power_on` panics if nothing
/// starts.
fn recovers(bulb: &Bulb, old: &FirmwareImage, new: &FirmwareImage) {
    bulb.restart(ResetReason::PowerOn);
    let running = bulb.running();
    assert!([old.bytes(), new.bytes()].contains(&running.bytes()));
    assert!(bulb.status().claimed);
    // Firmware that nobody confirmed is gone after one more restart.
    if bulb.status().phase == UpdatePhase::Trial {
        assert_eq!(running.bytes(), new.bytes());
        bulb.restart(ResetReason::Watchdog);
        assert_eq!(bulb.running().bytes(), old.bytes());
    }
}

/// Cut the power at every flash operation of an update, including those of the bootloader and the
/// confirmation. `prepare` sets up the bulb and returns the image that runs.
async fn cut_power_everywhere(prepare: impl AsyncFn(&SigningKey) -> Bulb) {
    let (owner, new) = (key(1), image(9));
    for tear in [Tear::Skipped, Tear::Half] {
        for cut in 0.. {
            let bulb = prepare(&owner).await;
            let old = bulb.running();
            bulb.flash(|flash| flash.cut_power_after(cut, tear));

            let finished = async {
                let before = bulb.status();
                send(&bulb, &new, &before, |bytes| sign(&owner, bytes), |_| {}).await?;
                bulb.wait(1_000);
                // The bootloader writes to flash as well.
                bulb.flash(|flash| flash.boot())
                    .map_err(|err| BulbError::Transport(format!("{err:?}")))?;
                let flash = bulb.flash(|flash| flash.clone());
                bulb.with(|board| {
                    let mut hal = board.app.hal().clone();
                    hal.updates = flash;
                    *board = VirtualBoard::boot_with_hal(hal, board.now_ms());
                });
                bulb.wait(TRIAL_MIN_MS);
                confirm(&bulb, &new, &before, |bytes| sign(&owner, bytes)).await?;
                Ok::<_, BulbError>(())
            }
            .await
            .is_ok();

            let untouched = bulb.flash(|flash| flash.has_power());
            recovers(&bulb, &old, &new);
            if untouched {
                assert!(finished);
                assert_eq!(bulb.running().bytes(), new.bytes());
                assert!(cut > 10, "only {cut} operations");
                break;
            }
            // The next try works.
            bulb.update(&new, &owner).await.unwrap();
            assert_eq!(bulb.running().bytes(), new.bytes());
        }
    }
}

#[tokio::test]
async fn a_power_cut_at_any_moment_leaves_a_bulb_that_starts() {
    // Fresh from USB, so the bootloader has only one entry.
    cut_power_everywhere(async |owner| Bulb::claimed_by(owner)).await;
}

#[tokio::test]
async fn a_power_cut_is_also_safe_from_the_second_slot() {
    cut_power_everywhere(async |owner| {
        let bulb = Bulb::claimed_by(owner);
        bulb.update(&image(1), owner).await.unwrap();
        bulb
    })
    .await;
}

#[tokio::test]
async fn a_power_cut_is_also_safe_after_the_selected_image_was_damaged() {
    // The bootloader then runs the other slot, while the boot selection still names the bad one.
    cut_power_everywhere(async |owner| {
        let bulb = Bulb::claimed_by(owner);
        bulb.update(&image(1), owner).await.unwrap();
        bulb.flash(|flash| flash.slot_mut(1)[2_000] ^= 1);
        bulb.restart(ResetReason::PowerOn);
        assert_eq!(bulb.status().slot, 0);
        bulb
    })
    .await;
}

#[test]
fn a_power_cut_while_changing_the_owner_never_opens_the_bulb() {
    let (first, second) = (key(1), key(2));
    let public = |key: &SigningKey| OwnerState::Key(key.verifying_key().to_bytes());
    for (line, wanted) in [
        ("owner release".into(), OwnerState::None),
        (
            format!("owner claim {} replace", hex(&second)),
            public(&second),
        ),
        ("hw flash factory-reset".into(), OwnerState::None),
    ] {
        for tear in [Tear::Skipped, Tear::Half] {
            for cut in 0.. {
                let bulb = Bulb::claimed_by(&first);
                bulb.flash(|flash| flash.cut_power_after(cut, tear));
                bulb.with(|board| board.console_cmd(&line));
                let untouched = bulb.flash(|flash| flash.has_power());
                bulb.restart(ResetReason::PowerOn);
                let owner = bulb.with(|board| board.app.owner());
                assert!(owner == public(&first) || owner == wanted, "{owner:?}");
                if untouched {
                    assert_eq!(owner, wanted);
                    break;
                }
            }
        }
    }
}

#[tokio::test]
async fn a_usb_install_wins_over_a_bluetooth_update_and_keeps_the_owner() {
    let owner = key(1);
    let bulb = Bulb::claimed_by(&owner);
    bulb.update(&image(1), &owner).await.unwrap();
    assert_eq!(bulb.status().slot, 1);
    let usb = image(2);
    bulb.flash(|flash| flash.install_over_usb(usb.bytes()));
    bulb.restart(ResetReason::PowerOn);
    assert_eq!(bulb.running().bytes(), usb.bytes());
    assert_eq!(bulb.status().outcome, UpdateOutcome::None);
    bulb.update(&image(3), &owner).await.unwrap();
}

#[test]
fn claims_need_a_real_key_and_a_deliberate_replacement() {
    let bulb = Bulb::new();
    let run = |line: String| bulb.with(|board| board.console_cmd(&line));
    let (first, second) = (hex(&key(1)), hex(&key(2)));
    assert_eq!(run("owner".into()).1, "OK owner=none\n");

    // Anybody can sign for a key of low order, such as all zeros.
    for bad in [
        "",
        "12",
        &"00".repeat(32),
        &"zz".repeat(32),
        &"01".repeat(33),
    ] {
        assert!(!run(format!("owner claim {bad}")).0, "{bad}");
    }
    assert!(!run("owner give".into()).0);
    assert_eq!(run("owner".into()).1, "OK owner=none\n");

    assert!(run(format!("owner claim {first}")).0);
    assert!(run(format!("owner claim {first}")).0, "same owner again");
    let (ok, reply) = run(format!("owner claim {second}"));
    assert!(!ok && reply.contains("somebody else"), "{reply}");
    assert_eq!(run("owner".into()).1, format!("OK owner={first}\n"));
    assert!(run(format!("owner claim {second} replace")).0);
    assert!(run("owner release".into()).0);
    assert_eq!(run("owner".into()).1, "OK owner=none\n");
}

#[tokio::test]
async fn the_status_reaches_a_client_that_asks() {
    let bulb = Bulb::new();
    let status = read_status(&bulb).await.unwrap();
    assert_eq!(status.phase, UpdatePhase::Idle);
    assert_eq!(status.max_data, 236);
    // Junk is refused without a crash.
    assert!(bulb.write_update(&[]).await.is_err());
    assert_eq!(bulb.status().error, Some(UpdateError::Malformed));
}

#[tokio::test]
async fn recovery_keeps_the_owner_and_an_update_retries_the_original_settings() {
    let owner = key(1);
    let bulb = Bulb::claimed_by(&owner);
    let old = bulb.running();
    bulb.with(|board| {
        assert!(board.console_cmd("brightness 77").0);
        assert!(board.console_cmd("hw flash save").0);
    });
    for _ in 0..3 {
        let mut slot = bulb.0.lock().unwrap();
        *slot = slot.take().map(|board| {
            board.crash(bulb_fw_core::CrashRecord::new(
                bulb_fw_core::CrashKind::Panic,
                10,
                [0; 32],
            ))
        });
    }
    bulb.with(|board| {
        assert!(board.app.diagnostics().recovery);
        assert!(board.console_cmd("brightness 12").0);
    });
    assert!(bulb.status().claimed);
    let new = image(1);
    assert_eq!(
        bulb.offer(new.info(), &key(2)),
        Err(UpdateError::BadSignature)
    );
    bulb.send(&new, &owner).await.unwrap();
    assert_eq!(bulb.status().phase, UpdatePhase::Trial);
    bulb.with(|board| assert_eq!(board.app.state().brightness, 77));
    bulb.restart(ResetReason::Watchdog);
    assert_eq!(bulb.running().bytes(), old.bytes());
    assert!(bulb.status().claimed);
    bulb.with(|board| assert_eq!(board.app.state().brightness, 77));
}
