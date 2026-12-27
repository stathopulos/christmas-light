//! `bulb update`: send new firmware to a bulb that you own.

use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bulb_client::update::{confirm_in_slot, read_status, send};
use bulb_client::{BulbError, FirmwareImage, UpdateTransport};
use bulb_core::update::UpdatePhase;
use clap::Args;

use crate::owner::{self, KeyArg, Signer};

/// Time for the bulb to restart and advertise again.
const RESTART: Duration = Duration::from_secs(3);
/// Well inside the five minutes after which the bulb gives up on its new firmware.
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// The unpacked firmware download, or `app.bin` from it.
    firmware: PathBuf,
    #[command(flatten)]
    key: KeyArg,
    /// Install firmware with a lower version than the bulb has now.
    #[arg(long)]
    allow_older: bool,
}

/// How to reach the bulb, now and again after its restart.
pub enum Target {
    Usb(Option<String>),
    #[cfg(feature = "ble")]
    Bluetooth {
        device: Option<String>,
        timeout: Duration,
    },
}

enum Link {
    Usb(owner::UsbConsole),
    #[cfg(feature = "ble")]
    Bluetooth(Box<bulb_client::BtleplugTransport>),
}

impl Target {
    async fn connect(&mut self) -> Result<Link, BulbError> {
        match self {
            Self::Usb(port) => Ok(Link::Usb(owner::open_port(port.as_deref())?)),
            #[cfg(feature = "ble")]
            Self::Bluetooth { device, timeout } => {
                let link = bulb_client::connect_ble(device.as_deref(), *timeout).await?;
                // Come back to the same bulb if several are around.
                *device = Some(bulb_client::BulbTransport::info(&link).id);
                Ok(Link::Bluetooth(Box::new(link)))
            }
        }
    }
}

impl Link {
    fn transport(&self) -> &dyn UpdateTransport {
        match self {
            Self::Usb(console) => console,
            #[cfg(feature = "ble")]
            Self::Bluetooth(link) => link.as_ref(),
        }
    }

    async fn close(self) {
        #[cfg(feature = "ble")]
        if let Self::Bluetooth(link) = self {
            let _ = link.disconnect().await;
        }
    }
}

pub async fn run(args: &UpdateArgs, mut target: Target) -> Result<String, BulbError> {
    let image = load(&args.firmware)?;
    let signer = Signer::unlock(&args.key.path()?)?;

    let link = target.connect().await?;
    let sent = send_image(link.transport(), &image, &signer, args.allow_older).await;
    link.close().await;
    let expected_slot = sent?;

    eprintln!("Restarting the bulb to check the new firmware. This takes about 15 seconds.");
    let deadline = Instant::now() + RECONNECT_TIMEOUT;
    loop {
        tokio::time::sleep(RESTART).await;
        let result = match target.connect().await {
            Ok(link) => {
                let result = confirm_in_slot(link.transport(), &image, expected_slot, |bytes| {
                    Ok(signer.sign(bytes))
                })
                .await;
                link.close().await;
                result
            }
            Err(err) => Err(err),
        };
        match result {
            Ok(()) => return Ok(format!("The bulb now runs version {}.", image.version())),
            // The bulb answered, so trying again changes nothing.
            Err(err @ (BulbError::Command(_) | BulbError::Update(_))) => return Err(err),
            Err(err) if Instant::now() >= deadline => {
                return Err(BulbError::Transport(format!(
                    "lost contact with the bulb after sending the firmware ({err}). Unless it was \
                     confirmed, the bulb goes back to its previous firmware within 5 minutes"
                )))
            }
            Err(_) => {}
        }
    }
}

async fn send_image(
    transport: &dyn UpdateTransport,
    image: &FirmwareImage,
    signer: &Signer,
    allow_older: bool,
) -> Result<u8, BulbError> {
    let status = read_status(transport).await?;
    let expected_slot = next_slot(status.phase, status.slot)?;
    let current = status.fw_version;
    if !allow_older && parse_version(image.version()).is_some_and(|new| new < current) {
        let [major, minor, patch] = current;
        return Err(BulbError::Command(format!(
            "the bulb has version {major}.{minor}.{patch}, which is newer than {}. Add \
             --allow-older to go back",
            image.version()
        )));
    }
    let total = image.bytes().len();
    let interactive = io::stderr().is_terminal();
    let mut shown = None;
    let progress = |sent: usize| {
        let percent = sent * 100 / total;
        if interactive && shown != Some(percent) {
            shown = Some(percent);
            eprint!("\rSending version {}: {percent}%", image.version());
            let _ = io::stderr().flush();
        }
    };
    let result = send(transport, image, |bytes| Ok(signer.sign(bytes)), progress).await;
    if interactive {
        eprintln!();
    }
    result.map(|()| expected_slot)
}

fn next_slot(phase: UpdatePhase, slot: u8) -> Result<u8, BulbError> {
    if phase != UpdatePhase::Idle {
        return Err(BulbError::Command(
            "a firmware update is already in progress".into(),
        ));
    }
    match slot {
        0 => Ok(1),
        1 => Ok(0),
        _ => Err(BulbError::Command(
            "the bulb reported an invalid firmware slot".into(),
        )),
    }
}

fn load(path: &Path) -> Result<FirmwareImage, BulbError> {
    let file = if path.is_dir() {
        path.join("app.bin")
    } else {
        path.to_owned()
    };
    let bytes = fs::read(&file)
        .map_err(|err| BulbError::Command(format!("can't read {}: {err}", file.display())))?;
    FirmwareImage::parse(bytes)
}

fn parse_version(version: &str) -> Option<[u8; 3]> {
    let core = version.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|part| part.parse().ok());
    let version = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_idle_bulbs_with_two_known_slots_can_start() {
        assert_eq!(next_slot(UpdatePhase::Idle, 0).unwrap(), 1);
        assert_eq!(next_slot(UpdatePhase::Idle, 1).unwrap(), 0);
        assert!(next_slot(UpdatePhase::Idle, 2).is_err());
        for phase in [
            UpdatePhase::Receiving,
            UpdatePhase::Restarting,
            UpdatePhase::Trial,
        ] {
            assert!(next_slot(phase, 0).is_err());
        }
    }

    #[test]
    fn parses_release_and_prerelease_versions() {
        assert_eq!(parse_version("0.2.0"), Some([0, 2, 0]));
        assert_eq!(parse_version("0.2.0-rc.1"), Some([0, 2, 0]));
        assert_eq!(parse_version("1.3.4+build.9"), Some([1, 3, 4]));
        assert_eq!(parse_version("1.3.4-beta.2+abc"), Some([1, 3, 4]));
        assert_eq!(parse_version("0.2"), None);
    }
}
