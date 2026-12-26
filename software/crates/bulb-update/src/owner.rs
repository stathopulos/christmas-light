//! Import an existing password-protected OpenSSH Ed25519 key entirely in memory.
use bulb_core::update::SIGNATURE_LEN;
use ed25519_dalek::{Signer as _, SigningKey};
use ssh_key::private::PrivateKey;

#[derive(Debug, thiserror::Error)]
pub enum OwnerError {
    #[error("invalid OpenSSH private key")]
    Invalid,
    #[error("the key has no password")]
    Unencrypted,
    #[error("not an Ed25519 key")]
    WrongAlgorithm,
    #[error("wrong password or damaged key")]
    Decryption,
}

/// The encrypted file. The public key can be inspected before prompting.
pub struct OwnerFile {
    key: PrivateKey,
    public: [u8; 32],
}

impl TryFrom<PrivateKey> for OwnerFile {
    type Error = OwnerError;

    fn try_from(key: PrivateKey) -> Result<Self, OwnerError> {
        if !key.is_encrypted() {
            return Err(OwnerError::Unencrypted);
        }
        let public = key
            .public_key()
            .key_data()
            .ed25519()
            .ok_or(OwnerError::WrongAlgorithm)?
            .0;
        Ok(Self { key, public })
    }
}

impl OwnerFile {
    pub fn parse(bytes: &[u8]) -> Result<Self, OwnerError> {
        PrivateKey::from_openssh(bytes)
            .map_err(|_| OwnerError::Invalid)?
            .try_into()
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.public
    }

    /// Password derivation is CPU-intensive. Run off the UI thread.
    pub fn unlock(&self, password: &str) -> Result<OwnerSigner, OwnerError> {
        let key = self
            .key
            .decrypt(password)
            .map_err(|_| OwnerError::Decryption)?;
        let pair = key.key_data().ed25519().ok_or(OwnerError::WrongAlgorithm)?;
        let signing = SigningKey::from_bytes(&pair.private.to_bytes());
        if signing.verifying_key().to_bytes() != self.public {
            return Err(OwnerError::Invalid);
        }
        Ok(OwnerSigner(signing))
    }
}

/// Keep only for the update and its confirmation. Do not expose raw signing to scripts.
pub struct OwnerSigner(SigningKey);

impl OwnerSigner {
    pub fn sign(&self, bytes: &[u8]) -> [u8; SIGNATURE_LEN] {
        self.0.sign(bytes).to_bytes()
    }
}
