//! Stops Bluetooth messages that would crash the firmware.
//!
//! `trouble-host` 0.7 reads the fields of an ATT message without checking that they are there, and
//! panics when one is missing. Anyone in range can connect and send such a message. The bulb would
//! freeze until its watchdog restarts it.

use bt_hci::data::{AclPacket, AclPacketBoundary};
use bt_hci::transport::Transport;
use bt_hci::{ControllerToHostPacket, HostToControllerPacket};
use embedded_io::ErrorType;

/// Shortest valid length of an ATT message, by its opcode.
const fn shortest_att_message(opcode: u8) -> usize {
    match opcode {
        // Find By Type Value.
        0x06 => 7,
        // Error, Find Information, Read By Type, Read Blob, Read By Group Type and Prepare Write.
        0x01 | 0x04 | 0x08 | 0x0C | 0x10 | 0x16 => 5,
        // Exchange MTU, Read, Write, Read Multiple Variable and Write Command.
        0x02 | 0x0A | 0x12 | 0x20 | 0x52 => 3,
        // Execute Write.
        0x18 => 2,
        _ => 1,
    }
}

fn is_malformed(packet: &AclPacket) -> bool {
    const ATT_CHANNEL: [u8; 2] = [4, 0];
    if packet.boundary_flag() != AclPacketBoundary::FirstFlushable {
        return false;
    }
    match *packet.data() {
        [len_lo, len_hi, cid_lo, cid_hi, ref message @ ..] if [cid_lo, cid_hi] == ATT_CHANNEL => {
            let len = usize::from(u16::from_le_bytes([len_lo, len_hi]));
            match message.first() {
                // It also miscounts a 128-bit group type, which no client uses.
                Some(0x10) if len == 21 => true,
                Some(&opcode) => len < shortest_att_message(opcode),
                None => true,
            }
        }
        _ => false,
    }
}

/// An HCI transport that keeps malformed messages from the host.
pub struct CheckedTransport<T>(pub T);

impl<T: ErrorType> ErrorType for CheckedTransport<T> {
    type Error = T::Error;
}

impl<T: Transport> Transport for CheckedTransport<T> {
    async fn read<'a>(&self, rx: &'a mut [u8]) -> Result<ControllerToHostPacket<'a>, Self::Error> {
        Ok(match self.0.read(rx).await? {
            // The host ignores a packet without a header.
            ControllerToHostPacket::Acl(acl) if is_malformed(&acl) => {
                let (handle, boundary) = (acl.handle(), acl.boundary_flag());
                let empty = AclPacket::new(handle, boundary, acl.broadcast_flag(), &[]);
                ControllerToHostPacket::Acl(empty)
            }
            packet => packet,
        })
    }

    async fn write<P: HostToControllerPacket>(&self, packet: &P) -> Result<(), Self::Error> {
        self.0.write(packet).await
    }
}
