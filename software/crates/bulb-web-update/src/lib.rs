//! Runs only in the updater's dedicated worker. The window owns Web Bluetooth.
use bulb_core::update::{UpdateOutcome, UpdatePhase, UpdateStatus, CHAR_UPDATE_UUID};
use bulb_update::{
    owner::{OwnerFile, OwnerSigner},
    Error, FirmwareImage, FirmwareVersion, UpdateTransport,
};
use js_sys::Uint8Array;
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(catch)]
    async fn exchange(bytes: JsValue) -> Result<JsValue, JsValue>;
    fn progress(sent: usize, total: usize);
    fn confirming(limit_ms: u32);
    #[wasm_bindgen(js_name = definitiveFailure)]
    fn definitive_failure();
    async fn delay(ms: u32);
}

struct Link;
type Failure = Error<&'static str>;

impl UpdateTransport for Link {
    type Error = &'static str;

    async fn write_update(&self, bytes: &[u8]) -> Result<(), Failure> {
        exchange(Uint8Array::from(bytes).into())
            .await
            .map_err(|_| Error::Adapter("Bluetooth write failed"))?;
        Ok(())
    }

    async fn read_update(&self) -> Result<Vec<u8>, Failure> {
        let reply = exchange(JsValue::NULL)
            .await
            .map_err(|_| Error::Adapter("Lost contact with the bulb"))?;
        Ok(Uint8Array::new(&reply).to_vec())
    }
}

#[wasm_bindgen]
pub fn service() -> String {
    bulb_core::SERVICE_UUID.into()
}

#[wasm_bindgen]
pub fn characteristic() -> String {
    CHAR_UPDATE_UUID.into()
}

#[derive(PartialEq)]
struct Installed {
    version: [u8; 3],
    slot: u8,
}

fn ready(status: UpdateStatus) -> Result<Installed, String> {
    if status.slot > 1 {
        return Err("Unsupported firmware slot. Use USB.".into());
    }
    if !status.claimed {
        return Err("Claim this bulb over USB with the CLI first.".into());
    }
    if status.phase != UpdatePhase::Idle {
        return Err("An update is already in progress. Wait for it to finish or roll back.".into());
    }
    Ok(Installed {
        version: status.fw_version,
        slot: status.slot,
    })
}

#[wasm_bindgen]
pub fn current(bytes: &[u8]) -> Result<String, String> {
    let [a, b, c] =
        ready(UpdateStatus::decode(bytes).ok_or("Unsupported update status. Use USB.")?)?.version;
    Ok(format!("{a}.{b}.{c}"))
}

#[wasm_bindgen]
pub struct Update {
    image: FirmwareImage,
    target: [u8; 3],
    original: Installed,
    transport_failures: u8,
    signer: Option<OwnerSigner>,
}

#[wasm_bindgen]
impl Update {
    #[wasm_bindgen(constructor)]
    pub fn new(bytes: Vec<u8>, installed: &[u8]) -> Result<Update, String> {
        let image = FirmwareImage::parse(bytes)?;
        let target = FirmwareVersion::parse(image.version()).ok_or("Unknown firmware version")?;
        let original =
            ready(UpdateStatus::decode(installed).ok_or("Unsupported update status. Use USB.")?)?;
        if target.is_downgrade_from(original.version) {
            let [a, b, c] = original.version;
            return Err(format!(
                "{} is older than {a}.{b}.{c}. Use the CLI for a deliberate downgrade.",
                image.version()
            ));
        }
        Ok(Self {
            image,
            target: target.numbers,
            original,
            transport_failures: 0,
            signer: None,
        })
    }

    pub fn target(&self) -> String {
        self.image.version().into()
    }

    pub fn unlock(&mut self, key: &[u8], password: &str) -> Result<(), String> {
        self.signer = Some(
            OwnerFile::parse(key)
                .and_then(|file| file.unlock(password))
                .map_err(|e| e.to_string())?,
        );
        Ok(())
    }

    pub async fn send(&self) -> Result<(), String> {
        let signer = self.signer.as_ref().ok_or("Key locked")?;
        let check = |status| {
            if ready(status)? != self.original {
                return Err("Installed firmware changed. Choose the bulb again.".to_string());
            }
            Ok(())
        };
        check(
            bulb_update::read_status(&Link)
                .await
                .map_err(|e| e.to_string())?,
        )?;
        bulb_update::send_with_status(
            &Link,
            &self.image,
            |challenge, bytes| {
                check(*challenge).map_err(Error::Command)?;
                Ok(signer.sign(bytes))
            },
            |sent| progress(sent, self.image.bytes().len()),
        )
        .await
        .map_err(|e| {
            if matches!(e, Error::Command(_) | Error::Update(_)) {
                definitive_failure();
            }
            e.to_string()
        })
    }

    // A dropped connection can also mean a lost confirmation acknowledgement.
    // Re-read on a fresh connection until the window's deadline.
    pub async fn verify(&mut self) -> Result<bool, String> {
        let signer = self.signer.as_ref().ok_or("Key locked")?;
        let status = match bulb_update::read_status(&Link).await {
            Ok(s) => s,
            Err(error) => return self.retry(error),
        };
        if status.phase == UpdatePhase::Restarting {
            return Ok(false);
        }
        if status.phase == UpdatePhase::Idle && status.outcome == UpdateOutcome::RolledBack {
            definitive_failure();
            // A lost Install can also leave an earlier rollback report intact.
            return Err(if status.image_id == self.image.info().id()
                && status.slot == self.original.slot
                && status.fw_version == self.original.version
            {
                "The previous firmware is running. The last recorded installation of this image rolled back."
            } else {
                "The selected firmware was not verified. The rollback report does not match this update."
            }.into());
        }
        // A lost Install write can leave the previous Kept status intact. When
        // reinstalling the same bytes, only a slot switch proves that we booted them.
        if status.slot != 1 - self.original.slot
            || status.image_id != self.image.info().id()
            || status.fw_version != self.target
            || !status.claimed
        {
            return Err("The bulb did not start the selected firmware. Check for rollback.".into());
        }
        confirming(bulb_update::CONFIRM_TIMEOUT.as_millis() as u32);
        if let Err(error) = bulb_update::confirm_in_slot(
            &Link,
            &self.image,
            1 - self.original.slot,
            |d| delay(d.as_millis() as u32),
            |bytes| Ok(signer.sign(bytes)),
        )
        .await
        {
            return self.retry(error);
        }
        let kept = match bulb_update::read_status(&Link).await {
            Ok(status) => status,
            Err(error) => return self.retry(error),
        };
        Ok(kept.claimed
            && kept.phase == UpdatePhase::Idle
            && kept.outcome == UpdateOutcome::Kept
            && kept.slot == 1 - self.original.slot
            && kept.image_id == self.image.info().id()
            && kept.fw_version == self.target)
    }
}

impl Update {
    // Reconnecting can negotiate a larger packet. Bound retries for a bad status
    // or repeated packet-size failures so the owner sees the actual error.
    fn retry(&mut self, error: Failure) -> Result<bool, String> {
        match error {
            Error::Adapter(_) => Ok(false),
            Error::Transport(_) if self.transport_failures < 2 => {
                self.transport_failures += 1;
                Ok(false)
            }
            Error::Command(reason) => {
                definitive_failure();
                Err(reason)
            }
            other => Err(other.to_string()),
        }
    }
}
