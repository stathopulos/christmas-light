//! Firmware updates over Bluetooth: the messages of the update characteristic and the bytes that a
//! bulb's owner signs. `docs/protocol.md` describes the exchange.
//!
//! The same messages travel in hex over the serial console, for tests and a bulb on a cable.

use core::fmt;

/// Update characteristic (Read / Write). Older apps ignore it.
pub const CHAR_UPDATE_UUID: &str = "c1050006-b01b-4c48-9a54-786d61730001";
pub const CHAR_UPDATE_UUID_BYTES: [u8; 16] = [
    0xc1, 0x05, 0x00, 0x06, 0xb0, 0x1b, 0x4c, 0x48, 0x9a, 0x54, 0x78, 0x6d, 0x61, 0x73, 0x00, 0x01,
];
/// Leading byte of every update message.
pub const UPDATE_VERSION: u8 = 1;

pub const NONCE_LEN: usize = 16;
pub const DIGEST_LEN: usize = 32;
pub const PUBLIC_KEY_LEN: usize = 32;
pub const SIGNATURE_LEN: usize = 64;
/// Leading bytes of an image's SHA-256 that name it in [`UpdateStatus::image_id`].
pub const IMAGE_ID_LEN: usize = 20;

/// Longest update message: one Bluetooth packet.
pub const MAX_UPDATE_LEN: usize = 244;
/// Bytes of an [`UpdateRequest::Data`] message before its data.
pub const DATA_HEADER_LEN: usize = 6;
/// Encoded size of [`UpdateRequest::Begin`], the longest message that cannot be split.
pub const BEGIN_LEN: usize = 2 + IMAGE_INFO_LEN + SIGNATURE_LEN;
/// Encoded size of [`UpdateRequest::Confirm`].
pub const CONFIRM_LEN: usize = 2 + SIGNATURE_LEN;
/// Encoded size of [`UpdateStatus`].
pub const UPDATE_STATUS_LEN: usize = 52;

const SIGNED_CONTEXT: &[u8; 24] = b"christmas-bulb/update/v1";
const CONFIRM_CONTEXT: &[u8; 25] = b"christmas-bulb/confirm/v1";
/// Encoded size of [`ImageInfo`].
const IMAGE_INFO_LEN: usize = 4 + DIGEST_LEN;
pub const SIGNED_LEN: usize = SIGNED_CONTEXT.len() + NONCE_LEN + IMAGE_INFO_LEN;
pub const CONFIRM_SIGNED_LEN: usize = CONFIRM_CONTEXT.len() + NONCE_LEN + IMAGE_ID_LEN;

/// The firmware image that a sender offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageInfo {
    pub len: u32,
    /// SHA-256 of the whole image.
    pub digest: [u8; DIGEST_LEN],
}

impl ImageInfo {
    fn encode(&self) -> [u8; IMAGE_INFO_LEN] {
        let mut out = [0; IMAGE_INFO_LEN];
        out[..4].copy_from_slice(&self.len.to_le_bytes());
        out[4..].copy_from_slice(&self.digest);
        out
    }

    pub fn id(&self) -> [u8; IMAGE_ID_LEN] {
        let mut id = [0; IMAGE_ID_LEN];
        id.copy_from_slice(&self.digest[..IMAGE_ID_LEN]);
        id
    }

    /// The bytes that the owner signs. `nonce` comes from the bulb and works once, so a recorded
    /// signature cannot install the same image again.
    pub fn signed_bytes(&self, nonce: &[u8; NONCE_LEN]) -> [u8; SIGNED_LEN] {
        let mut out = [0; SIGNED_LEN];
        let (context, rest) = out.split_at_mut(SIGNED_CONTEXT.len());
        context.copy_from_slice(SIGNED_CONTEXT);
        rest[..NONCE_LEN].copy_from_slice(nonce);
        rest[NONCE_LEN..].copy_from_slice(&self.encode());
        out
    }

    /// The bytes that the owner signs to confirm this image on trial.
    pub fn confirm_signed_bytes(&self, nonce: &[u8; NONCE_LEN]) -> [u8; CONFIRM_SIGNED_LEN] {
        confirm_signed_bytes(nonce, &self.id())
    }
}

