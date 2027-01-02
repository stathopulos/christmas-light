//! `bulb update`: send new firmware to a bulb that you own.

use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bulb_client::update::{check_ready, confirm, read_status, send};
#[cfg(feature = "ble")]
use bulb_client::BulbTransport;
use bulb_client::{BulbError, FirmwareImage, UpdateTransport};
use bulb_core::update::{UpdateStatus, SIGNATURE_LEN};
use bulb_update::FirmwareVersion;
use clap::Args;

use crate::owner::{self, KeyArg, Signer};

/// Time for the bulb to restart and advertise again.
const RESTART: Duration = Duration::from_secs(3);
/// Well inside the five minutes after which the bulb gives up on its new firmware.
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(90);
#[cfg(feature = "ble")]
const RECONNECT_ATTEMPT: Duration = Duration::from_secs(15);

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
        show_hint: bool,
    },
}

enum Link {
    Usb(owner::UsbConsole),
    #[cfg(feature = "ble")]
    Bluetooth(Box<bulb_client::BtleplugTransport>),
}

enum Reconnect {
    Usb(String),
    #[cfg(feature = "ble")]
    Bluetooth {
        id: String,
        timeout: Duration,
    },
}

impl Reconnect {
    async fn connect(&self, remaining: Duration) -> Result<Link, BulbError> {
        if remaining.is_zero() {
            return Err(BulbError::Transport("reconnection deadline expired".into()));
        }
        match self {
            Self::Usb(port) => Ok(Link::Usb(owner::open_port(Some(port))?)),
            #[cfg(feature = "ble")]
            Self::Bluetooth { id, timeout } => {
                // One attempt that stalls must leave time for another.
                let timeout = remaining.min(*timeout).min(RECONNECT_ATTEMPT);
                let link = bulb_client::connect_ble_by_id(id, timeout).await?;
                Ok(Link::Bluetooth(Box::new(link)))
            }
        }
    }
}

