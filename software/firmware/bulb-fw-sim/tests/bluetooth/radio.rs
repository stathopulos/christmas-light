//! A Bluetooth controller for the bulb and the air between it and its clients.
//!
//! The bulb's side speaks HCI, as the ESP32-C3 controller does. Commands, events and link rules
//! follow the Bluetooth Core Specification (Vol 4 Part E and Vol 6 Part B), cut down to what a
//! peripheral with legacy advertising needs. Nothing here comes from `trouble-host`, so a mistake
//! in the bulb's stack can't cancel out.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::future::poll_fn;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Poll, Waker};

use bt_hci_transport::{PacketKind, PacketToController, PacketToHost, ReadHciError, Transport};
use embassy_time::{Duration, Instant, Timer};
use embedded_io::ErrorType;

pub type Address = [u8; 6];

/// Time between two exchanges of a connected client and the bulb, as phones choose it.
pub const CONNECTION_INTERVAL: Duration = Duration::from_millis(30);
/// Data packets each side can usually send in one exchange.
const PACKETS_PER_EVENT: usize = 6;
/// How long the bulb waits for a client that went silent.
pub const SUPERVISION_TIMEOUT: Duration = Duration::from_secs(4);

/// Time the controller takes to start or stop advertising. A client can connect in the meantime.
/// It answers other commands at once.
const ADVERTISING_SWITCH_TIME: Duration = Duration::from_millis(1);
/// Buffers for outgoing data, as reported to the bulb's host.
const ACL_BUFFERS: usize = 12;
const ACL_BUFFER_LEN: usize = 251;
/// Largest link-layer payload until both sides agree on more.
pub const DEFAULT_DATA_LEN: usize = 27;

const ACL_DATA: u8 = 2;
const EVENT: u8 = 4;

const SET_ADVERTISING_ENABLE: u16 = 0x200A;

mod status {
    pub const SUCCESS: u8 = 0x00;
    pub const UNKNOWN_COMMAND: u8 = 0x01;
    pub const UNKNOWN_CONNECTION: u8 = 0x02;
    pub const CONNECTION_TIMEOUT: u8 = 0x08;
    pub const COMMAND_DISALLOWED: u8 = 0x0C;
    pub const REMOTE_USER_TERMINATED: u8 = 0x13;
    pub const CONNECTION_FAILED: u8 = 0x3E;
    pub const TERMINATED_BY_LOCAL_HOST: u8 = 0x16;
}

/// What a scanning client learns about the bulb.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advertisement {
    pub address: Address,
    pub data: Vec<u8>,
    pub scan_response: Vec<u8>,
}

#[derive(Default)]
struct Advertising {
    since: Option<Instant>,
    interval: Duration,
    data: Vec<u8>,
    scan_response: Vec<u8>,
}

struct Link {
    handle: u16,
    client: Address,
    data_len: usize,
    packets_per_event: usize,
    /// Set when the client is out of range.
    silent_since: Option<Instant>,
    /// The client sends but never confirms what it receives.
    deaf: bool,
    /// Set when one side ended the connection. Takes effect at the next exchange.
    ending: Option<u8>,
    to_client: VecDeque<Vec<u8>>,
    to_bulb: VecDeque<Vec<u8>>,
    /// Remaining link-layer fragments for the front `to_client` ACL packet across connection events.
    pending_frags: usize,
    /// The packet the client is putting back together.
    partial: Vec<u8>,
    inbox: VecDeque<Vec<u8>>,
}

#[derive(Default)]
struct State {
    /// How often the bulb switched its controller on, and whether it is on now.
    starts: u32,
    on: bool,
    /// It was switched off without ending what it was doing.
    cut_off: bool,
    address: Address,
    advertising: Advertising,
    links: Vec<Link>,
    advertising_requests: VecDeque<bool>,
    last_moment_client: Option<Address>,
    adv_stop_delay: Option<Duration>,
    adv_stop_unrelated_events: u8,
    stall_adv_stop_write: bool,
    to_host: VecDeque<Vec<u8>>,
    /// The bulb is only woken for its own packets, because extra wakes could hide a missing one.
    host: Option<Waker>,
    wakers: Vec<Waker>,
}

#[derive(Default)]
pub struct Radio(Mutex<State>);

