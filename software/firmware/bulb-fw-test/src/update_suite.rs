//! Firmware updates on an emulated ESP32-C3, with the real bootloader, flash and restarts.
//!
//! The messages are those of `docs/protocol.md`, sent over the serial console because QEMU has no
//! radio. `bulb-fw-sim/tests/update.rs` covers refusals and timeouts, and cuts the power at every
//! single flash operation. Here the power goes at moments spread over the whole exchange.

use std::env;
use std::fs;
use std::io::Write;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bulb_client::update::{confirm, read_status, send};
use bulb_client::{encode_hex, BulbError, Console, FirmwareImage, UpdateTransport};
use bulb_core::update::{
    confirm_signed_bytes, UpdateError, UpdateOutcome, UpdatePhase, UpdateRequest, UpdateStatus,
    MAX_UPDATE_LEN,
};
use bulb_fw_core::crash::RESTART_NOTICE;
use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};

use crate::qemu_suite::{prepare_4mb_flash_image, QemuSession, BOOT_BANNER};
use crate::report::{TestCaseResult, TestReport};

type Result<T = ()> = std::result::Result<T, String>;

const BOOT_TIMEOUT: Duration = Duration::from_secs(20);
/// The watchdog takes 10 seconds to notice.
const ROLLBACK_TIMEOUT: Duration = Duration::from_secs(40);
/// Sending an image takes about 5 seconds.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);
const FIRST_SLOT: usize = 0x10000;
const BOOT_SELECT: usize = 0x3D0000;
/// Offset of the build date in the image, which `fail_on_request` in the firmware reads.
const BUILD_DATE: usize = 128;
const SETTINGS: &str = "bri=33% (85)";

/// When to cut the power: this long after the chip got a message, without waiting for its answer.
#[derive(Debug, Clone, Copy)]
struct Cut(Message, Duration);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Message {
    Begin,
    /// The one that carries this share of the image.
    Data(f32),
    Install,
    /// Sent once the firmware has run long enough to act on it.
    Confirm,
}

/// Cuts for CI, one for each step that could go wrong.
const SOME_CUTS: &[Cut] = &[
    Cut(Message::Begin, ms(50)),
    Cut(Message::Data(0.6), ms(2)),
    // The chip checks the image, writes its head, selects it, restarts half a second later and
    // starts it from the bootloader.
    Cut(Message::Install, ms(20)),
    Cut(Message::Install, ms(80)),
    Cut(Message::Install, ms(150)),
    Cut(Message::Install, ms(500)),
    Cut(Message::Install, ms(600)),
    Cut(Message::Install, ms(800)),
    Cut(Message::Confirm, ms(20)),
];

/// Moments in between, for `--every-cut`.
const MORE_CUTS: &[Cut] = &[
    Cut(Message::Begin, ms(0)),
    Cut(Message::Data(0.0), ms(0)),
    Cut(Message::Data(0.3), ms(1)),
    Cut(Message::Data(0.999), ms(3)),
    Cut(Message::Install, ms(0)),
    Cut(Message::Install, ms(50)),
    Cut(Message::Install, ms(110)),
    Cut(Message::Install, ms(200)),
    Cut(Message::Install, ms(300)),
    Cut(Message::Install, ms(700)),
    Cut(Message::Install, ms(1_000)),
    Cut(Message::Install, ms(1_500)),
    Cut(Message::Confirm, ms(0)),
];

const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

fn text(err: impl std::fmt::Display) -> String {
    err.to_string()
}

/// An emulated bulb, whose flash outlives each time it is switched on.
struct Bulb {
    qemu: PathBuf,
    flash: PathBuf,
    owner: SigningKey,
    chip: Option<QemuSession>,
}

impl Drop for Bulb {
    fn drop(&mut self) {
        self.chip = None;
        let _ = fs::remove_file(&self.flash);
    }
}

impl Bulb {
    /// A bulb with `merged` installed over USB.
    fn new(qemu: &Path, merged: &Path) -> Result<Self> {
        let file = format!("bulb-fw-test-update-{}.bin", std::process::id());
        let mut bulb = Self {
            qemu: qemu.into(),
            flash: env::temp_dir().join(file),
            // For this emulated bulb only.
            owner: SigningKey::from_bytes(&[7; 32]),
            chip: None,
        };
        prepare_4mb_flash_image(merged, &bulb.flash)?;
        bulb.switch_on()?;
        Ok(bulb)
    }