impl Target {
    async fn connect(self) -> Result<(Link, Reconnect), BulbError> {
        match self {
            Self::Usb(port) => {
                let path = match port {
                    Some(path) => path,
                    None => owner::find_port()?,
                };
                let link = Link::Usb(owner::open_port(Some(&path))?);
                Ok((link, Reconnect::Usb(path)))
            }
            #[cfg(feature = "ble")]
            Self::Bluetooth {
                device,
                timeout,
                show_hint,
            } => {
                let link = crate::connect_ble(device.as_deref(), timeout, show_hint).await?;
                if !link.owns_ble_connection() {
                    return Err(BulbError::Ble(
                        "device already connected. Close other Bluetooth apps before updating"
                            .into(),
                    ));
                }
                let reconnect = Reconnect::Bluetooth {
                    id: link.info().id,
                    timeout,
                };
                Ok((Link::Bluetooth(Box::new(link)), reconnect))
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

pub async fn run(args: &UpdateArgs, target: Target) -> Result<String, BulbError> {
    let image = load(&args.firmware)?;
    let signer = Signer::unlock(&args.key.path()?)?;

    let (link, reconnect) = target.connect().await?;
    let sent = send_image(
        link.transport(),
        &image,
        |bytes| signer.sign(bytes),
        args.allow_older,
    )
    .await;
    link.close().await;
    let (before, change) = sent?;

    eprintln!("Restarting the bulb to check the new firmware. This takes about 15 seconds.");
    let deadline = Instant::now() + RECONNECT_TIMEOUT;
    let mut confirmation_failures = 0;
    loop {
        tokio::time::sleep(RESTART).await;
        let result = match reconnect
            .connect(deadline.saturating_duration_since(Instant::now()))
            .await
        {
            Ok(link) => {
                let result = confirm(link.transport(), &image, &before, |bytes| {
                    signer.sign(bytes)
                })
                .await;
                link.close().await;
                // Allow one fresh link for a bad packet size or unreadable status.
                // Closed ports and timeouts are I/O errors and keep the reconnect window.
                if let Err(BulbError::Transport(reason)) = &result {
                    confirmation_failures += 1;
                    if confirmation_failures >= 2 {
                        return Err(BulbError::Transport(format!(
                            "could not confirm the update ({reason}). Check the running firmware before retrying"
                        )));
                    }
                } else {
                    confirmation_failures = 0;
                }
                result
            }
            Err(err) => Err(err),
        };
        match result {
            Ok(()) => return Ok(format!("Updated firmware {change}.")),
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
    sign: impl FnOnce(&[u8]) -> [u8; SIGNATURE_LEN],
    allow_older: bool,
) -> Result<(UpdateStatus, String), BulbError> {
    let before = read_status(transport).await?;
    check_ready(transport, &before)?;
    let change = check_version(before.fw_version, image.version(), allow_older)?;
    eprintln!("Updating firmware {change}.");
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
    let result = send(transport, image, &before, sign, progress).await;
    if interactive {
        eprintln!();
    }
    result.map(|()| (before, change))
}

fn firmware_version(text: &str) -> Result<FirmwareVersion, BulbError> {
    FirmwareVersion::parse(text)
        .ok_or_else(|| BulbError::Command("invalid firmware version in app.bin".into()))
}

fn check_version(current: [u8; 3], target: &str, allow_older: bool) -> Result<String, BulbError> {
    let [major, minor, patch] = current;
    let previous = format!("{major}.{minor}.{patch}");
    let new = firmware_version(target)?;
    if !allow_older && new.is_downgrade_from(current) {
        return Err(BulbError::Command(format!(
            "the bulb has version {previous}, which is newer than {target}. Add \
             --allow-older to go back"
        )));
    }
    Ok(format!("from {previous} to {target}"))
}

fn load(path: &Path) -> Result<FirmwareImage, BulbError> {
    let file = if path.is_dir() {
        path.join("app.bin")
    } else {
        path.to_owned()
    };
    // Match the iPhone import limit. Check before opening a pipe or device, and
    // bound the read too in case an ordinary file grows after the metadata check.
    const LIMIT: u64 = 8 * 1024 * 1024;
    let failed = |err| BulbError::Command(format!("can't read {}: {err}", file.display()));
    let metadata = fs::metadata(&file).map_err(failed)?;
    if !metadata.is_file() || metadata.len() > LIMIT {
        return Err(BulbError::Command(
            "expected a regular firmware file up to 8 MiB".into(),
        ));
    }
    let mut bytes = Vec::new();
    fs::File::open(&file)
        .map_err(failed)?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(failed)?;
    if bytes.len() as u64 > LIMIT {
        return Err(BulbError::Command("firmware file exceeds 8 MiB".into()));
    }
    let image = FirmwareImage::parse(bytes)?;
    // Reject a malformed descriptor before opening the key or contacting the bulb.
    firmware_version(image.version())?;
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bulb_client::{encode_hex, Console};
    use bulb_core::update::{UpdateOutcome, UpdatePhase, IMAGE_ID_LEN, NONCE_LEN};
    use sha2::{Digest, Sha256};

    struct Port {
        statuses: std::collections::VecDeque<UpdateStatus>,
        command: Vec<u8>,
        allow_writes: bool,
        write_status: UpdateStatus,
    }

    impl Write for Port {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.command.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if !self.allow_writes {
                assert_eq!(self.command, b"update\n", "expected only a status read");
            }
            Ok(())
        }
    }

    impl io::Read for Port {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let reply = if self.command == b"update\n" {
                encode_hex(&self.statuses.pop_front().unwrap().encode())
            } else {
                encode_hex(&self.write_status.encode())
            };
            self.command.clear();
            io::Read::read(&mut format!("OK update={reply}\n").as_bytes(), buf)
        }
    }

    #[tokio::test]
    async fn an_older_version_needs_permission_before_anything_is_sent() {
        let mut bytes = vec![0; 256];
        bytes[0] = 0xe9;
        bytes[12] = 5;
        bytes[48..53].copy_from_slice(b"0.9.0");
        bytes[80..95].copy_from_slice(b"bulb-fw-esp32c3");
        bytes.extend_from_slice(&Sha256::digest(&bytes));
        let image = FirmwareImage::parse(bytes).unwrap();
        let idle = UpdateStatus {
            phase: UpdatePhase::Idle,
            claimed: true,
            error: None,
            outcome: UpdateOutcome::None,
            received: 0,
            max_data: 103,
            slot: 1,
            fw_version: [0, 10, 0],
            nonce: [0; NONCE_LEN],
            image_id: [0; IMAGE_ID_LEN],
        };
        let port = |statuses, allow_writes| {
            Console::new(Port {
                statuses,
                command: vec![],
                allow_writes,
                write_status: idle,
            })
        };
        let busy = UpdateStatus {
            phase: UpdatePhase::Trial,
            ..idle
        };
        for (status, reason) in [(idle, "--allow-older"), (busy, "busy")] {
            let link = port([status].into(), false);
            let err = send_image(&link, &image, |_| panic!("unexpected signature"), false)
                .await
                .unwrap_err();
            assert!(err.to_string().contains(reason), "{err}");
        }

        let challenge = UpdateStatus {
            nonce: [1; NONCE_LEN],
            ..idle
        };
        let link = port([idle, challenge].into(), true);
        let sent = send_image(&link, &image, |_| [0; SIGNATURE_LEN], true)
            .await
            .unwrap();
        assert_eq!(sent, (idle, "from 0.10.0 to 0.9.0".into()));
    }

    #[test]
    fn checks_versions_before_sending() {
        let current = [0, 9, 1];
        for target in ["0.9.1", "0.10.0"] {
            assert_eq!(
                check_version(current, target, false).unwrap(),
                format!("from 0.9.1 to {target}")
            );
        }
        let error = check_version(current, "0.9.0", false)
            .unwrap_err()
            .to_string();
        for text in ["0.9.1", "0.9.0", "--allow-older"] {
            assert!(error.contains(text));
        }
        assert_eq!(
            check_version(current, "0.9.0", true).unwrap(),
            "from 0.9.1 to 0.9.0"
        );
        assert!(check_version(current, "0.9.1-rc.1", false).is_err());
        assert!(check_version(current, "0.9.1-rc.1", true).is_ok());
        for target in ["", "1.2", "256.0.0", "1.x.0", "0.9.1-", "01.0.0"] {
            assert!(check_version(current, target, true).is_err());
        }
    }
}