impl Radio {
    // An empty queue entry represents a single internal read error. It never goes on the air.
    pub fn fail_one_controller_read(&self) {
        let mut state = self.state();
        state.to_host.push_back(Vec::new());
        state.wake();
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|err| err.into_inner())
    }

    pub fn is_on(&self) -> bool {
        self.state().on
    }

    pub fn starts(&self) -> u32 {
        self.state().starts
    }

    pub fn was_cut_off(&self) -> bool {
        self.state().cut_off
    }

    pub fn delay_adv_stop(&self, delay: Duration) {
        self.state().adv_stop_delay = Some(delay);
    }

    pub fn inject_unrelated_events_before_adv_stop(&self, count: u8) {
        self.state().adv_stop_unrelated_events = count;
    }

    pub fn stall_adv_stop_write(&self) {
        self.state().stall_adv_stop_write = true;
    }

    /// Carry data between the bulb and its clients.
    pub async fn run_links(&self) {
        loop {
            Timer::after(CONNECTION_INTERVAL).await;
            self.state().exchange();
        }
    }

    /// Turn advertising on and off when the bulb asks for it.
    pub async fn run_advertising(&self) {
        loop {
            let request = self.when(|state| state.advertising_requests.pop_front());
            let on = request.await;
            let (delay, unrelated) = if !on {
                let mut state = self.state();
                (
                    state
                        .adv_stop_delay
                        .take()
                        .unwrap_or(ADVERTISING_SWITCH_TIME),
                    std::mem::take(&mut state.adv_stop_unrelated_events),
                )
            } else {
                (ADVERTISING_SWITCH_TIME, 0)
            };
            if unrelated > 0 {
                // Emit unrelated NumberOfCompletedPackets and NOP CommandComplete events before
                // the real CommandComplete(0x200A) arrives.
                let mut state = self.state();
                for _ in 0..unrelated {
                    state.event(0x13, &[1, 0x00, 0x00, 1, 0]);
                    state.event(0x0E, &[1, 0x00, 0x00]);
                }
            }
            Timer::after(delay).await;
            let mut state = self.state();
            if !state.on {
                continue;
            }
            if let Some(client) = state.last_moment_client.take_if(|_| !on) {
                state.connect(client);
            }
            state.switch_advertising(on);
        }
    }

    async fn when<T>(&self, mut ready: impl FnMut(&mut State) -> Option<T>) -> T {
        poll_fn(|cx| {
            let mut state = self.state();
            match ready(&mut state) {
                Some(value) => Poll::Ready(value),
                None => {
                    state.wakers.push(cx.waker().clone());
                    Poll::Pending
                }
            }
        })
        .await
    }

    /// Scan until the bulb's next advertisement.
    pub async fn next_advertisement(&self) -> Advertisement {
        loop {
            let since = self.when(|state| state.advertising.since).await;
            let interval = self.state().advertising.interval;
            let elapsed = Instant::now() - since;
            let count = elapsed.as_ticks() / interval.as_ticks() + 1;
            Timer::at(since + interval * count as u32).await;
            let state = self.state();
            if state.advertising.since == Some(since) {
                return Advertisement {
                    address: state.address,
                    data: state.advertising.data.clone(),
                    scan_response: state.advertising.scan_response.clone(),
                };
            }
        }
    }

    /// Answer the bulb's next advertisement with a connection request.
    pub async fn connect(&self, client: Address) {
        self.next_advertisement().await;
        self.state().connect(client);
    }

    /// Connect the next time the bulb stops advertising, just before the controller does so.
    pub fn connect_at_the_last_moment(&self, client: Address) {
        self.state().last_moment_client = Some(client);
    }

    /// Send a whole L2CAP packet to the bulb. A client that is not connected sends nothing.
    pub fn send(&self, client: Address, packet: &[u8]) {
        let data_len = self.state().link_mut(client).map(|link| link.data_len);
        if let Some(data_len) = data_len {
            self.send_in_parts(client, packet.chunks(data_len));
        }
    }

    pub fn send_in_parts<'a>(&self, client: Address, parts: impl Iterator<Item = &'a [u8]>) {
        if let Some(link) = self.state().link_mut(client) {
            for (i, part) in parts.enumerate() {
                // The first part of a packet, or a continuation.
                let boundary = if i == 0 { 0b10 } else { 0b01 };
                link.to_bulb
                    .push_back(acl_packet(link.handle, boundary, part));
            }
        }
    }

    /// Next whole L2CAP packet from the bulb, or `None` once disconnected.
    pub async fn receive(&self, client: Address) -> Option<Vec<u8>> {
        self.when(|state| match state.link_mut(client) {
            Some(link) => link.inbox.pop_front().map(Some),
            None => Some(None),
        })
        .await
    }

    pub fn is_connected(&self, client: Address) -> bool {
        self.state().link_mut(client).is_some()
    }

    /// End the connection properly.
    pub fn disconnect(&self, client: Address) {
        if let Some(link) = self.state().link_mut(client) {
            link.ending = Some(status::REMOTE_USER_TERMINATED);
        }
    }

    /// Lose the connection at this moment. Together with other events from the same moment, the
    /// firmware sees it all at once, as after a flash write that kept it busy.
    pub fn fail(&self, client: Address) {
        self.state().end(client, status::CONNECTION_FAILED);
    }

    /// Go out of range. The bulb only notices when its supervision timeout runs out.
    pub fn vanish(&self, client: Address) {
        if let Some(link) = self.state().link_mut(client) {
            link.silent_since = Some(Instant::now());
        }
    }

    /// Keep the link up without ever confirming what the bulb sends.
    pub fn go_deaf(&self, client: Address) {
        if let Some(link) = self.state().link_mut(client) {
            link.deaf = true;
        }
    }

    pub fn set_packets_per_event(&self, client: Address, packets: usize) {
        if let Some(link) = self.state().link_mut(client) {
            link.packets_per_event = packets;
        }
    }

    /// Connect although the bulb is not advertising. The controller of the device can hold more
    /// links than its host asked for.
    pub fn intrude(&self, client: Address) {
        self.state().connect(client);
    }

    /// Agree on longer packets, a new interval and a faster PHY, as phones do after connecting.
    pub fn tune_link(&self, client: Address) {
        let mut state = self.state();
        let Some(link) = state.link_mut(client) else {
            return;
        };
        link.data_len = ACL_BUFFER_LEN;
        let [lo, hi] = link.handle.to_le_bytes();
        let [len_lo, len_hi] = (ACL_BUFFER_LEN as u16).to_le_bytes();
        // 2120 us is the air time of 251 bytes.
        let time = [0x48, 0x08];
        let half = [len_lo, len_hi, time[0], time[1]];
        state.le_event(0x07, &[&[lo, hi][..], &half, &half].concat());
        state.le_event(0x0C, &[0, lo, hi, 2, 2]);
        state.le_event(0x03, &[0, lo, hi, 24, 0, 0, 0, 0x90, 0x01]);
    }
}

