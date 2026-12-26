//! A Bluetooth client that knows only the ATT protocol (Core Specification Vol 3 Part F) and the
//! UUIDs from `bulb-core`, like the phones and computers that control the bulb.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bulb_client::update::UpdateTransport;
use bulb_client::{BulbDeviceInfo, BulbError, BulbTransport, TransportKind};
use bulb_core::update::CHAR_UPDATE_UUID;
use bulb_core::{
    encode_command, Command, CHAR_COMMAND_UUID, CHAR_FRAME_UUID, CHAR_STATE_UUID,
    CHAR_TELEMETRY_UUID, MAX_PACKET_LEN, SERVICE_UUID,
};
use embassy_time::{with_timeout, Duration};

use crate::radio::{self, Address, Advertisement, Radio};

const ATT_CHANNEL: u16 = 4;
/// A client gives up on the connection when a response takes longer.
const ATT_TIMEOUT: Duration = Duration::from_secs(30);

const ERROR: u8 = 0x01;
const EXCHANGE_MTU: u8 = 0x02;
const FIND_INFORMATION: u8 = 0x04;
const READ_BY_TYPE: u8 = 0x08;
const READ: u8 = 0x0A;
const READ_BLOB: u8 = 0x0C;
const READ_BY_GROUP_TYPE: u8 = 0x10;
const WRITE: u8 = 0x12;
const NOTIFICATION: u8 = 0x1B;
const WRITE_COMMAND: u8 = 0x52;

pub const ATTRIBUTE_NOT_FOUND: u8 = 0x0A;

const PRIMARY_SERVICE: [u8; 2] = 0x2800u16.to_le_bytes();
const CHARACTERISTIC: [u8; 2] = 0x2803u16.to_le_bytes();
const NOTIFICATION_SETTINGS: [u8; 2] = 0x2902u16.to_le_bytes();

