//! `bulb owner`: decide over USB who can update a bulb, and keep that person's private key.
//!
//! The key is an OpenSSH Ed25519 key in a file, encrypted with a password. The bulb only ever
//! gets the public half.

use std::fs::OpenOptions;
use std::io::{self, ErrorKind, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bulb_client::{encode_hex, BulbError, Console};
use bulb_core::update::SIGNATURE_LEN;
use clap::{Args, Subcommand};
use ed25519_dalek::{Signer as _, SigningKey};
use serialport::{ClearBuffer, SerialPort, SerialPortType};
use ssh_key::private::{Ed25519Keypair, KeypairData, PrivateKey};
use ssh_key::{Cipher, Kdf, LineEnding};

/// Cost of guessing the password of a stolen key file. Unlocking takes about a second.
const KDF_ROUNDS: u32 = 200;
const MIN_PASSWORD_LEN: usize = 8;
/// USB IDs of the ESP32-C3's built-in serial port.
const ESP32C3_USB: (u16, u16) = (0x303A, 0x1001);

pub type UsbConsole = Console<Box<dyn SerialPort>>;

#[derive(Debug, Args)]
pub struct KeyArg {
    /// Your private key file [default: ~/.christmas-bulb-owner.key].
    #[arg(long, value_name = "FILE")]
    key: Option<PathBuf>,
}

impl KeyArg {
    pub fn path(&self) -> Result<PathBuf, BulbError> {
        match &self.key {
            Some(path) => Ok(path.clone()),
            None => std::env::home_dir()
                .map(|home| home.join(".christmas-bulb-owner.key"))
                .ok_or_else(|| {
                    BulbError::Command("can't find your home directory; pass --key <FILE>".into())
                }),
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum OwnerCommand {
    /// Become the only one who can update this bulb over Bluetooth.
    ///
    /// The first claim creates your key and asks for a password. Later ones use the same key, so
    /// it works for all your bulbs.
    Claim {
        #[command(flatten)]
        key: KeyArg,
        /// Take over a bulb that another key owns, such as one you lost.
        #[arg(long)]
        replace: bool,
    },
    /// Show who owns this bulb.
    Status {
        #[command(flatten)]
        key: KeyArg,
    },
    /// Give the bulb up, before you pass it on. Nobody can update it until it is claimed again.
    Release,
}

/// Run an owner command on the bulb at `port` and return what to tell the user.
pub fn run(command: &OwnerCommand, port: Option<&str>) -> Result<String, BulbError> {
    let console = open_port(port)?;
    match command {
        OwnerCommand::Claim { key, replace } => claim(&console, &key.path()?, *replace),
        OwnerCommand::Status { key } => status(&console, &key.path()?),
        OwnerCommand::Release => {
            console.release()?;
            Ok("Nobody owns this bulb now, so it refuses updates over Bluetooth.".into())
        }
    }
}

fn claim<S: Read + Write + Send>(
    console: &Console<S>,
    path: &Path,
    replace: bool,
) -> Result<String, BulbError> {
    let known = path.exists().then(|| public_key(path)).transpose()?;
    // Check before creating a key that would then not be used.
    let owner = console.owner()?;
    let ours = known.is_some_and(|key| owner == encode_hex(&key));
    if !ours && !replace && !["none", "damaged"].contains(&owner.as_str()) {
        return Err(BulbError::Command(
            "another key owns this bulb. Add --replace to take it over".into(),
        ));
    }
    let (key, note) = match known {
        Some(key) => (key, ""),
        None => {
            create_key(path, &new_password()?, KDF_ROUNDS)?;
            let note = "\nKeep a copy of that file and remember its password. Without them you \
                        have to claim the bulb again over USB.";
            (public_key(path)?, note)
        }
    };
    console.claim(&key, replace)?;
    Ok(format!(
        "You own this bulb now. It only takes Bluetooth updates signed with {}.{note}",
        path.display()
    ))
}

fn status<S: Read + Write + Send>(console: &Console<S>, path: &Path) -> Result<String, BulbError> {
    let owner = console.owner()?;
    Ok(match owner.as_str() {
        "none" => "Nobody owns this bulb, so it refuses updates over Bluetooth.".into(),
        "damaged" => "The owner's record is damaged, so this bulb refuses updates over \
                      Bluetooth. Claim it again."
            .into(),
        _ if path.exists() && encode_hex(&public_key(path)?) == owner => {
            format!("You own this bulb, with the key in {}.", path.display())
        }
        _ => format!("Another key owns this bulb: {owner}"),
    })
}

/// Open `port`, or the only connected bulb.
pub fn open_port(port: Option<&str>) -> Result<UsbConsole, BulbError> {
    let path = match port {
        Some(path) => path.to_owned(),
        None => find_port()?,
    };
    let failed = |err| BulbError::Transport(format!("can't open {path}: {err}"));
    // USB ignores the baud rate.
    let mut port = serialport::new(&path, 115_200)
        .timeout(Duration::from_millis(100))
        .open()
        .map_err(failed)?;
    port.clear(ClearBuffer::Input).map_err(failed)?;
    // End whatever was typed before, then drain any reply until the port goes quiet.
    port.write_all(b"\n")?;
    port.flush()?;
    drain_quiet(&mut *port, Duration::from_millis(150))?;
    Ok(Console::new(port))
}

/// Discard unread bytes (for example an `ERR` triggered by flushing a partial prior line) until
/// the serial port times out or `max_wait` elapses.
fn drain_quiet(port: &mut dyn Read, max_wait: Duration) -> Result<(), BulbError> {
    let deadline = Instant::now() + max_wait;
    let mut buf = [0u8; 256];
    while Instant::now() < deadline {
        match port.read(&mut buf) {
            Ok(0) => break,
            Ok(_) => continue,
            Err(err) if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => break,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn find_port() -> Result<String, BulbError> {
    let ports = serialport::available_ports()
        .map_err(|err| BulbError::Transport(format!("can't list the serial ports: {err}")))?;
    let mut bulbs: Vec<_> = ports
        .into_iter()
        .filter(|port| {
            matches!(&port.port_type, SerialPortType::UsbPort(usb) if (usb.vid, usb.pid) == ESP32C3_USB)
        })
        .map(|port| port.port_name)
        // macOS lists each port twice.
        .filter(|name| !name.starts_with("/dev/tty."))
        .collect();
    match bulbs.len() {
        0 => Err(BulbError::DeviceNotFound(
            "connect the bulb over USB, or name its serial port with --port".into(),
        )),
        1 => Ok(bulbs.remove(0)),
        _ => Err(BulbError::DeviceNotFound(format!(
            "several boards are connected. Choose one with --port: {}",
            bulbs.join(", ")
        ))),
    }
}

fn key_error(path: &Path, err: impl std::fmt::Display) -> BulbError {
    BulbError::Command(format!("{}: {err}", path.display()))
}

fn read_key(path: &Path) -> Result<PrivateKey, BulbError> {
    PrivateKey::read_openssh_file(path).map_err(|err| key_error(path, err))
}

/// The public half of a password-protected Ed25519 key, which needs no password to read.
fn public_key(path: &Path) -> Result<[u8; 32], BulbError> {
    let key = read_key(path)?;
    if !key.is_encrypted() {
        return Err(key_error(path, "the key has no password"));
    }
    key.public_key()
        .key_data()
        .ed25519()
        .map(|key| key.0)
        .ok_or_else(|| key_error(path, "not an Ed25519 key"))
}

/// Make a new key and save it encrypted. Never replaces a file.
fn create_key(path: &Path, password: &str, rounds: u32) -> Result<(), BulbError> {
    let random = |out: &mut [u8]| {
        getrandom::fill(out).map_err(|err| BulbError::Command(format!("no random numbers: {err}")))
    };
    let (mut seed, mut salt, mut check) = ([0; 32], vec![0; 16], [0; 4]);
    random(&mut seed)?;
    random(&mut salt)?;
    random(&mut check)?;
    let kdf = Kdf::Bcrypt { salt, rounds };
    let pair = KeypairData::from(Ed25519Keypair::from_seed(&seed));
    let encrypted = PrivateKey::new(pair, "christmas-bulb owner")
        .and_then(|key| {
            let check = u32::from_ne_bytes(check);
            key.encrypt_with(Cipher::Aes256Ctr, kdf, check, password)
        })
        .and_then(|key| key.to_openssh(LineEnding::LF))
        .map_err(|err| key_error(path, err))?;

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path).map_err(|err| key_error(path, err))?;
    file.write_all(encrypted.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

/// A decrypted key that can sign updates.
pub struct Signer(SigningKey);

impl Signer {
    /// Ask for the password of the key at `path`.
    pub fn unlock(path: &Path) -> Result<Self, BulbError> {
        if !path.exists() {
            return Err(key_error(
                path,
                "no such key. Claim the bulb with `bulb owner claim`, or copy your key here",
            ));
        }
        public_key(path)?;
        let password = read_password(&format!("Password for {}: ", path.display()))?;
        Self::unlock_with(path, &password)
    }

    fn unlock_with(path: &Path, password: &str) -> Result<Self, BulbError> {
        let key = read_key(path)?.decrypt(password).map_err(|err| match err {
            ssh_key::Error::Decrypted => key_error(path, "the key has no password"),
            _ => key_error(path, "wrong password"),
        })?;
        let pair = key.key_data().ed25519();
        let pair = pair.ok_or_else(|| key_error(path, "not an Ed25519 key"))?;
        Ok(Self(SigningKey::from_bytes(&pair.private.to_bytes())))
    }

    pub fn sign(&self, bytes: &[u8]) -> [u8; SIGNATURE_LEN] {
        self.0.sign(bytes).to_bytes()
    }
}

/// Prompt without showing the password. A script can pipe it in instead.
fn read_password(prompt: &str) -> Result<String, BulbError> {
    if io::stdin().is_terminal() {
        return Ok(rpassword::prompt_password(prompt)?);
    }
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

fn new_password() -> Result<String, BulbError> {
    let password = read_password("Choose a password for your new owner key: ")?;
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(BulbError::Command(format!(
            "the password needs at least {MIN_PASSWORD_LEN} characters"
        )));
    }
    if read_password("Repeat the password: ")? != password {
        return Err(BulbError::Command("the passwords differ".into()));
    }
    Ok(password)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_saved_encrypted_and_opens_with_its_password() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owner.key");
        create_key(&path, "correct horse", 1).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----"));
        assert!(read_key(&path).unwrap().is_encrypted());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        assert!(Signer::unlock_with(&path, "correct hors").is_err());
        let signer = Signer::unlock_with(&path, "correct horse").unwrap();
        let signature = ed25519_dalek::Signature::from_bytes(&signer.sign(b"update"));
        let key = ed25519_dalek::VerifyingKey::from_bytes(&public_key(&path).unwrap()).unwrap();
        key.verify_strict(b"update", &signature).unwrap();
        key.verify_strict(b"other", &signature).unwrap_err();

        // A second claim must never replace the key of the first.
        create_key(&path, "another one", 1).unwrap_err();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

        // Unencrypted keys are rejected before claiming (not only later during `bulb update`).
        let unencrypted_path = dir.path().join("plain.key");
        let plain = PrivateKey::new(
            KeypairData::from(Ed25519Keypair::from_seed(&[3u8; 32])),
            "plain",
        )
        .unwrap()
        .to_openssh(LineEnding::LF)
        .unwrap();
        std::fs::write(&unencrypted_path, plain.as_bytes()).unwrap();
        let err = public_key(&unencrypted_path).unwrap_err().to_string();
        assert!(err.contains("no password"), "{err}");
    }

    #[test]
    fn drain_quiet_discards_pending_reply_and_stops_on_timeout() {
        struct PendingThenQuiet {
            chunks: std::collections::VecDeque<io::Result<Vec<u8>>>,
        }
        impl Read for PendingThenQuiet {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                match self.chunks.pop_front() {
                    Some(Ok(bytes)) => {
                        let n = bytes.len().min(buf.len());
                        buf[..n].copy_from_slice(&bytes[..n]);
                        Ok(n)
                    }
                    Some(Err(err)) => Err(err),
                    None => Err(io::Error::new(ErrorKind::TimedOut, "quiet")),
                }
            }
        }
        let mut port = PendingThenQuiet {
            chunks: [
                Ok(b"ERR unknown command\n".to_vec()),
                Err(io::Error::new(ErrorKind::TimedOut, "quiet")),
                Ok(b"OK owner=none\n".to_vec()),
            ]
            .into(),
        };
        drain_quiet(&mut port, Duration::from_millis(150)).unwrap();
        // Stopped at the timeout, leaving subsequent replies intact.
        assert_eq!(port.chunks.len(), 1);
    }
}