fn acl_packet(handle: u16, boundary: u16, data: &[u8]) -> Vec<u8> {
    let mut packet = vec![ACL_DATA];
    packet.extend((handle | (boundary << 12)).to_le_bytes());
    packet.extend((data.len() as u16).to_le_bytes());
    packet.extend(data);
    packet
}

impl State {
    fn link_mut(&mut self, client: Address) -> Option<&mut Link> {
        self.links.iter_mut().find(|link| link.client == client)
    }

    fn wake(&mut self) {
        self.wakers.drain(..).for_each(Waker::wake);
        if !self.to_host.is_empty() {
            self.host.take().into_iter().for_each(Waker::wake);
        }
    }

    fn event(&mut self, code: u8, params: &[u8]) {
        let mut packet = vec![EVENT, code, params.len() as u8];
        packet.extend(params);
        self.to_host.push_back(packet);
        self.wake();
    }

    fn le_event(&mut self, subevent: u8, params: &[u8]) {
        self.event(0x3E, &[&[subevent], params].concat());
    }

    fn connect(&mut self, client: Address) {
        let handle = (0..).find(|h| self.links.iter().all(|link| link.handle != *h));
        let handle = handle.expect("a free connection handle");
        self.links.push(Link {
            handle,
            client,
            data_len: DEFAULT_DATA_LEN,
            packets_per_event: PACKETS_PER_EVENT,
            silent_since: None,
            deaf: false,
            ending: None,
            to_client: VecDeque::new(),
            to_bulb: VecDeque::new(),
            pending_frags: 0,
            partial: Vec::new(),
            inbox: VecDeque::new(),
        });
        // A connection ends the advertising that led to it.
        self.advertising.since = None;

        let mut params = vec![status::SUCCESS];
        params.extend(handle.to_le_bytes());
        // The bulb is the peripheral and the client uses a random address.
        params.extend([1, 1]);
        params.extend(client);
        params.extend((CONNECTION_INTERVAL.as_micros() as u16 / 1250).to_le_bytes());
        params.extend(0u16.to_le_bytes());
        params.extend((SUPERVISION_TIMEOUT.as_millis() as u16 / 10).to_le_bytes());
        params.push(0);
        self.le_event(0x01, &params);
    }