/// Characteristic properties.
pub const CAN_READ: u8 = 0x02;
pub const CAN_WRITE_WITHOUT_RESPONSE: u8 = 0x04;
pub const CAN_WRITE: u8 = 0x08;
pub const CAN_NOTIFY: u8 = 0x10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttError {
    /// The bulb answered with this error code.
    Rejected(u8),
    Timeout,
    Disconnected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Characteristic {
    /// In the text form of `bulb-core`, or four digits for a standard one.
    pub uuid: String,
    pub properties: u8,
    pub handle: u16,
    /// Where to turn notifications on.
    pub settings: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    pub uuid: String,
    pub characteristics: Vec<Characteristic>,
}

/// The characteristics of the bulb service.
#[derive(Debug, Clone)]
pub struct Bulb {
    pub command: Characteristic,
    pub state: Characteristic,
    pub telemetry: Characteristic,
    pub frame: Characteristic,
    pub update: Characteristic,
}

pub struct Client {
    radio: Arc<Radio>,
    address: Address,
    mtu: Mutex<usize>,
    notifications: Mutex<VecDeque<(u16, Vec<u8>)>>,
}

fn uuid_text(little_endian: &[u8]) -> String {
    let hex: String = little_endian
        .iter()
        .rev()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    match hex.len() {
        32 => [
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..],
        ]
        .join("-"),
        _ => hex,
    }
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

pub fn encoded(command: &Command) -> Vec<u8> {
    let mut packet = [0; MAX_PACKET_LEN];
    let len = encode_command(command, &mut packet).expect("a valid command");
    packet[..len].to_vec()
}

/// Whole L2CAP packet around an ATT message.
pub fn att_packet(message: &[u8]) -> Vec<u8> {
    let mut packet = (message.len() as u16).to_le_bytes().to_vec();
    packet.extend(ATT_CHANNEL.to_le_bytes());
    packet.extend(message);
    packet
}

impl Client {
    pub fn new(radio: Arc<Radio>, id: u8) -> Self {
        Self {
            radio,
            // The two top bits mark a static random address.
            address: [id, 0, 0, 0, 0, 0xC0],
            mtu: Mutex::new(23),
            notifications: Mutex::default(),
        }
    }

    pub async fn scan(&self, limit: Duration) -> Option<Advertisement> {
        with_timeout(limit, self.radio.next_advertisement())
            .await
            .ok()
    }

    /// Connect and leave every setting at its default.
    pub async fn connect(&self) {
        *self.mtu.lock().unwrap() = 23;
        self.notifications.lock().unwrap().clear();
        with_timeout(Duration::from_secs(5), self.radio.connect(self.address))
            .await
            .expect("the bulb is not advertising");
    }

    pub fn connect_at_the_last_moment(&self) {
        self.radio.connect_at_the_last_moment(self.address);
    }

    /// Connect like a phone, which agrees on longer packets first and then looks for the bulb's
    /// characteristics and turns on their notifications.
    pub async fn connect_and_subscribe(&self) -> Bulb {
        self.connect().await;
        self.tune_link();
        self.exchange_mtu(517).await.unwrap();
        let bulb = self.find_bulb().await;
        for characteristic in [&bulb.state, &bulb.telemetry, &bulb.frame] {
            self.subscribe(characteristic).await.unwrap();
        }
        bulb
    }

    pub fn is_connected(&self) -> bool {
        self.radio.is_connected(self.address)
    }

    pub fn disconnect(&self) {
        self.radio.disconnect(self.address);
    }

    pub fn fail(&self) {
        self.radio.fail(self.address);
    }

    pub fn tune_link(&self) {
        self.radio.tune_link(self.address);
    }

    pub fn go_deaf(&self) {
        self.radio.go_deaf(self.address);
    }

    pub fn intrude(&self) {
        self.radio.intrude(self.address);
    }

    pub fn set_packets_per_event(&self, packets: usize) {
        self.radio.set_packets_per_event(self.address, packets);
    }

    pub fn vanish(&self) {
        self.radio.vanish(self.address);
    }

    pub fn send(&self, message: &[u8]) {
        self.radio.send(self.address, &att_packet(message));
    }

    /// Take the next message from the bulb. Stores a notification and returns a response.
    async fn receive(&self) -> Result<Option<Vec<u8>>, AttError> {
        let packet = with_timeout(ATT_TIMEOUT, self.radio.receive(self.address))
            .await
            .map_err(|_| AttError::Timeout)?
            .ok_or(AttError::Disconnected)?;
        assert_eq!(u16_at(&packet, 2), ATT_CHANNEL);
        let message = &packet[4..];
        assert!(
            message.len() <= *self.mtu.lock().unwrap(),
            "longer than the MTU"
        );
        if message[0] != NOTIFICATION {
            return Ok(Some(message.to_vec()));
        }
        let notification = (u16_at(message, 1), message[3..].to_vec());
        self.notifications.lock().unwrap().push_back(notification);
        Ok(None)
    }

    /// Send bytes that need not be a proper packet.
    pub fn send_in_parts(&self, parts: &[&[u8]]) {
        self.radio
            .send_in_parts(self.address, parts.iter().copied());
    }

    pub async fn request(&self, message: &[u8]) -> Result<Vec<u8>, AttError> {
        self.send(message);
        loop {
            let Some(response) = self.receive().await? else {
                continue;
            };
            match response[..] {
                [ERROR, request, _, _, code] if request == message[0] => {
                    return Err(AttError::Rejected(code));
                }
                [opcode, ref body @ ..] if opcode == message[0] + 1 => return Ok(body.to_vec()),
                _ => panic!("{message:02x?} got the unrelated response {response:02x?}"),
            }
        }
    }

    /// Oldest notification from one characteristic that has already arrived. Drops the ones from
    /// others before it.
    pub fn stored_notification(&self, of: &Characteristic) -> Option<Vec<u8>> {
        let mut notifications = self.notifications.lock().unwrap();
        while let Some((handle, value)) = notifications.pop_front() {
            if handle == of.handle {
                return Some(value);
            }
        }
        None
    }

    /// Wait for the next notification from one characteristic.
    pub async fn notification(&self, of: &Characteristic, limit: Duration) -> Option<Vec<u8>> {
        with_timeout(limit, async {
            loop {
                if let Some(value) = self.stored_notification(of) {
                    return Some(value);
                }
                match self.receive().await {
                    Ok(None) => {}
                    // BlueZ ends the connection when this happens.
                    Ok(Some(response)) => panic!("response without a request: {response:02x?}"),
                    Err(_) => return None,
                }
            }
        })
        .await
        .ok()
        .flatten()
    }

    /// All notifications from one characteristic until none has come for `quiet`.
    pub async fn notifications(&self, of: &Characteristic, quiet: Duration) -> Vec<Vec<u8>> {
        let mut values = Vec::new();
        while let Some(value) = self.notification(of, quiet).await {
            values.push(value);
        }
        values
    }

    pub async fn exchange_mtu(&self, mtu: u16) -> Result<usize, AttError> {
        let [lo, hi] = mtu.to_le_bytes();
        let response = self.request(&[EXCHANGE_MTU, lo, hi]).await?;
        let agreed = usize::from(u16_at(&response, 0).min(mtu)).max(23);
        *self.mtu.lock().unwrap() = agreed;
        Ok(agreed)
    }

    /// Attributes in `first..=last` found with one kind of discovery request, as raw entries.
    async fn find_all(
        &self,
        request: u8,
        first: u16,
        last: u16,
        kind: &[u8],
        handle_of_last: impl Fn(&[u8]) -> u16,
    ) -> Vec<Vec<u8>> {
        let mut found = Vec::new();
        let mut from = first;
        loop {
            let mut message = vec![request];
            message.extend(from.to_le_bytes());
            message.extend(last.to_le_bytes());
            message.extend(kind);
            match self.request(&message).await {
                Ok(response) => {
                    // Find Information has a format where the others have a length.
                    let len = match (request, response[0]) {
                        (FIND_INFORMATION, 1) => 4,
                        (FIND_INFORMATION, 2) => 18,
                        (_, len) => usize::from(len),
                    };
                    assert_eq!((response.len() - 1) % len, 0, "a cut entry");
                    found.extend(response[1..].chunks(len).map(<[u8]>::to_vec));
                }
                Err(AttError::Rejected(ATTRIBUTE_NOT_FOUND)) => return found,
                Err(err) => panic!("discovery failed: {err:?}"),
            }
            match handle_of_last(found.last().unwrap()) {
                reached if reached >= last => return found,
                reached => from = reached + 1,
            }
        }
    }

    pub async fn discover(&self) -> Vec<Service> {
        let mut services = Vec::new();
        let groups = self
            .find_all(READ_BY_GROUP_TYPE, 1, 0xFFFF, &PRIMARY_SERVICE, |e| {
                u16_at(e, 2)
            })
            .await;
        for group in groups {
            let (first, last) = (u16_at(&group, 0), u16_at(&group, 2));
            let declarations = self
                .find_all(READ_BY_TYPE, first, last, &CHARACTERISTIC, |e| u16_at(e, 0))
                .await;
            let mut characteristics = Vec::new();
            for (i, entry) in declarations.iter().enumerate() {
                let handle = u16_at(entry, 3);
                // Everything between the value and the next characteristic describes it.
                let end = declarations.get(i + 1).map_or(last, |e| u16_at(e, 0) - 1);
                let descriptors = match handle < end {
                    true => {
                        self.find_all(FIND_INFORMATION, handle + 1, end, &[], |e| u16_at(e, 0))
                            .await
                    }
                    false => Vec::new(),
                };
                let settings = descriptors.iter().find(|e| e[2..] == NOTIFICATION_SETTINGS);
                characteristics.push(Characteristic {
                    uuid: uuid_text(&entry[5..]),
                    properties: entry[2],
                    handle,
                    settings: settings.map(|e| u16_at(e, 0)),
                });
            }
            services.push(Service {
                uuid: uuid_text(&group[4..]),
                characteristics,
            });
        }
        services
    }

    /// Find the bulb's characteristics the way the apps do.
    pub async fn find_bulb(&self) -> Bulb {
        let services = self.discover().await;
        let service = services
            .iter()
            .find(|service| service.uuid == SERVICE_UUID)
            .expect("the bulb service");
        let find = |uuid: &str| {
            let found = service.characteristics.iter().find(|c| c.uuid == uuid);
            found
                .unwrap_or_else(|| panic!("no characteristic {uuid}"))
                .clone()
        };
        Bulb {
            command: find(CHAR_COMMAND_UUID),
            state: find(CHAR_STATE_UUID),
            telemetry: find(CHAR_TELEMETRY_UUID),
            frame: find(CHAR_FRAME_UUID),
            update: find(CHAR_UPDATE_UUID),
        }
    }

    pub async fn subscribe(&self, to: &Characteristic) -> Result<(), AttError> {
        let settings = to.settings.expect("notification settings");
        self.write_handle(settings, &[1, 0]).await
    }

    /// Send a command that the bulb accepts.
    pub async fn command(&self, bulb: &Bulb, command: Command) {
        let written = self.write(&bulb.command, &encoded(&command)).await;
        assert_eq!(written, Ok(()), "{command:?}");
    }

    pub async fn write(&self, to: &Characteristic, value: &[u8]) -> Result<(), AttError> {
        self.write_handle(to.handle, value).await
    }

    async fn write_handle(&self, handle: u16, value: &[u8]) -> Result<(), AttError> {
        let [lo, hi] = handle.to_le_bytes();
        self.request(&[&[WRITE, lo, hi], value].concat())
            .await
            .map(|rest| assert!(rest.is_empty()))
    }

    pub fn write_without_response(&self, to: &Characteristic, value: &[u8]) {
        let [lo, hi] = to.handle.to_le_bytes();
        self.send(&[&[WRITE_COMMAND, lo, hi], value].concat());
    }

    /// Send only the first link-layer packet of a write that needs several.
    pub fn write_first_part(&self, to: &Characteristic, value: &[u8]) {
        let [lo, hi] = to.handle.to_le_bytes();
        let packet = att_packet(&[&[WRITE, lo, hi], value].concat());
        let first = &packet[..radio::DEFAULT_DATA_LEN];
        assert!(first.len() < packet.len());
        self.radio.send(self.address, first);
    }

    /// Read as much of a value as fits in one response.
    pub async fn read_start(&self, from: &Characteristic) -> Result<Vec<u8>, AttError> {
        let [lo, hi] = from.handle.to_le_bytes();
        self.request(&[READ, lo, hi]).await
    }

    /// Read more of the value that [`read_start`](Self::read_start) began.
    pub async fn read_more(
        &self,
        from: &Characteristic,
        offset: usize,
    ) -> Result<Vec<u8>, AttError> {
        let [lo, hi] = from.handle.to_le_bytes();
        let [offset_lo, offset_hi] = (offset as u16).to_le_bytes();
        self.request(&[READ_BLOB, lo, hi, offset_lo, offset_hi])
            .await
    }

    /// Read a standard characteristic without looking for it first.
    pub async fn read_by_uuid(&self, uuid: u16) -> Result<Vec<u8>, AttError> {
        let [lo, hi] = uuid.to_le_bytes();
        let message = [READ_BY_TYPE, 1, 0, 0xFF, 0xFF, lo, hi];
        let response = self.request(&message).await?;
        // The length of an entry, then the entry with its handle.
        Ok(response[3..].to_vec())
    }

    /// Read a whole value, in as many requests as its length takes.
    pub async fn read(&self, from: &Characteristic) -> Result<Vec<u8>, AttError> {
        let mut value = self.read_start(from).await?;
        let full = *self.mtu.lock().unwrap() - 1;
        let mut last = value.len();
        while last == full {
            let part = self.read_more(from, value.len()).await?;
            last = part.len();
            value.extend(part);
        }
        Ok(value)
    }
}

/// Lets the command line client control the bulb over this radio.
pub struct ClientTransport {
    pub client: Arc<Client>,
    pub bulb: Bulb,
}

impl ClientTransport {
    async fn read(&self, from: &Characteristic) -> Result<Vec<u8>, BulbError> {
        let value = self.client.read(from).await;
        value.map_err(|err| BulbError::Ble(format!("{err:?}")))
    }
}

#[async_trait]
impl BulbTransport for ClientTransport {
    fn info(&self) -> BulbDeviceInfo {
        BulbDeviceInfo {
            id: "virtual".into(),
            name: "Virtual bulb".into(),
            rssi: None,
            kind: TransportKind::Ble,
        }
    }

    async fn write_gatt_command(&self, payload: &[u8]) -> Result<(), BulbError> {
        let written = self.client.write(&self.bulb.command, payload).await;
        written.map_err(|err| BulbError::Ble(format!("{err:?}")))
    }

    async fn read_gatt_state(&self) -> Result<Vec<u8>, BulbError> {
        self.read(&self.bulb.state).await
    }

    async fn read_gatt_telemetry(&self) -> Result<Vec<u8>, BulbError> {
        self.read(&self.bulb.telemetry).await
    }

    async fn read_gatt_frame(&self) -> Result<Vec<u8>, BulbError> {
        self.read(&self.bulb.frame).await
    }
}

#[async_trait]
impl UpdateTransport for ClientTransport {
    async fn write_update(&self, message: &[u8]) -> Result<(), BulbError> {
        let written = self.client.write(&self.bulb.update, message).await;
        written.map_err(|err| BulbError::Ble(format!("{err:?}")))
    }

    async fn read_update(&self) -> Result<Vec<u8>, BulbError> {
        self.read(&self.bulb.update).await
    }
}