/// The bytes that the owner signs to confirm a trial image. `nonce` comes from the bulb and works
/// once, proving the new firmware can still verify the owner's key before committing the slot.
pub fn confirm_signed_bytes(
    nonce: &[u8; NONCE_LEN],
    image_id: &[u8; IMAGE_ID_LEN],
) -> [u8; CONFIRM_SIGNED_LEN] {
    let mut out = [0; CONFIRM_SIGNED_LEN];
    let (context, rest) = out.split_at_mut(CONFIRM_CONTEXT.len());
    context.copy_from_slice(CONFIRM_CONTEXT);
    rest[..NONCE_LEN].copy_from_slice(nonce);
    rest[NONCE_LEN..].copy_from_slice(image_id);
    out
}

/// What a sender writes to the bulb.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateRequest<'a> {
    /// Start over and make a new nonce for [`Self::Begin`].
    Challenge,
    /// Offer an image. The bulb erases nothing until it has checked the signature.
    Begin {
        image: ImageInfo,
        signature: &'a [u8; SIGNATURE_LEN],
    },
    /// The next bytes of the image, in order and in multiples of four.
    Data { offset: u32, bytes: &'a [u8] },
    /// Check the complete image, then restart into it.
    Install,
    /// The new firmware works, so keep it. Signed by the owner over [`confirm_signed_bytes`].
    Confirm { signature: &'a [u8; SIGNATURE_LEN] },
    /// Drop the transfer.
    Cancel,
}

impl<'a> UpdateRequest<'a> {
    /// Encode into `out` and return the length, or `None` if it doesn't fit.
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        let mut len = 0;
        let mut put = |bytes: &[u8]| {
            out.get_mut(len..len + bytes.len())?.copy_from_slice(bytes);
            len += bytes.len();
            Some(())
        };
        match self {
            Self::Challenge => put(&[UPDATE_VERSION, 1])?,
            Self::Begin { image, signature } => {
                put(&[UPDATE_VERSION, 2])?;
                put(&image.encode())?;
                put(signature.as_slice())?;
            }
            Self::Data { offset, bytes } => {
                put(&[UPDATE_VERSION, 3])?;
                put(&offset.to_le_bytes())?;
                put(bytes)?;
            }
            Self::Install => put(&[UPDATE_VERSION, 4])?,
            Self::Confirm { signature } => {
                put(&[UPDATE_VERSION, 5])?;
                put(signature.as_slice())?;
            }
            Self::Cancel => put(&[UPDATE_VERSION, 6])?,
        }
        Some(len)
    }

    pub fn decode(raw: &'a [u8]) -> Option<Self> {
        let (&[UPDATE_VERSION, op], body) = raw.split_first_chunk()? else {
            return None;
        };
        Some(match (op, body) {
            (1, []) => Self::Challenge,
            (2, _) => {
                let (len, rest) = body.split_first_chunk()?;
                let (digest, signature) = rest.split_first_chunk()?;
                Self::Begin {
                    image: ImageInfo {
                        len: u32::from_le_bytes(*len),
                        digest: *digest,
                    },
                    signature: signature.try_into().ok()?,
                }
            }
            (3, _) => {
                let (offset, bytes) = body.split_first_chunk()?;
                Self::Data {
                    offset: u32::from_le_bytes(*offset),
                    bytes,
                }
            }
            (4, []) => Self::Install,
            (5, _) => Self::Confirm {
                signature: body.try_into().ok()?,
            },
            (6, []) => Self::Cancel,
            _ => return None,
        })
    }
}

macro_rules! byte_enum {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident = $value:literal,)+ }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[repr(u8)]
        pub enum $name { $($(#[$vmeta])* $variant = $value,)+ }

        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            fn from_byte(byte: u8) -> Option<Self> {
                Self::ALL.iter().copied().find(|value| *value as u8 == byte)
            }
        }
    };
}

byte_enum! {
    /// Where an update stands.
    UpdatePhase {
        Idle = 0,
        /// Taking image data.
        Receiving = 1,
        /// The image is installed and the bulb is about to restart into it.
        Restarting = 2,
        /// Running a new image that nobody has confirmed. A restart returns to the previous one.
        Trial = 3,
    }
}