    fn end(&mut self, client: Address, reason: u8) {
        if let Some(i) = self.links.iter().position(|link| link.client == client) {
            let [lo, hi] = self.links.remove(i).handle.to_le_bytes();
            self.event(0x05, &[status::SUCCESS, lo, hi, reason]);
        }
    }

    /// One connection event on every link.
    fn exchange(&mut self) {
        let now = Instant::now();
        let ended = |link: &Link| match link.silent_since {
            Some(since) if now - since >= SUPERVISION_TIMEOUT => Some(status::CONNECTION_TIMEOUT),
            Some(_) => None,
            None => link.ending,
        };
        let ended: Vec<_> = self
            .links
            .iter()
            .filter_map(|link| Some((link.client, ended(link)?)))
            .collect();
        for (client, reason) in ended {
            self.end(client, reason);
        }

        let mut events = Vec::new();
        for link in self
            .links
            .iter_mut()
            .filter(|link| link.silent_since.is_none())
        {
            let packets = 0..link.packets_per_event;
            events.extend(packets.map_while(|_| link.to_bulb.pop_front()));

            let mut completed = 0;
            let mut air = if link.deaf { 0 } else { link.packets_per_event };
            while air > 0 {
                let Some(packet) = link.to_client.front() else {
                    link.pending_frags = 0;
                    break;
                };
                let need = if link.pending_frags > 0 {
                    link.pending_frags
                } else {
                    packet.len().div_ceil(link.data_len).max(1)
                };
                if need > air {
                    link.pending_frags = need - air;
                    break;
                }
                air -= need;
                link.pending_frags = 0;
                link.partial.extend(link.to_client.pop_front().unwrap());
                completed += 1;
                let whole = 4 + usize::from(u16::from_le_bytes([link.partial[0], link.partial[1]]));
                assert!(
                    link.partial.len() <= whole,
                    "the bulb sent more than it announced"
                );
                if link.partial.len() == whole {
                    link.inbox.push_back(std::mem::take(&mut link.partial));
                }
            }
            if completed > 0 {
                let [lo, hi] = link.handle.to_le_bytes();
                events.push(vec![EVENT, 0x13, 5, 1, lo, hi, completed, 0]);
            }
        }
        self.to_host.extend(events);
        self.wake();
    }

    fn switch_advertising(&mut self, on: bool) {
        let started = self.advertising.since.unwrap_or_else(Instant::now);
        self.advertising.since = on.then_some(started);
        let [lo, hi] = SET_ADVERTISING_ENABLE.to_le_bytes();
        self.event(0x0E, &[1, lo, hi, status::SUCCESS]);
    }

    fn command(&mut self, opcode: u16, params: &[u8]) {
        let [lo, hi] = opcode.to_le_bytes();
        let done = |status: u8, ret: &[u8]| [&[1, lo, hi, status][..], ret].concat();
        let ok = done(status::SUCCESS, &[]);
        let response = match opcode {
            // Disconnect. The status comes at once and the end of the link as an event.
            0x0406 => {
                let handle = u16::from_le_bytes([params[0], params[1]]);
                let link = self.links.iter_mut().find(|link| link.handle == handle);
                let status = match link {
                    Some(link) => {
                        link.ending = Some(status::TERMINATED_BY_LOCAL_HOST);
                        status::SUCCESS
                    }
                    None => status::UNKNOWN_CONNECTION,
                };
                return self.event(0x0F, &[status, 1, lo, hi]);
            }
            // Reset.
            0x0C03 => {
                self.links.clear();
                self.advertising = Advertising::default();
                self.to_host.clear();
                ok
            }
            // Event masks and host buffer sizes.
            0x0C01 | 0x0C63 | 0x0C33 | 0x2001 => ok,
            // Read BD_ADDR.
            0x1009 => done(status::SUCCESS, &self.address),
            // LE Read Buffer Size.
            0x2002 => {
                let [len_lo, len_hi] = (ACL_BUFFER_LEN as u16).to_le_bytes();
                done(status::SUCCESS, &[len_lo, len_hi, ACL_BUFFERS as u8])
            }
            // LE Set Random Address.
            0x2005 => {
                self.address.copy_from_slice(params);
                ok
            }
            // LE Set Advertising Parameters. The bulb must be connectable and scannable.
            0x2006 if self.advertising.since.is_none() => {
                assert_eq!(params[4], 0, "not ADV_IND");
                assert_eq!(params[5], 1, "not the random address");
                let units = u16::from_le_bytes([params[0], params[1]]);
                self.advertising.interval = Duration::from_micros(u64::from(units) * 625);
                ok
            }
            0x2006 => done(status::COMMAND_DISALLOWED, &[]),
            // LE Set Advertising Data and LE Set Scan Response Data.
            0x2008 | 0x2009 => {
                let data = params[1..][..usize::from(params[0])].to_vec();
                match opcode {
                    0x2008 => self.advertising.data = data,
                    _ => self.advertising.scan_response = data,
                }
                ok
            }
            SET_ADVERTISING_ENABLE => {
                self.advertising_requests.push_back(params[0] == 1);
                return self.wake();
            }
            // LE Read Filter Accept List Size.
            0x200F => done(status::SUCCESS, &[8]),
            _ => done(status::UNKNOWN_COMMAND, &[]),
        };
        self.event(0x0E, &response);
    }

