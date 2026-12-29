//! The bulb's serial console, for what only a cable may do: claiming a bulb.
//!
//! It also carries update messages, so that an update can be tried without Bluetooth.

use std::io::{ErrorKind, Read, Write};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bulb_core::update::UpdateStatus;

use crate::error::BulbError;
use crate::hex::{decode_hex, encode_hex};
use crate::update::UpdateTransport;

const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// Console over a serial port, or anything else that reads with a short timeout. Calls block.
pub struct Console<S>(Mutex<S>);

impl<S: Read + Write + Send> Console<S> {
    pub fn new(port: S) -> Self {
        Self(Mutex::new(port))
    }

    /// Run a command that answers with one `OK` or `ERR` line, and return what follows the word.
    /// Use a dedicated port. Owner and update commands ignore unrelated success lines.
    /// After a timeout, reopen and clear the port before making another request.
    pub fn exec(&self, command: &str) -> Result<String, BulbError> {
        if command.contains(['\r', '\n']) {
            return Err(BulbError::Command(
                "expected one USB command without line breaks".into(),
            ));
        }
        let word = command.split_whitespace().next().unwrap_or_default();
        let prefix = match word {
            "owner" => "owner=",
            "update" => "update=",
            _ => "",
        };
        let mut port = self
            .0
            .lock()
            .map_err(|_| BulbError::Transport("serial port lock poisoned".into()))?;
        port.write_all(format!("{command}\n").as_bytes())?;
        port.flush()?;

        let deadline = Instant::now() + REPLY_TIMEOUT;
        let mut line = Vec::new();
        let mut chunk = [0; 256];
        while Instant::now() < deadline {
            let n = match port.read(&mut chunk) {
                Ok(0) => {
                    return Err(std::io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "the serial port closed",
                    )
                    .into())
                }
                Ok(n) => n,
                Err(err) if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                    continue
                }
                Err(err) => return Err(err.into()),
            };
            for &byte in &chunk[..n] {
                if byte != b'\n' {
                    if line.len() >= 3072 {
                        return Err(BulbError::Transport("oversized USB console reply".into()));
                    }
                    line.push(byte);
                    continue;
                }
                // The firmware's log shares the port. Skip it.
                let text = String::from_utf8_lossy(&line).trim().to_owned();
                if let Some(reply) = text.strip_prefix("OK ") {
                    // Ignore unrelated success messages, including those in the
                    // same read as the real response. Never carry them to the next request.
                    if reply.starts_with(prefix) {
                        return Ok(reply.to_owned());
                    }
                }
                if let Some(reason) = text.strip_prefix("ERR ") {
                    if word == "update" {
                        if let Some(error) = update_reply(reason)
                            .ok()
                            .and_then(|raw| UpdateStatus::decode(&raw))
                            .and_then(|status| status.error)
                        {
                            return Err(BulbError::Update(error));
                        }
                    }
                    return Err(BulbError::Command(reason.to_owned()));
                }
                line.clear();
            }
        }
        Err(std::io::Error::new(
            ErrorKind::TimedOut,
            format!(
                "the bulb didn't answer `{word}` over USB within {} s",
                REPLY_TIMEOUT.as_secs()
            ),
        )
        .into())
    }

    /// Public key of the bulb's owner in hex, or what the bulb says instead.
    pub fn owner(&self) -> Result<String, BulbError> {
        let reply = self.exec("owner")?;
        let owner = owner_reply(&reply);
        if owner == "none"
            || owner == "damaged"
            || (owner.len() == 64 && owner.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            Ok(owner)
        } else {
            Err(BulbError::Transport("invalid USB owner reply".into()))
        }
    }

    /// Make `key` the only one that can sign updates. `replace` is needed if somebody else owns
    /// the bulb.
    pub fn claim(&self, key: &[u8; 32], replace: bool) -> Result<(), BulbError> {
        let key = encode_hex(key);
        let replace = if replace { " replace" } else { "" };
        let reply = self.exec(&format!("owner claim {key}{replace}"))?;
        if owner_reply(&reply) != key {
            return Err(BulbError::Command(format!("the bulb answered {reply}")));
        }
        Ok(())
    }

    pub fn release(&self) -> Result<(), BulbError> {
        let reply = self.exec("owner release")?;
        if reply != "owner=none" {
            return Err(BulbError::Command(format!(
                "owner release was not confirmed ({reply})"
            )));
        }
        Ok(())
    }
}

fn owner_reply(reply: &str) -> String {
    reply.strip_prefix("owner=").unwrap_or_default().to_owned()
}

fn update_reply(reply: &str) -> Result<Vec<u8>, BulbError> {
    // A plain status query adds a human-readable summary after the hex.
    let hex = reply
        .strip_prefix("update=")
        .and_then(|s| s.split_whitespace().next())
        .ok_or_else(|| BulbError::Transport("missing USB update status".into()))?;
    decode_hex(hex)
}

#[async_trait]
impl<S: Read + Write + Send> UpdateTransport for Console<S> {
    async fn write_update(&self, message: &[u8]) -> Result<(), BulbError> {
        let reply = self.exec(&format!("update {}", encode_hex(message)))?;
        UpdateStatus::decode(&update_reply(&reply)?)
            .ok_or_else(|| BulbError::Transport("invalid USB update acknowledgement".into()))?;
        Ok(())
    }

    async fn read_update(&self) -> Result<Vec<u8>, BulbError> {
        update_reply(&self.exec("update")?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_release_requires_its_own_confirmation() {
        let port = |reply: &str| {
            let mut data = vec![0; "owner release\n".len()];
            data.extend_from_slice(reply.as_bytes());
            Console::new(std::io::Cursor::new(data))
        };
        let console = port("OK owner=none\n");
        assert!(console.exec("owner\nowner release").is_err());
        console.release().unwrap();
        assert!(matches!(
            port("OK flash_saved seq=3\n").release(),
            Err(BulbError::Io(err)) if err.kind() == ErrorKind::UnexpectedEof
        ));
        port("OK flash_saved seq=3\nOK owner=none\n")
            .release()
            .unwrap();
        assert!(port("OK flash_saved seq=3\nERR owner=damaged\n")
            .release()
            .is_err());
    }
}