    fn chip(&mut self) -> Result<&mut QemuSession> {
        self.chip.as_mut().ok_or_else(|| "the bulb is off".into())
    }

    fn console(&self) -> Result<Console<TcpStream>> {
        self.chip.as_ref().ok_or("the bulb is off")?.console()
    }

    /// Cut the power, then start again and wait for the firmware.
    fn switch_on(&mut self) -> Result {
        self.chip = None;
        self.chip = Some(QemuSession::start(&self.qemu, &self.flash, &[])?);
        self.wait_for_boot(BOOT_TIMEOUT).map(drop)
    }

    fn wait_for_boot(&mut self, timeout: Duration) -> Result<String> {
        self.chip()?.read_until(BOOT_BANNER, timeout)
    }

    /// Returns the status from before.
    async fn send(&self, image: &FirmwareImage) -> Result<UpdateStatus> {
        let link = Link::new(self, Spoil::Nothing)?;
        send_signed(&link, image, &self.owner).await.map_err(text)
    }

    /// Send an image, restart into it and confirm it.
    async fn update(&mut self, image: &FirmwareImage) -> Result {
        let before = self.send(image).await?;
        self.wait_for_boot(BOOT_TIMEOUT)?;
        let owner = &self.owner;
        confirm(&self.console()?, image, &before, |bytes| {
            owner.sign(bytes).to_bytes()
        })
        .await
        .map_err(text)
    }

    async fn status(&self) -> Result<UpdateStatus> {
        read_status(&self.console()?).await.map_err(text)
    }

    /// Check which slot runs, how the last update ended, and that nothing else was lost.
    async fn check(&mut self, slot: u8, outcome: UpdateOutcome) -> Result {
        let status = self.status().await?;
        if (status.slot, status.outcome, status.claimed) != (slot, outcome, true) {
            return Err(format!(
                "expected slot {slot} and {outcome:?}, got {status:?}"
            ));
        }
        self.check_settings()
    }

    fn check_settings(&mut self) -> Result {
        self.chip()?
            .exec_until("info", SETTINGS, Duration::from_secs(4))
            .map(drop)
    }
}

async fn send_signed(
    transport: &Link,
    image: &FirmwareImage,
    key: &SigningKey,
) -> std::result::Result<UpdateStatus, BulbError> {
    let before = read_status(transport).await?;
    let sign = |bytes: &[u8]| key.sign(bytes).to_bytes();
    send(transport, image, &before, sign, |_| {}).await?;
    Ok(before)
}

fn expect_refusal(
    result: std::result::Result<UpdateStatus, BulbError>,
    reason: UpdateError,
) -> Result {
    match result {
        Err(BulbError::Update(actual)) if actual == reason => Ok(()),
        other => Err(format!("expected {reason:?}, got {other:?}")),
    }
}

/// Carries one update over the console, with a time limit. Can spoil one of its messages.
struct Link {
    console: Console<TcpStream>,
    raw: TcpStream,
    started: Instant,
    messages: AtomicUsize,
    how: Spoil,
}

enum Spoil {
    Nothing,
    /// Flip a bit of the image on its way.
    Damage(usize),
    /// Send the message, and let nothing through after it.
    Last(usize),
}

impl Link {
    /// The error once a message was the [`Spoil::Last`] one.
    const POWER_FAILS: &str = "the power is about to fail";

    fn new(bulb: &Bulb, how: Spoil) -> Result<Self> {
        let chip = bulb.chip.as_ref().ok_or("the bulb is off")?;
        Ok(Self {
            console: chip.console()?,
            raw: chip.stream()?,
            started: Instant::now(),
            messages: AtomicUsize::new(0),
            how,
        })
    }
}

#[async_trait]
impl UpdateTransport for Link {
    async fn write_update(&self, message: &[u8]) -> std::result::Result<(), BulbError> {
        let number = self.messages.fetch_add(1, Ordering::Relaxed);
        if self.started.elapsed() > TRANSFER_TIMEOUT {
            return Err(BulbError::Transport(format!(
                "sending the update took longer than {} s and got as far as message {number}",
                TRANSFER_TIMEOUT.as_secs()
            )));
        }
        match self.how {
            Spoil::Damage(target) if number == target => {
                let mut message = message.to_vec();
                *message.last_mut().expect("messages are not empty") ^= 1;
                self.console.write_update(&message).await
            }
            Spoil::Last(target) if number >= target => {
                if number == target {
                    let line = format!("update {}\n", encode_hex(message));
                    (&self.raw).write_all(line.as_bytes())?;
                }
                Err(BulbError::Transport(Self::POWER_FAILS.into()))
            }
            _ => self.console.write_update(message).await,
        }
    }