    fn data(&mut self, handle: u16, data: &[u8]) {
        assert!(data.len() <= ACL_BUFFER_LEN, "too long for a buffer");
        // Data for a link that just ended is dropped.
        if let Some(link) = self.links.iter_mut().find(|link| link.handle == handle) {
            link.to_client.push_back(data.to_vec());
            assert!(
                link.to_client.len() <= ACL_BUFFERS,
                "the bulb overran the controller's buffers"
            );
        }
    }
}

/// The bulb's end of the radio, while it is switched on.
pub struct Controller(Arc<Radio>);

/// The switch.
pub struct Switch(pub Arc<Radio>);

impl bulb_fw_core::ble_gatt::Radio for Switch {
    type Controller<'a> = Controller;

    fn start(&mut self) -> Controller {
        let mut state = self.0.state();
        assert!(!state.on, "started twice");
        assert!(
            !state.cut_off,
            "switched off with a client or while advertising"
        );
        state.starts += 1;
        state.on = true;
        Controller(self.0.clone())
    }
}

/// Switching off forgets everything, and clients only notice that the bulb is gone.
impl Drop for Controller {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.cut_off = !state.links.is_empty() || state.advertising.since.is_some();
        state.on = false;
        state.links.clear();
        state.advertising = Advertising::default();
        state.to_host.clear();
        state.advertising_requests.clear();
        state.host = None;
        state.wake();
    }
}

impl ErrorType for Controller {
    type Error = ReadHciError<Infallible>;
}

impl Transport for Controller {
    async fn read<'a, P: PacketToHost<'a>>(&self, rx: &'a mut [u8]) -> Result<P, Self::Error> {
        let packet = poll_fn(|cx| {
            let mut state = self.0.state();
            let packet = state.to_host.pop_front();
            state.host = packet.is_none().then(|| cx.waker().clone());
            packet.map_or(Poll::Pending, Poll::Ready)
        })
        .await;
        if packet.is_empty() {
            return Err(ReadHciError::InvalidValue);
        }
        let mut bytes = &packet[..];
        let kind = PacketKind::read(&mut bytes).expect("the type of the packet");
        Ok(P::read_hci(kind, &mut bytes, rx).expect("a packet for the bulb"))
    }

    async fn write<P: PacketToController>(&self, packet: &P) -> Result<(), Self::Error> {
        let mut bytes = vec![0; packet.size()];
        packet
            .write_hci(&mut bytes[..])
            .expect("the buffer has the size of the packet");
        let head = u16::from_le_bytes([bytes[0], bytes[1]]);
        if P::KIND == PacketKind::Cmd
            && head == SET_ADVERTISING_ENABLE
            && bytes.get(3) == Some(&0)
            && self.0.state().stall_adv_stop_write
        {
            core::future::pending::<()>().await;
        }
        match P::KIND {
            PacketKind::Cmd => self.0.state().command(head, &bytes[3..]),
            PacketKind::AclData => self.0.state().data(head & 0x0FFF, &bytes[4..]),
            kind => panic!("the bulb sent an HCI packet of type {kind:?}"),
        }
        Ok(())
    }
}
