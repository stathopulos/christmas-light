//! The bulb's serial console, for what only a cable may do: claiming a bulb.
//!
//! It also carries update messages, so that an update can be tried without Bluetooth.

use std::io::{ErrorKind, Read, Write};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;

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
    pub fn exec(&self, command: &str) -> Result<String, BulbError> {
        if command.contains(['\r', '\n']) {
            return Err(BulbError::Command(
                "expected one USB command without line breaks".into(),
            ));
        }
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
                Ok(0) => return Err(BulbError::Transport("the serial port closed".into())),
                Ok(n) => n,
                Err(err) if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                    continue
                }
                Err(err) => return Err(err.into()),
            };
            for &byte in &chunk[..n] {
                if byte != b'\n' {
                    line.push(byte);
                    continue;
                }
                // The firmware's log shares the port. Skip it.
                let text = String::from_utf8_lossy(&line).trim().to_owned();
                if let Some(reply) = text.strip_prefix("OK ") {
                    return Ok(reply.to_owned());
                }
                if let Some(reason) = text.strip_prefix("ERR ") {
                    return Err(BulbError::Command(reason.to_owned()));
                }
                line.clear();
            }
        }
        let word = command.split(' ').next().unwrap_or_default();
        Err(BulbError::Transport(format!(
            "the bulb didn't answer `{word}` over USB within {} s",
            REPLY_TIMEOUT.as_secs()
        )))
    }

    /// Public key of the bulb's owner in hex, or what the bulb says instead.
    pub fn owner(&self) -> Result<String, BulbError> {
        Ok(owner_reply(&self.exec("owner")?))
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
    reply.trim_start_matches("owner=").to_owned()
}

#[async_trait]
impl<S: Read + Write + Send> UpdateTransport for Console<S> {
    async fn write_update(&self, message: &[u8]) -> Result<(), BulbError> {
        self.exec(&format!("update {}", encode_hex(message)))
            .map(drop)
    }

    async fn read_update(&self) -> Result<Vec<u8>, BulbError> {
        let reply = self.exec("update")?;
        // The same in words follows the hex.
        let hex = reply.split_whitespace().next().unwrap_or_default();
        decode_hex(hex.trim_start_matches("update="))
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
        assert!(port("OK flash_saved seq=3\n").release().is_err());
    }
}