    async fn read_update(&self) -> std::result::Result<Vec<u8>, BulbError> {
        if matches!(self.how, Spoil::Last(target) if self.messages.load(Ordering::Relaxed) > target)
        {
            return Err(BulbError::Transport(Self::POWER_FAILS.into()));
        }
        self.console.read_update().await
    }
}

/// Update to `image` and cut the power on the way.
async fn cut_during_update(bulb: &mut Bulb, image: &FirmwareImage, cut: Cut) -> Result {
    let Cut(message, delay) = cut;
    let step = usize::from(bulb.status().await?.max_data);
    let data_messages = image.bytes().len().div_ceil(step);
    let mut confirm_sig = [0u8; 64];
    if message == Message::Confirm {
        bulb.send(image).await?;
        bulb.wait_for_boot(BOOT_TIMEOUT)?;
        std::thread::sleep(Duration::from_secs(11));
        let console = bulb.console()?;
        let mut raw = [0; MAX_UPDATE_LEN];
        let len = UpdateRequest::Challenge
            .encode(&mut raw)
            .ok_or("too long")?;
        console.write_update(&raw[..len]).await.map_err(text)?;
        let status = read_status(&console).await.map_err(text)?;
        confirm_sig = bulb
            .owner
            .sign(&confirm_signed_bytes(&status.nonce, &image.info().id()))
            .to_bytes();
    }
    // `Challenge` and `Begin` come before the data.
    let last = match message {
        Message::Begin => 1,
        Message::Data(share) => 2 + (data_messages as f32 * share) as usize,
        Message::Install => 2 + data_messages,
        Message::Confirm => 0,
    };
    let link = Link::new(bulb, Spoil::Last(last))?;
    let result = if message == Message::Confirm {
        let mut raw = [0; MAX_UPDATE_LEN];
        let len = UpdateRequest::Confirm {
            signature: &confirm_sig,
        }
        .encode(&mut raw)
        .ok_or("too long")?;
        link.write_update(&raw[..len]).await
    } else {
        send_signed(&link, image, &bulb.owner).await.map(drop)
    };
    std::thread::sleep(delay);
    bulb.chip = None;
    match result {
        Err(BulbError::Transport(reason)) if reason == Link::POWER_FAILS => Ok(()),
        // `send` leaves it to the confirmation to find out whether a lost `Install` arrived.
        Ok(()) if message == Message::Install && link.messages.load(Ordering::Relaxed) > last => {
            Ok(())
        }
        other => Err(format!("{cut:?} didn't happen: {other:?}")),
    }
}