byte_enum! {
    /// How the most recent update ended.
    UpdateOutcome {
        None = 0,
        /// The running image arrived as an update and was confirmed.
        Kept = 1,
        /// The image did not prove itself, so the bulb went back to the previous one.
        RolledBack = 2,
    }
}

byte_enum! {
    /// Why the bulb refused the last request.
    UpdateError {
        /// The flash layout has no second slot, or the bootloader cannot return to the old image.
        Unsupported = 1,
        /// Nobody has claimed this bulb over USB, so nobody can update it.
        Unclaimed = 2,
        /// The signature is not from the owner's key, or it is for an older nonce.
        BadSignature = 3,
        LowBattery = 4,
        /// Another connection is updating the bulb, or a new image is still on trial.
        Busy = 5,
        /// Too large, or not firmware for this chip.
        WrongImage = 6,
        /// The message was out of order.
        OutOfOrder = 7,
        /// The received image does not match its signed digest.
        Corrupt = 8,
        /// The flash chip reported an error.
        Flash = 9,
        /// The message could not be read.
        Malformed = 10,
    }
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unsupported => {
                "the installed bootloader or flash layout can't undo an update. Install the \
                 firmware over USB once"
            }
            Self::Unclaimed => "nobody owns this bulb. Claim it over USB first",
            Self::BadSignature => "the signature isn't from this bulb's owner",
            Self::LowBattery => "the battery is too low. Charge the bulb first",
            Self::Busy => "the bulb is busy with another update",
            Self::WrongImage => "the image is too large or isn't bulb firmware",
            Self::OutOfOrder => "the update messages arrived out of order",
            Self::Corrupt => "the image was damaged on the way",
            Self::Flash => "the bulb couldn't write its flash",
            Self::Malformed => "the bulb couldn't read the message",
        })
    }
}

/// What the bulb reports when the update characteristic is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateStatus {
    pub phase: UpdatePhase,
    pub claimed: bool,
    /// Why the last request was refused. Cleared by the next one that is accepted.
    pub error: Option<UpdateError>,
    pub outcome: UpdateOutcome,
    /// Image bytes received so far, which is the offset the next data must have.
    pub received: u32,
    /// Most image bytes that fit in one message on this connection.
    pub max_data: u8,
    /// App slot that is running, 0 or 1.
    pub slot: u8,
    pub fw_version: [u8; 3],
    /// All zeros unless [`UpdateRequest::Challenge`] just made one.
    pub nonce: [u8; NONCE_LEN],
    /// The image that `phase` and `outcome` are about.
    pub image_id: [u8; IMAGE_ID_LEN],
}

impl UpdateStatus {
    pub fn encode(&self) -> [u8; UPDATE_STATUS_LEN] {
        let mut out = [0; UPDATE_STATUS_LEN];
        out[0] = UPDATE_VERSION;
        out[1] = self.phase as u8;
        out[2] = u8::from(self.claimed);
        out[3] = self.error.map_or(0, |error| error as u8);
        out[4..8].copy_from_slice(&self.received.to_le_bytes());
        out[8] = self.outcome as u8;
        out[9] = self.max_data;
        out[10] = self.slot;
        out[11..14].copy_from_slice(&self.fw_version);
        out[16..32].copy_from_slice(&self.nonce);
        out[32..].copy_from_slice(&self.image_id);
        out
    }

    /// Later versions of the bulb may append fields.
    pub fn decode(raw: &[u8]) -> Option<Self> {
        let raw: &[u8; UPDATE_STATUS_LEN] = raw.first_chunk()?;
        if raw[0] != UPDATE_VERSION {
            return None;
        }
        Some(Self {
            phase: UpdatePhase::from_byte(raw[1])?,
            claimed: raw[2] & 1 != 0,
            error: match raw[3] {
                0 => None,
                code => Some(UpdateError::from_byte(code)?),
            },
            outcome: UpdateOutcome::from_byte(raw[8])?,
            received: u32::from_le_bytes(*raw[4..].first_chunk()?),
            max_data: raw[9],
            slot: raw[10],
            fw_version: *raw[11..].first_chunk()?,
            nonce: *raw[16..].first_chunk()?,
            image_id: *raw[32..].first_chunk()?,
        })
    }
}