/// The app in a merged image, and the whole image.
fn split(merged: &Path) -> Result<(FirmwareImage, Vec<u8>)> {
    let flash = fs::read(merged).map_err(text)?;
    let word = |at: usize| {
        flash
            .get(at..at + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let segments = *flash.get(FIRST_SLOT + 1).ok_or("the image has no app")?;
    let mut end = FIRST_SLOT + 24;
    for _ in 0..segments {
        end += 8 + word(end + 4).ok_or("the app is cut off")? as usize;
    }
    // A checksum fills up the last 16 bytes, and the SHA-256 follows.
    let end = (end + 1).next_multiple_of(16) + 32;
    let app = flash.get(FIRST_SLOT..end).ok_or("the app is cut off")?;
    Ok((FirmwareImage::parse(app.to_vec()).map_err(text)?, flash))
}

/// The same firmware with another build date, and valid checksums.
fn variant(app: &FirmwareImage, date: &str) -> Result<FirmwareImage> {
    let mut bytes = app.bytes().to_vec();
    let mut field = [0; 16];
    field[..date.len()].copy_from_slice(date.as_bytes());
    let hashed = bytes.len() - 32;
    for (at, new) in field.into_iter().enumerate() {
        let old = std::mem::replace(&mut bytes[BUILD_DATE + at], new);
        bytes[hashed - 1] ^= old ^ new;
    }
    let hash = Sha256::digest(&bytes[..hashed]);
    bytes[hashed..].copy_from_slice(&hash);
    FirmwareImage::parse(bytes).map_err(text)
}

/// Run every case. Power cuts take longest, so CI only makes a selection of them.
pub async fn run(qemu: &Path, merged: &Path, every_cut: bool) -> Result<TestReport> {
    let mut cuts = SOME_CUTS.to_vec();
    if every_cut {
        cuts.extend(MORE_CUTS);
    }
    let mut suite = Suite {
        cases: Vec::new(),
        app: split(merged)?.0,
        cuts,
    };
    let start = Instant::now();
    match Bulb::new(qemu, merged) {
        Err(err) => suite.record("Start from a USB install", start, Err(err)),
        Ok(mut bulb) => suite.run(&mut bulb, merged).await,
    }
    Ok(TestReport::from_cases(
        "ESP32-C3 Firmware Update Test",
        qemu.display().to_string(),
        suite.cases,
    ))
}

struct Suite {
    cases: Vec<TestCaseResult>,
    app: FirmwareImage,
    cuts: Vec<Cut>,
}

impl Suite {
    fn record(&mut self, name: &str, start: Instant, result: Result<String>) {
        let case = TestCaseResult {
            id: format!("UPDATE-{:02}", self.cases.len() + 1),
            name: name.into(),
            passed: result.is_ok(),
            duration_ms: start.elapsed().as_millis() as u64,
            detail: result.unwrap_or_else(|err| err),
            metrics: None,
        };
        // The report comes at the end, which is too late to see where a slow run is.
        let verdict = if case.passed { "passed" } else { "FAILED" };
        let took = start.elapsed().as_secs_f32();
        println!("{} {verdict} after {took:.1} s: {name}", case.id);
        self.cases.push(case);
    }

    /// Each case starts from what the one before left in flash.
    async fn run(&mut self, bulb: &mut Bulb, merged: &Path) {
        macro_rules! case {
            ($name:literal, $result:expr) => {
                let start = Instant::now();
                let result = $result.await;
                self.record($name, start, result);
            };
        }
        case!("Claim over the console", self.claim(bulb));
        case!("Two updates, one into each slot", self.good_updates(bulb));
        case!("Wrong signature and damaged image", self.refusals(bulb));
        case!(
            "Firmware that crashes at startup",
            self.broken(bulb, "panic")
        );
        case!("Firmware that hangs at startup", self.broken(bulb, "hang"));
        case!("Power cuts during an update", self.power_cuts(bulb));
        case!(
            "USB install after an update",
            self.usb_install(bulb, merged)
        );
    }

    async fn claim(&self, bulb: &mut Bulb) -> Result<String> {
        expect_refusal(
            send_signed(&Link::new(bulb, Spoil::Nothing)?, &self.app, &bulb.owner).await,
            UpdateError::Unclaimed,
        )?;
        let console = bulb.console()?;
        let key = bulb.owner.verifying_key();
        console.claim(key.as_bytes(), false).map_err(text)?;
        bulb.chip()?
            .exec_until("brightness 85", SETTINGS, Duration::from_secs(4))?;
        console.exec("hw flash save").map_err(text)?;
        bulb.switch_on()?;
        bulb.check(0, UpdateOutcome::None).await?;
        Ok("an update was refused before, and the claim outlives a power cut".into())
    }

    async fn good_updates(&self, bulb: &mut Bulb) -> Result<String> {
        let start = Instant::now();
        for (date, slot) in [("first", 1), ("second", 0)] {
            bulb.update(&variant(&self.app, date)?).await?;
            bulb.check(slot, UpdateOutcome::Kept).await?;
            // It stays after losing power.
            bulb.switch_on()?;
            bulb.check(slot, UpdateOutcome::Kept).await?;
        }
        Ok(format!(
            "slot 0 -> 1 -> 0, {} bytes each, {:.0} s in all, settings and owner kept",
            self.app.bytes().len(),
            start.elapsed().as_secs_f32()
        ))
    }

    async fn refusals(&self, bulb: &mut Bulb) -> Result<String> {
        let stranger = SigningKey::from_bytes(&[8; 32]);
        let link = Link::new(bulb, Spoil::Nothing)?;
        let result = send_signed(&link, &self.app, &stranger).await;
        expect_refusal(result, UpdateError::BadSignature)?;

        let link = Link::new(bulb, Spoil::Damage(500))?;
        let result = send_signed(&link, &variant(&self.app, "damaged")?, &bulb.owner).await;
        expect_refusal(result, UpdateError::Corrupt)?;

        bulb.switch_on()?;
        bulb.check(0, UpdateOutcome::Kept).await?;
        Ok("both refused, and the bulb still starts the same firmware".into())
    }

    async fn broken(&self, bulb: &mut Bulb, kind: &str) -> Result<String> {
        let before = bulb.status().await?;
        let image = variant(&self.app, kind)?;
        bulb.send(&image).await?;
        let start = Instant::now();
        // The next banner is from the old firmware, because the new one doesn't get that far.
        let log = bulb.chip()?.wait_after_crash(ROLLBACK_TIMEOUT)?;
        if !log.contains(RESTART_NOTICE) {
            return Err("the old firmware doesn't say what stopped the new one".into());
        }
        let took = start.elapsed().as_secs_f32();
        bulb.check(before.slot, UpdateOutcome::RolledBack).await?;
        if bulb.status().await?.image_id != image.info().id() {
            return Err("the bulb doesn't say which update failed".into());
        }
        Ok(format!(
            "the old firmware was back by itself after {took:.0} s, with a record of the crash"
        ))
    }

    async fn power_cuts(&self, bulb: &mut Bulb) -> Result<String> {
        let (mut untouched, mut undone, mut kept) = (0, 0, 0);
        for (round, &cut) in self.cuts.iter().enumerate() {
            let before = bulb.status().await?;
            let image = variant(&self.app, &format!("cut {round}"))?;
            cut_during_update(bulb, &image, cut).await?;
            let at = |err| format!("after {cut:?}: {err}");
            bulb.switch_on().map_err(at)?;
            if bulb.status().await.map_err(at)?.phase == UpdatePhase::Trial {
                // The power failed before the first start of the new firmware. Fail again.
                bulb.switch_on().map_err(at)?;
            }
            let after = bulb.status().await.map_err(at)?;
            let ours = after.image_id == image.info().id();
            let slot = match (cut.0, after.outcome) {
                (Message::Confirm, UpdateOutcome::Kept) if ours => {
                    kept += 1;
                    1 - before.slot
                }
                (_, UpdateOutcome::RolledBack) if ours => {
                    undone += 1;
                    before.slot
                }
                _ => {
                    untouched += 1;
                    before.slot
                }
            };
            if after.phase != UpdatePhase::Idle {
                return Err(at(format!("{after:?}")));
            }
            bulb.check(slot, after.outcome).await.map_err(at)?;
        }
        if untouched == 0 || (undone == 0 && kept == 0) {
            return Err(format!(
                "power cuts did not hit both pre-switch and post-switch windows: \
                 {untouched} before the switch, {undone} went back, {kept} confirmed"
            ));
        }
        Ok(format!(
            "{} cuts, and the bulb always started with its settings and owner: {untouched} before \
             the switch, {undone} went back, {kept} confirmed",
            self.cuts.len(),
        ))
    }

    /// Write what `espflash` and the web installer write, and nothing else.
    async fn usb_install(&self, bulb: &mut Bulb, merged: &Path) -> Result<String> {
        // Get to the second slot. An update also has to work after all the power cuts.
        loop {
            let status = bulb.status().await?;
            if (status.slot, status.outcome) == (1, UpdateOutcome::Kept) {
                break;
            }
            bulb.update(&variant(&self.app, "after cuts")?).await?;
        }
        bulb.check(1, UpdateOutcome::Kept).await?;
        bulb.chip = None;
        let (_, installed) = split(merged)?;
        let mut flash = fs::read(&bulb.flash).map_err(text)?;
        let app = FIRST_SLOT..FIRST_SLOT + self.app.bytes().len();
        for range in [0..0x9000, app, BOOT_SELECT..BOOT_SELECT + 0x2000] {
            flash[range.clone()].copy_from_slice(&installed[range]);
        }
        fs::write(&bulb.flash, flash).map_err(text)?;
        bulb.switch_on()?;
        bulb.check(0, UpdateOutcome::None).await?;
        Ok("the installed firmware runs, with settings and owner kept".into())
    }
}
