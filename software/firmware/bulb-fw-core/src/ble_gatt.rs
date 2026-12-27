//! BLE 5.0 GATT Peripheral Server built on `trouble-host`.
//!
//! The board runs it on `esp-radio`. The tests in `bulb-fw-sim` run it on a virtual controller.
//!
//! Exposes the GATT service and characteristics from `bulb_core::protocol`:
//! - Command (Write, WriteWithoutResponse, `<= 128 B`)
//! - State (Read, Notify, `<= 128 B`)
//! - Telemetry (Read, Notify, `27 B`)
//! - Frame (Read, Notify, `36 B`)
//! - Update (Read, Write, `<= 244 B`)
//!
//! Legacy Advertising carries AD Flags + 128-bit Service UUID (`build_adv_data`),
//! and Scan Response carries the live `BulbName` (`build_scan_response`).

use core::cell::{Cell, RefCell};
use core::convert::Infallible;
use core::marker::PhantomData;

use bt_hci_transport::{PacketKind, PacketToController, PacketToHost, ReadHciError, Transport};
use bulb_core::diagnostics::{CHAR_DIAGNOSTICS_UUID_BYTES, MAX_DIAGNOSTICS_LEN};
use bulb_core::protocol::{
    CHAR_COMMAND_UUID_BYTES, CHAR_FRAME_UUID_BYTES, CHAR_STATE_UUID_BYTES,
    CHAR_TELEMETRY_UUID_BYTES, SERVICE_UUID_BYTES,
};
use bulb_core::update::{CHAR_UPDATE_UUID_BYTES, MAX_UPDATE_LEN};
use bulb_core::{MAX_NAME_LEN, MAX_PACKET_LEN, TELEMETRY_LEN};
use embassy_futures::select::{select, select3, Either, Either3};
use embassy_futures::yield_now;
use embassy_sync::blocking_mutex::raw::{CriticalSectionRawMutex, NoopRawMutex};
use embassy_sync::channel::Channel;
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use embedded_io::{ErrorType, Read as EmbeddedRead, Write as EmbeddedWrite};
use embedded_io_async::Read as AsyncEmbeddedRead;
use heapless::Vec;
use trouble_host::att::{AttClient, AttReq};
use trouble_host::prelude::*;

use crate::standby::RADIO_START_TIMEOUT_MS;
use crate::{
    build_adv_data, build_scan_response, uuid_be_to_le, BleGattSnapshot, BoardHal, FirmwareApp,
    StepOutcome, UpdateLink,
};

/// Firmware runtime shared by the core loop, BLE GATT and console.
pub type SharedApp<H> = Mutex<CriticalSectionRawMutex, FirmwareApp<H>>;

/// Wakes the BLE peripheral task when advertising should pause, resume, or refresh its local name.
pub type AdvertisingSignal = Signal<CriticalSectionRawMutex, ()>;

/// One client at a time, and room for one more connection in order to refuse it. The host stack
/// hangs for good when a client connects that it has no room for.
const CONNECTIONS_MAX: usize = 2;
/// L2CAP channels, besides the fixed ones that every connection has.
const L2CAP_CHANNELS_MAX: usize = 0;
/// How often to look for changes that a client should hear about.
const NOTIFY_INTERVAL: Duration = Duration::from_millis(120);

/// Release the only client slot after ten minutes without a client read or write.
const CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[gatt_server]
struct BulbGattServer {
    // Service Changed and its CCCD must stay put as the bulb service grows.
    _gatt: GenericAttributeService,
    bulb: BulbService,
}

// The database is fixed for the lifetime of a connection. Firmware changes require a
// reboot and we do not bond, so there is no peer to notify of an in-session change.
// Advertising Service Changed tells unbonded clients to rediscover on reconnect.
#[gatt_service(uuid = service::GATT)]
struct GenericAttributeService {
    #[characteristic(uuid = characteristic::SERVICE_CHANGED, indicate)]
    service_changed: [u8; 4],
}

#[gatt_service(uuid = uuid_be_to_le(SERVICE_UUID_BYTES))]
struct BulbService {
    #[characteristic(
        uuid = uuid_be_to_le(CHAR_COMMAND_UUID_BYTES),
        write,
        write_without_response
    )]
    command: Vec<u8, MAX_PACKET_LEN>,

    #[characteristic(uuid = uuid_be_to_le(CHAR_STATE_UUID_BYTES), read, notify)]
    state: Vec<u8, MAX_PACKET_LEN>,

    #[characteristic(uuid = uuid_be_to_le(CHAR_TELEMETRY_UUID_BYTES), read, notify)]
    telemetry: [u8; TELEMETRY_LEN],

    #[characteristic(uuid = uuid_be_to_le(CHAR_FRAME_UUID_BYTES), read, notify)]
    frame: Vec<u8, 36>,

    #[characteristic(uuid = uuid_be_to_le(CHAR_UPDATE_UUID_BYTES), read, write)]
    update: Vec<u8, MAX_UPDATE_LEN>,

    // Append only. Phones remember the handles above.
    #[characteristic(uuid = uuid_be_to_le(CHAR_DIAGNOSTICS_UUID_BYTES), read)]
    diagnostics: Vec<u8, MAX_DIAGNOSTICS_LEN>,
}

/// Bounded wait for normal controller stop/disconnect HCI completion before entering recovery.
const RADIO_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(250);
/// Hard bound before requesting a controlled chip restart if the controller stays wedged.
const RADIO_RECOVERY_TIMEOUT: Duration = Duration::from_millis(RADIO_START_TIMEOUT_MS);
/// Exceeds the BLE 32 s maximum supervision timeout so a vanished peer never triggers a spurious
/// controller-wedge reboot while the controller legitimately waits out the air link.
const LINK_DISCONNECT_TIMEOUT: Duration = Duration::from_secs(33);
/// HCI Disconnect opcode (OGF 0x01, OCF 0x0006).
const HCI_OP_DISCONNECT: u16 = 0x0406;
/// HCI Reset opcode (OGF 0x03, OCF 0x0003).
const HCI_OP_RESET: u16 = 0x0C03;
/// HCI LE Set Advertising Enable opcode (OGF 0x08, OCF 0x000A).
const HCI_OP_LE_SET_ADV_ENABLE: u16 = 0x200A;

/// Captures the first 8 bytes of an outgoing HCI packet so `OneByOne` can track exact opcodes and
/// disconnect handles without allocating.
struct CmdPrefix {
    buf: [u8; 8],
    len: usize,
}

impl ErrorType for CmdPrefix {
    type Error = Infallible;
}

impl EmbeddedWrite for CmdPrefix {
    fn write(&mut self, data: &[u8]) -> Result<usize, Infallible> {
        let space = self.buf.len().saturating_sub(self.len);
        let take = space.min(data.len());
        self.buf[self.len..self.len + take].copy_from_slice(&data[..take]);
        self.len += take;
        Ok(data.len())
    }

    fn flush(&mut self) -> Result<(), Infallible> {
        Ok(())
    }
}

/// Reader wrapper that mirrors the first 8 bytes of an incoming HCI packet while delegating
/// deserialization unchanged to the inner `PacketToHost` type.
struct TapReader<'r, R> {
    inner: &'r mut R,
    prefix: [u8; 8],
    len: usize,
}

impl<'r, R> TapReader<'r, R> {
    fn new(inner: &'r mut R) -> Self {
        Self {
            inner,
            prefix: [0; 8],
            len: 0,
        }
    }

    fn record(&mut self, data: &[u8]) {
        let space = self.prefix.len().saturating_sub(self.len);
        let take = space.min(data.len());
        self.prefix[self.len..self.len + take].copy_from_slice(&data[..take]);
        self.len += take;
    }
}

impl<R: ErrorType> ErrorType for TapReader<'_, R> {
    type Error = R::Error;
}

impl<R: EmbeddedRead> EmbeddedRead for TapReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        let n = self.inner.read(buf)?;
        self.record(&buf[..n]);
        Ok(n)
    }
}

impl<R: AsyncEmbeddedRead> AsyncEmbeddedRead for TapReader<'_, R> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        let n = self.inner.read(buf).await?;
        self.record(&buf[..n]);
        Ok(n)
    }
}

/// Captures raw HCI event headers alongside the decoded `PacketToHost` value.
struct InspectHost<'a, P> {
    inner: P,
    kind: PacketKind,
    prefix: [u8; 8],
    len: usize,
    _marker: PhantomData<&'a ()>,
}

impl<'a, P: PacketToHost<'a>> PacketToHost<'a> for InspectHost<'a, P> {
    fn read_hci<R: EmbeddedRead>(
        kind: PacketKind,
        data: &mut R,
        buf: &'a mut [u8],
    ) -> Result<Self, ReadHciError<R::Error>> {
        let mut tap = TapReader::new(data);
        let inner = P::read_hci(kind, &mut tap, buf)?;
        Ok(Self {
            inner,
            kind,
            prefix: tap.prefix,
            len: tap.len,
            _marker: PhantomData,
        })
    }

    async fn read_hci_async<R: AsyncEmbeddedRead>(
        kind: PacketKind,
        data: &mut R,
        buf: &'a mut [u8],
    ) -> Result<Self, ReadHciError<R::Error>> {
        let mut tap = TapReader::new(data);
        let inner = P::read_hci_async(kind, &mut tap, buf).await?;
        Ok(Self {
            inner,
            kind,
            prefix: tap.prefix,
            len: tap.len,
            _marker: PhantomData,
        })
    }
}

/// Shared single-task HCI progress state between `OneByOne` and `run_radio`.
struct HciState {
    hci_event: Signal<CriticalSectionRawMutex, ()>,
    write_lock: Mutex<NoopRawMutex, ()>,
    writes_in_flight: Cell<u32>,
    adv_stop_writes: Cell<u32>,
    adv_stop_pending: Cell<u32>,
    pending_cmds: RefCell<Vec<u16, 16>>,
    disconnect_pending: RefCell<Vec<u16, 4>>,
    in_flight_disconnect: Cell<Option<u16>>,
    active_handles: RefCell<Vec<u16, 4>>,
    /// True after an ACL packet write until a subsequent HCI command write completes, so shutdown
    /// can flush `esp-radio`'s async `PACKET_IN_FLIGHT` flag before dropping `BleConnector`.
    last_write_was_acl: Cell<bool>,
}

struct CmdTrack {
    opcode: u16,
    is_adv_disable: bool,
    disconnect_handle: Option<u16>,
    added_disconnect: bool,
}

impl HciState {
    fn new() -> Self {
        Self {
            hci_event: Signal::new(),
            write_lock: Mutex::new(()),
            writes_in_flight: Cell::new(0),
            adv_stop_writes: Cell::new(0),
            adv_stop_pending: Cell::new(0),
            pending_cmds: RefCell::new(Vec::new()),
            disconnect_pending: RefCell::new(Vec::new()),
            in_flight_disconnect: Cell::new(None),
            active_handles: RefCell::new(Vec::new()),
            last_write_was_acl: Cell::new(false),
        }
    }

    fn begin_cmd(&self, bytes: &[u8]) -> Option<CmdTrack> {
        if bytes.len() < 3 {
            return None;
        }
        let opcode = u16::from_le_bytes([bytes[0], bytes[1]]);
        let _ = self.pending_cmds.borrow_mut().push(opcode);
        let is_adv_disable = opcode == HCI_OP_LE_SET_ADV_ENABLE
            && bytes.len() >= 4
            && bytes[2] == 0x01
            && bytes[3] == 0x00;
        if is_adv_disable {
            self.adv_stop_writes
                .set(self.adv_stop_writes.get().wrapping_add(1));
            self.adv_stop_pending
                .set(self.adv_stop_pending.get().saturating_add(1));
        }
        let mut added_disconnect = false;
        let disconnect_handle = if opcode == HCI_OP_DISCONNECT && bytes.len() >= 5 {
            let handle = u16::from_le_bytes([bytes[3], bytes[4]]) & 0x0FFF;
            self.in_flight_disconnect.set(Some(handle));
            let mut list = self.disconnect_pending.borrow_mut();
            if !list.contains(&handle) {
                added_disconnect = list.push(handle).is_ok();
            }
            Some(handle)
        } else {
            None
        };
        Some(CmdTrack {
            opcode,
            is_adv_disable,
            disconnect_handle,
            added_disconnect,
        })
    }

    fn rollback_cmd(&self, track: CmdTrack) {
        let mut cmds = self.pending_cmds.borrow_mut();
        if let Some(pos) = cmds.iter().rposition(|&op| op == track.opcode) {
            cmds.remove(pos);
        }
        if track.is_adv_disable {
            self.adv_stop_writes
                .set(self.adv_stop_writes.get().wrapping_sub(1));
            self.adv_stop_pending
                .set(self.adv_stop_pending.get().saturating_sub(1));
        }
        if let Some(handle) = track.disconnect_handle {
            if self.in_flight_disconnect.get() == Some(handle) {
                self.in_flight_disconnect.set(None);
            }
            if track.added_disconnect {
                let mut disc = self.disconnect_pending.borrow_mut();
                if let Some(pos) = disc.iter().rposition(|&h| h == handle) {
                    disc.remove(pos);
                }
            }
        }
    }

    fn observe_event(&self, bytes: &[u8]) {
        if bytes.len() < 2 {
            return;
        }
        match bytes[0] {
            // Command Complete: [0x0E, len, num_pkts, op_lo, op_hi, ...]
            0x0E if bytes.len() >= 5 => {
                let opcode = u16::from_le_bytes([bytes[3], bytes[4]]);
                if opcode == HCI_OP_RESET {
                    self.adv_stop_pending.set(0);
                    self.pending_cmds.borrow_mut().clear();
                    self.disconnect_pending.borrow_mut().clear();
                    self.in_flight_disconnect.set(None);
                    self.active_handles.borrow_mut().clear();
                    self.last_write_was_acl.set(false);
                    return;
                }
                let mut cmds = self.pending_cmds.borrow_mut();
                if let Some(pos) = cmds.iter().position(|&op| op == opcode) {
                    cmds.remove(pos);
                }
                if opcode == HCI_OP_LE_SET_ADV_ENABLE {
                    self.adv_stop_pending
                        .set(self.adv_stop_pending.get().saturating_sub(1));
                }
            }
            // Command Status: [0x0F, len, status, num_pkts, op_lo, op_hi]
            0x0F if bytes.len() >= 6 => {
                let status = bytes[2];
                let opcode = u16::from_le_bytes([bytes[4], bytes[5]]);
                let mut cmds = self.pending_cmds.borrow_mut();
                if let Some(pos) = cmds.iter().position(|&op| op == opcode) {
                    cmds.remove(pos);
                }
                if opcode == HCI_OP_DISCONNECT {
                    let handle = self.in_flight_disconnect.take();
                    if status != 0 {
                        if let Some(handle) = handle {
                            let mut disc = self.disconnect_pending.borrow_mut();
                            if let Some(pos) = disc.iter().position(|&h| h == handle) {
                                disc.remove(pos);
                            }
                            // 0x02 = Unknown Connection Identifier: the controller has no such
                            // link and will not emit DisconnectionComplete.
                            if status == 0x02 {
                                let mut active = self.active_handles.borrow_mut();
                                if let Some(pos) = active.iter().position(|&h| h == handle) {
                                    active.remove(pos);
                                }
                            }
                        }
                    }
                } else if status != 0 && opcode == HCI_OP_LE_SET_ADV_ENABLE {
                    self.adv_stop_pending
                        .set(self.adv_stop_pending.get().saturating_sub(1));
                }
            }
            // Disconnection Complete: [0x05, len, status, h_lo, h_hi, reason]
            0x05 if bytes.len() >= 5 => {
                let handle = u16::from_le_bytes([bytes[3], bytes[4]]) & 0x0FFF;
                let mut disc = self.disconnect_pending.borrow_mut();
                if let Some(pos) = disc.iter().position(|&h| h == handle) {
                    disc.remove(pos);
                }
                let mut active = self.active_handles.borrow_mut();
                if let Some(pos) = active.iter().position(|&h| h == handle) {
                    active.remove(pos);
                }
            }
            // LE Meta Event: Connection Complete (0x01) / Enhanced Connection Complete (0x0A)
            0x3E if bytes.len() >= 6 => {
                let subevent = bytes[2];
                let status = bytes[3];
                if (subevent == 0x01 || subevent == 0x0A) && status == 0 {
                    let handle = u16::from_le_bytes([bytes[4], bytes[5]]) & 0x0FFF;
                    let mut active = self.active_handles.borrow_mut();
                    if !active.contains(&handle) {
                        let _ = active.push(handle);
                    }
                }
            }
            _ => {}
        }
    }

    fn stop_written(&self, stops_before: Option<u32>) -> bool {
        stops_before.is_none_or(|b| self.adv_stop_writes.get() != b)
    }

    fn has_hci_stall(&self, stops_before: Option<u32>) -> bool {
        self.writes_in_flight.get() > 0
            || self.adv_stop_pending.get() > 0
            || !self.pending_cmds.borrow().is_empty()
            || !self.stop_written(stops_before)
    }

    fn adv_stop_done(&self, stops_before: u32) -> bool {
        !self.has_hci_stall(Some(stops_before))
    }

    fn has_pending_links(&self) -> bool {
        !self.disconnect_pending.borrow().is_empty() || !self.active_handles.borrow().is_empty()
    }

    fn is_link_pending(&self, handle: u16) -> bool {
        self.disconnect_pending.borrow().contains(&handle)
            || self.active_handles.borrow().contains(&handle)
    }

    fn sync_shutdown_links(&self, tracked: &mut Vec<(u16, Instant), 4>, now: Instant) {
        tracked.retain(|(h, _)| self.is_link_pending(*h));
        for &h in self.active_handles.borrow().iter() {
            if !tracked.iter().any(|(existing, _)| *existing == h) {
                let _ = tracked.push((h, now));
            }
        }
        for &h in self.disconnect_pending.borrow().iter() {
            if !tracked.iter().any(|(existing, _)| *existing == h) {
                let _ = tracked.push((h, now));
            }
        }
    }

    /// True once all HCI writes, commands, and links have finished (ignoring `last_write_was_acl`,
    /// which shutdown flushes with a sync HCI command once links and commands are idle).
    fn is_idle(&self) -> bool {
        !self.has_hci_stall(None) && !self.has_pending_links()
    }

    fn is_quiesced(&self) -> bool {
        self.is_idle() && !self.last_write_was_acl.get()
    }
}

/// Lets the server deal with each packet before the host stack takes the next one, serializes
/// outgoing HCI writes, and wakes the peripheral task whenever a matching HCI event arrives or a
/// write completes so shutdown waits for real controller completions instead of arbitrary packets.
struct OneByOne<'a, T> {
    inner: &'a T,
    state: &'a HciState,
}

impl<T: ErrorType> ErrorType for OneByOne<'_, T> {
    type Error = T::Error;
}

impl<T: Transport> Transport for OneByOne<'_, T> {
    async fn read<'a, P: PacketToHost<'a>>(&self, rx: &'a mut [u8]) -> Result<P, Self::Error> {
        yield_now().await;
        let inspected: InspectHost<'a, P> = self.inner.read(rx).await?;
        if inspected.kind == PacketKind::Event {
            self.state.observe_event(&inspected.prefix[..inspected.len]);
        }
        self.state.hci_event.signal(());
        Ok(inspected.inner)
    }

    async fn write<P: PacketToController>(&self, tx: &P) -> Result<(), Self::Error> {
        let _guard = self.state.write_lock.lock().await;
        let track = if P::KIND == PacketKind::Cmd {
            let mut prefix = CmdPrefix {
                buf: [0; 8],
                len: 0,
            };
            if tx.write_hci(&mut prefix).is_ok() {
                self.state.begin_cmd(&prefix.buf[..prefix.len])
            } else {
                None
            }
        } else {
            None
        };
        // Note: if this future is cancelled while `inner.write` is pending, `writes_in_flight`
        // remains non-zero intentionally because `esp-radio`'s `PACKET_IN_FLIGHT` is only cleared
        // asynchronously by the controller's `notify_host_send_available` callback.
        if P::KIND == PacketKind::AclData {
            self.state.last_write_was_acl.set(true);
        }
        self.state
            .writes_in_flight
            .set(self.state.writes_in_flight.get().saturating_add(1));
        let res = self.inner.write(tx).await;
        self.state
            .writes_in_flight
            .set(self.state.writes_in_flight.get().saturating_sub(1));
        if res.is_err() {
            if let Some(t) = track {
                self.state.rollback_cmd(t);
            }
        } else if P::KIND == PacketKind::Cmd {
            self.state.last_write_was_acl.set(false);
        }
        self.state.hci_event.signal(());
        res
    }
}

/// Signal the BLE peripheral task if this firmware step changed what the radio should do. `last` is
/// the caller's record of whether it should run and advertise. It starts out as `(true, true)`.
pub fn signal_advertising<H: BoardHal>(
    app: &FirmwareApp<H>,
    outcome: &StepOutcome,
    last: &mut (bool, bool),
    adv_ctrl: &AdvertisingSignal,
) {
    let should_adv = app.should_ble_advertise();
    let connected = app.ble_stats().connected;
    let radio = (app.drivers_wanted(), should_adv);
    if radio != *last || (should_adv && !connected && outcome.adv_name_changed) {
        *last = radio;
        adv_ctrl.signal(());
    }
}

/// A Bluetooth controller that can be switched on and off.
pub trait Radio {
    type Controller<'a>: Transport<Error: From<ReadHciError<Infallible>>>
    where
        Self: 'a;

    /// Switch the controller on. Dropping what this returns switches it off again.
    fn start(&mut self) -> Self::Controller<'_>;
}

/// Run the GATT server, and the radio whenever the firmware wants it.
pub async fn run_ble_peripheral<R: Radio, H: BoardHal>(
    mut radio: R,
    app: &SharedApp<H>,
    adv_ctrl: &AdvertisingSignal,
    bd_addr_bytes: [u8; 6],
) -> ! {
    let address = Address::random(bd_addr_bytes);
    app.lock().await.mark_radio_present();

    // The server outlives the radio. `#[gatt_server]` keeps its values in statics that can only be
    // claimed once, so building it a second time would panic.
    let mut name_store = [0u8; MAX_NAME_LEN];
    let initial_name = {
        let guard = app.lock().await;
        let mut v = Vec::<u8, MAX_NAME_LEN>::new();
        let _ = v.extend_from_slice(guard.state().name.as_bytes());
        v
    };
    let mut table = AttributeTable::new();
    let device_name_char = {
        let mut gap = table.add_service(Service::new(service::GAP));
        let ch = gap
            .add_characteristic(
                characteristic::DEVICE_NAME,
                [CharacteristicProp::Read],
                initial_name,
                &mut name_store,
            )
            .build();
        gap.add_characteristic_ro(
            characteristic::APPEARANCE,
            &appearance::light_fixtures::GENERIC_LIGHT_FIXTURES,
        );
        gap.build();
        ch
    };
    let server = BulbGattServer::new(table);

    // Seed initial characteristic values from booted FirmwareApp
    sync_server_attributes(&server, &device_name_char, app).await;

    loop {
        let wanted = {
            let mut guard = app.lock().await;
            adv_ctrl.reset();
            guard.set_ble_connection_state(false, false);
            guard.should_ble_advertise()
        };
        if !wanted {
            adv_ctrl.wait().await;
            continue;
        }
        // Dropping the controller on return switches the radio off and releases its wake lock.
        run_radio(
            radio.start(),
            &server,
            &device_name_char,
            app,
            adv_ctrl,
            address,
        )
        .await;
    }
}

enum AdvStopOutcome<'d, P: PacketPool> {
    Accepted(Connection<'d, P>),
    Stopped,
    TimedOut(Option<Connection<'d, P>>),
}

/// Wait for `LeSetAdvEnable(false)`'s matching `CommandComplete(0x200A)` while preserving any late
/// client that connected before advertising stopped. Never returns `Accepted` until the stop
/// command completes so a late connection cannot bypass stalled-advertising recovery.
async fn wait_adv_stopped_or_accept<'d, C: Controller, P: PacketPool>(
    peripheral: &mut Peripheral<'d, C, P>,
    hci: &HciState,
    stops_before: u32,
) -> AdvStopOutcome<'d, P> {
    let deadline = Instant::now() + RADIO_SHUTDOWN_TIMEOUT;
    let mut late_conn: Option<Connection<'d, P>> = None;
    loop {
        yield_now().await;
        while let Some(c) = peripheral.try_accept() {
            if late_conn.is_none() {
                late_conn = Some(c);
            } else {
                drop(c);
            }
        }
        if hci.adv_stop_done(stops_before) {
            return match late_conn {
                Some(c) => AdvStopOutcome::Accepted(c),
                None => AdvStopOutcome::Stopped,
            };
        }
        if Instant::now() >= deadline {
            return AdvStopOutcome::TimedOut(late_conn);
        }
        match select(hci.hci_event.wait(), Timer::at(deadline)).await {
            Either::First(()) => {}
            Either::Second(()) => {
                while let Some(c) = peripheral.try_accept() {
                    if late_conn.is_none() {
                        late_conn = Some(c);
                    } else {
                        drop(c);
                    }
                }
                return if hci.adv_stop_done(stops_before) {
                    match late_conn {
                        Some(c) => AdvStopOutcome::Accepted(c),
                        None => AdvStopOutcome::Stopped,
                    }
                } else {
                    AdvStopOutcome::TimedOut(late_conn)
                };
            }
        }
    }
}

/// Wait until all in-flight HCI writes, pending commands, and connection disconnects finish so
/// `BleConnector` can safely flush any trailing ACL packet and shut down.
async fn wait_hci_idle<'d, C: Controller, P: PacketPool>(
    peripheral: &mut Peripheral<'d, C, P>,
    hci: &HciState,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        yield_now().await;
        while let Some(c) = peripheral.try_accept() {
            drop(c);
        }
        if hci.is_idle() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        match select(hci.hci_event.wait(), Timer::at(deadline)).await {
            Either::First(()) => {}
            Either::Second(()) => {
                while let Some(c) = peripheral.try_accept() {
                    drop(c);
                }
                return hci.is_idle();
            }
        }
    }
}

enum RecoveryOutcome<'d, P: PacketPool> {
    Accepted(Connection<'d, P>),
    Quiesced,
    ResumeRadio,
}

enum RecoveryMode<'d, P: PacketPool> {
    StopAdvertising {
        stops_before: u32,
        late_conn: Option<Connection<'d, P>>,
    },
    Shutdown,
}

/// Controlled recovery when advertising stop or radio shutdown times out with unresolved work.
/// Distinguishes genuine HCI controller stalls (`RADIO_RECOVERY_TIMEOUT`, 3 s) from normal
/// air-link supervision-timeout disconnects (`LINK_DISCONNECT_TIMEOUT`, 33 s) so a vanished peer
/// never causes a spurious reboot. Per-handle `shutdown_links` timestamps persist across
/// wake-window resumes so periodic 30 s wake windows cannot reset the 33 s deadline for a missing
/// disconnect event. Keeps `BleConnector` alive until idle (or until the bulb wants to advertise
/// again) and requests a clean restart without dropping the controller if the controller truly
/// wedges.
async fn recover_stalled_radio<'d, C: Controller, P: PacketPool, H: BoardHal>(
    peripheral: &mut Peripheral<'d, C, P>,
    hci: &HciState,
    app: &SharedApp<H>,
    adv_ctrl: &AdvertisingSignal,
    mut mode: RecoveryMode<'d, P>,
    shutdown_links: &mut Vec<(u16, Instant), 4>,
) -> RecoveryOutcome<'d, P> {
    let mut hci_stall_deadline: Option<Instant> = None;
    let mut reboot_requested = false;
    loop {
        yield_now().await;
        while let Some(c) = peripheral.try_accept() {
            match &mut mode {
                RecoveryMode::StopAdvertising {
                    late_conn: slot @ None,
                    ..
                } => *slot = Some(c),
                _ => drop(c),
            }
        }
        let now = Instant::now();
        let stops_before = match &mode {
            RecoveryMode::StopAdvertising { stops_before, .. } => Some(*stops_before),
            RecoveryMode::Shutdown => None,
        };
        let is_shutdown = matches!(mode, RecoveryMode::Shutdown);
        if is_shutdown {
            hci.sync_shutdown_links(shutdown_links, now);
        } else {
            shutdown_links.retain(|(h, _)| hci.is_link_pending(*h));
        }
        let done = match stops_before {
            Some(b) => hci.adv_stop_done(b),
            None => hci.is_idle(),
        };
        if done {
            return match mode {
                RecoveryMode::StopAdvertising {
                    late_conn: Some(c), ..
                } => RecoveryOutcome::Accepted(c),
                _ => RecoveryOutcome::Quiesced,
            };
        }
        let link_deadline = if is_shutdown {
            shutdown_links
                .iter()
                .map(|(_, since)| *since + LINK_DISCONNECT_TIMEOUT)
                .min()
        } else {
            None
        };
        let stalled = hci.has_hci_stall(stops_before);
        if stalled {
            if hci_stall_deadline.is_none() {
                hci_stall_deadline = Some(now + RADIO_RECOVERY_TIMEOUT);
            }
        } else {
            hci_stall_deadline = None;
            // If we are shutting down only because the bulb went idle, and it wakes up again while
            // waiting out a vanished peer's supervision timeout, resume advertising immediately
            // (preserving `shutdown_links` timestamps for any handles still pending).
            if is_shutdown
                && link_deadline.is_none_or(|d| now < d)
                && app.lock().await.should_ble_advertise()
            {
                return RecoveryOutcome::ResumeRadio;
            }
        }
        let stall_expired = hci_stall_deadline.is_some_and(|d| now >= d);
        let link_expired = link_deadline.is_some_and(|d| now >= d);
        if !reboot_requested && (stall_expired || link_expired) {
            log::warn!("BLE controller wedged during shutdown/stop; requesting controlled restart");
            app.lock().await.request_radio_restart();
            reboot_requested = true;
        }
        if reboot_requested {
            hci.hci_event.wait().await;
            continue;
        }
        let next_deadline = match (hci_stall_deadline, link_deadline) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => now + RADIO_RECOVERY_TIMEOUT,
        };
        if is_shutdown {
            match select3(
                hci.hci_event.wait(),
                adv_ctrl.wait(),
                Timer::at(next_deadline),
            )
            .await
            {
                Either3::First(()) | Either3::Second(()) | Either3::Third(()) => {}
            }
        } else {
            match select(hci.hci_event.wait(), Timer::at(next_deadline)).await {
                Either::First(()) | Either::Second(()) => {}
            }
        }
    }
}

/// Run the BLE HCI runner + advertising/connection loop until the firmware no longer wants the radio.
async fn run_radio<T, H>(
    connector: T,
    server: &BulbGattServer<'_>,
    device_name_char: &Characteristic<Vec<u8, MAX_NAME_LEN>>,
    app: &SharedApp<H>,
    adv_ctrl: &AdvertisingSignal,
    address: Address,
) where
    T: Transport,
    T::Error: From<ReadHciError<Infallible>>,
    H: BoardHal,
{
    let hci = HciState::new();
    let controller: ExternalController<_, 20> = ExternalController::new(OneByOne {
        inner: &connector,
        state: &hci,
    });
    let mut resources: HostResources<DefaultPacketPool, CONNECTIONS_MAX, L2CAP_CHANNELS_MAX> =
        HostResources::new();
    let stack = trouble_host::new(controller, &mut resources)
        .set_random_address(address)
        .build();
    let mut runner = stack.runner();
    let mut peripheral = stack.peripheral();

    let peripheral_fut = async {
        let adv_data = build_adv_data();
        let mut shutdown_links: Vec<(u16, Instant), 4> = Vec::new();
        loop {
            shutdown_links.retain(|(h, _)| hci.is_link_pending(*h));
            // Serve a late connection that landed while advertising was stopping before either
            // shutting the radio down or starting a new advertiser.
            let conn = if let Some(c) = peripheral.try_accept() {
                c
            } else {
                // Check whether advertising is allowed right now and capture the latest BulbName.
                // Resetting `adv_ctrl` inside the lock avoids missing a wake/sleep/rename signal.
                let adv_prep = {
                    let mut guard = app.lock().await;
                    adv_ctrl.reset();
                    guard.set_ble_connection_state(false, false);
                    if !guard.should_ble_advertise() {
                        None
                    } else {
                        guard.acknowledge_adv_name_updated();
                        let name = guard.state().name;
                        let (scan_buf, scan_len) = build_scan_response(&name);
                        let mut name_vec = Vec::<u8, MAX_NAME_LEN>::new();
                        let _ = name_vec.extend_from_slice(name.as_bytes());
                        Some((scan_buf, scan_len, name_vec))
                    }
                };

                let Some((scan_buf, scan_len, name_vec)) = adv_prep else {
                    // First wait until all pending HCI commands and links are idle so TxRunner has
                    // no live links to emit more ACL packets and the command permit is free.
                    if !wait_hci_idle(&mut peripheral, &hci, RADIO_SHUTDOWN_TIMEOUT).await {
                        match recover_stalled_radio(
                            &mut peripheral,
                            &hci,
                            app,
                            adv_ctrl,
                            RecoveryMode::Shutdown,
                            &mut shutdown_links,
                        )
                        .await
                        {
                            RecoveryOutcome::ResumeRadio => continue,
                            RecoveryOutcome::Quiesced | RecoveryOutcome::Accepted(_) => {}
                        }
                    }
                    // If the last controller write was ACL, flush `esp-radio`'s async
                    // `PACKET_IN_FLIGHT` flag with a synchronous `LeSetAdvData` command now that
                    // all links and commands are idle. If the flush itself stalls past the recovery
                    // bound, request a controlled restart without dropping `BleConnector`.
                    if hci.last_write_was_acl.get() {
                        let flush_adv = Advertisement::ConnectableScannableUndirected {
                            adv_data: &adv_data,
                            scan_data: &[],
                        };
                        match select(
                            peripheral.update_adv_data(flush_adv),
                            Timer::after(RADIO_RECOVERY_TIMEOUT),
                        )
                        .await
                        {
                            Either::First(_) if hci.is_quiesced() => break,
                            Either::First(_) => {
                                // A late event arrived during the flush; loop to handle it cleanly.
                                continue;
                            }
                            Either::Second(()) => {
                                log::warn!(
                                    "BLE controller wedged flushing trailing ACL write; requesting controlled restart"
                                );
                                app.lock().await.request_radio_restart();
                                loop {
                                    hci.hci_event.wait().await;
                                }
                            }
                        }
                    }
                    break;
                };

                let _ = server.set(device_name_char, &name_vec);

                let adv = Advertisement::ConnectableScannableUndirected {
                    adv_data: &adv_data,
                    scan_data: &scan_buf[..scan_len],
                };

                let advertiser = match peripheral
                    .advertise(&AdvertisementParameters::default(), adv)
                    .await
                {
                    Ok(a) => a,
                    Err(err) => {
                        log::warn!("BLE advertise error: {:?}", err);
                        select(Timer::after(Duration::from_millis(500)), adv_ctrl.wait()).await;
                        continue;
                    }
                };

                // Only report success, because the firmware restarts the chip if the radio stays silent.
                app.lock().await.set_ble_connection_state(false, true);

                // Race connection accept against sleep-pause or live rename signals.
                // Dropping `advertiser.accept()` cancels active advertising in `trouble-host`.
                let stops_before = hci.adv_stop_writes.get();
                let outcome = select(advertiser.accept(), adv_ctrl.wait()).await;
                match outcome {
                    Either::First(Ok(c)) => c,
                    Either::First(Err(err)) => {
                        log::warn!("BLE accept error: {:?}", err);
                        continue;
                    }
                    Either::Second(()) => {
                        app.lock().await.set_ble_connection_state(false, false);
                        // Wait for the controller's matching CommandComplete(0x200A) so no late
                        // connection is dropped and `esp-radio`'s `PACKET_IN_FLIGHT` clears before
                        // `run_radio` exits.
                        match wait_adv_stopped_or_accept(&mut peripheral, &hci, stops_before).await
                        {
                            AdvStopOutcome::Accepted(c) => c,
                            AdvStopOutcome::Stopped => continue,
                            AdvStopOutcome::TimedOut(late_conn) => {
                                match recover_stalled_radio(
                                    &mut peripheral,
                                    &hci,
                                    app,
                                    adv_ctrl,
                                    RecoveryMode::StopAdvertising {
                                        stops_before,
                                        late_conn,
                                    },
                                    &mut shutdown_links,
                                )
                                .await
                                {
                                    RecoveryOutcome::Accepted(c) => c,
                                    RecoveryOutcome::Quiesced | RecoveryOutcome::ResumeRadio => {
                                        continue
                                    }
                                }
                            }
                        }
                    }
                }
            };

            let gatt_conn = match conn.with_attribute_server(server) {
                Ok(gc) => gc,
                Err(err) => {
                    log::warn!("BLE GATT attach error: {:?}", err);
                    continue;
                }
            };

            {
                let mut guard = app.lock().await;
                guard.set_ble_connection_state(true, false);
            }
            sync_server_attributes(server, device_name_char, app).await;

            select(
                handle_connection(server, device_name_char, &gatt_conn, app),
                refuse_others(&mut peripheral, &hci.hci_event),
            )
            .await;

            // Drain any second client that connected right as the active client left so it is
            // neither stranded in sleep nor served on the next loop iteration. Do not block or
            // reboot on a vanished refused peer's supervision timeout while the radio stays up;
            // full quiesce runs when exiting `run_radio`.
            while let Some(c) = peripheral.try_accept() {
                drop(c);
            }

            {
                let mut guard = app.lock().await;
                guard.set_ble_connection_state(false, false);
            }
        }
    };

    if let Either::First(result) = select(runner.run(), peripheral_fut).await {
        // The host no longer delivers disconnect events. End the GATT session (including
        // any Bluetooth update) before replacing the stack, even if sleep is now due.
        log::warn!("BLE runner stopped: {:?}", result);
        app.lock().await.set_ble_connection_state(false, false);
        if !matches!(
            select(
                reset_controller(&connector, &hci),
                Timer::after(RADIO_RECOVERY_TIMEOUT)
            )
            .await,
            Either::First(true)
        ) {
            log::warn!("BLE reset failed; requesting controlled restart");
            app.lock().await.request_radio_restart();
            core::future::pending::<()>().await;
        }
    }
}

/// With both host tasks stopped, use a fresh command slot to reset the live controller.
/// Only a successful Reset completion proves advertising and all links have stopped.
/// Never overlap a cancelled transport write or mistake an older reset for ours.
async fn reset_controller<T: Transport>(connector: &T, hci: &HciState) -> bool
where
    T::Error: From<ReadHciError<Infallible>>,
{
    use bt_hci::cmd::{controller_baseband::Reset, SyncCmd};
    use bt_hci::controller::Controller as _;

    if hci.writes_in_flight.get() != 0 || hci.pending_cmds.borrow().contains(&HCI_OP_RESET) {
        return false;
    }
    let controller: ExternalController<_, 1> = ExternalController::new(OneByOne {
        inner: connector,
        state: hci,
    });
    let drain = async {
        let Ok(mut buf) = controller.alloc_buf() else {
            return;
        };
        while controller.read(&mut buf).await.is_ok() {
            yield_now().await;
        }
    };
    matches!(
        select(Reset::new().exec(&controller), drain).await,
        Either::First(Ok(()))
    ) && hci.is_quiesced()
}

/// Turn away every client that connects while another one is being served.
async fn refuse_others<C: Controller, P: PacketPool>(
    peripheral: &mut Peripheral<'_, C, P>,
    hci_event: &Signal<CriticalSectionRawMutex, ()>,
) {
    loop {
        while let Some(c) = peripheral.try_accept() {
            drop(c);
        }
        hci_event.wait().await;
        yield_now().await;
    }
}

async fn sync_device_name<H: BoardHal>(
    server: &BulbGattServer<'_>,
    device_name_char: &Characteristic<Vec<u8, MAX_NAME_LEN>>,
    app: &SharedApp<H>,
) -> usize {
    let guard = app.lock().await;
    let mut nv = Vec::<u8, MAX_NAME_LEN>::new();
    let _ = nv.extend_from_slice(guard.state().name.as_bytes());
    let len = nv.len();
    let _ = server.set(device_name_char, &nv);
    len
}

async fn sync_server_attributes<H: BoardHal>(
    server: &BulbGattServer<'_>,
    device_name_char: &Characteristic<Vec<u8, MAX_NAME_LEN>>,
    app: &SharedApp<H>,
) {
    let guard = app.lock().await;
    set_values(server, guard.gatt_snapshot());
    let mut nv = Vec::<u8, MAX_NAME_LEN>::new();
    let _ = nv.extend_from_slice(guard.state().name.as_bytes());
    let _ = server.set(device_name_char, &nv);
}

/// Set what the client reads.
fn set_values(server: &BulbGattServer<'_>, g: &BleGattSnapshot) {
    let mut sv = Vec::<u8, MAX_PACKET_LEN>::new();
    let _ = sv.extend_from_slice(g.state_bytes());
    let mut fv = Vec::<u8, 36>::new();
    let _ = fv.extend_from_slice(&g.frame_buf);
    let _ = server.set(&server.bulb.state, &sv);
    let _ = server.set(&server.bulb.telemetry, &g.telemetry_buf);
    let _ = server.set(&server.bulb.frame, &fv);
}

fn set_single_value(server: &BulbGattServer<'_>, handle: u16, g: &BleGattSnapshot) -> usize {
    if handle == server.bulb.state.handle {
        let mut sv = Vec::<u8, MAX_PACKET_LEN>::new();
        let _ = sv.extend_from_slice(g.state_bytes());
        let len = sv.len();
        let _ = server.set(&server.bulb.state, &sv);
        len
    } else if handle == server.bulb.telemetry.handle {
        let _ = server.set(&server.bulb.telemetry, &g.telemetry_buf);
        g.telemetry_buf.len()
    } else if handle == server.bulb.frame.handle {
        let mut fv = Vec::<u8, 36>::new();
        let _ = fv.extend_from_slice(&g.frame_buf);
        let len = fv.len();
        let _ = server.set(&server.bulb.frame, &fv);
        len
    } else {
        0
    }
}

fn value_handle_for_uuid(server: &BulbGattServer<'_>, uuid: Uuid) -> Option<u16> {
    if uuid == Uuid::from(uuid_be_to_le(CHAR_STATE_UUID_BYTES)) {
        Some(server.bulb.state.handle)
    } else if uuid == Uuid::from(uuid_be_to_le(CHAR_TELEMETRY_UUID_BYTES)) {
        Some(server.bulb.telemetry.handle)
    } else if uuid == Uuid::from(uuid_be_to_le(CHAR_FRAME_UUID_BYTES)) {
        Some(server.bulb.frame.handle)
    } else if uuid == Uuid::from(uuid_be_to_le(CHAR_UPDATE_UUID_BYTES)) {
        Some(server.bulb.update.handle)
    } else if uuid == Uuid::from(uuid_be_to_le(CHAR_DIAGNOSTICS_UUID_BYTES)) {
        Some(server.bulb.diagnostics.handle)
    } else {
        None
    }
}

async fn sync_single_attribute<H: BoardHal>(
    server: &BulbGattServer<'_>,
    device_name_char: &Characteristic<Vec<u8, MAX_NAME_LEN>>,
    handle: u16,
    att_mtu: u16,
    app: &SharedApp<H>,
) -> usize {
    if handle == device_name_char.handle {
        sync_device_name(server, device_name_char, app).await
    } else if handle == server.bulb.diagnostics.handle {
        let mut buf = [0; MAX_DIAGNOSTICS_LEN];
        let report = app.lock().await.diagnostics();
        let bytes = report.encode(&mut buf);
        let mut value = Vec::<u8, MAX_DIAGNOSTICS_LEN>::new();
        let _ = value.extend_from_slice(bytes);
        let _ = server.set(&server.bulb.diagnostics, &value);
        bytes.len()
    } else if handle == server.bulb.update.handle {
        // An ATT write leaves three bytes less than the MTU for its value.
        let room = usize::from(att_mtu).saturating_sub(3);
        let status = app.lock().await.update_status(room).encode();
        let mut uv = Vec::<u8, MAX_UPDATE_LEN>::new();
        let _ = uv.extend_from_slice(&status);
        let len = uv.len();
        let _ = server.set(&server.bulb.update, &uv);
        len
    } else if handle == server.bulb.state.handle
        || handle == server.bulb.telemetry.handle
        || handle == server.bulb.frame.handle
    {
        let snapshot = app.lock().await.gatt_snapshot().clone();
        set_single_value(server, handle, &snapshot)
    } else {
        0
    }
}

/// Per-characteristic expected next `ReadBlob` offset and total snapshot length for an
/// in-progress long read. Retired whenever a response has fewer bytes remaining than capacity.
#[derive(Default)]
struct ReadContinuations {
    state: Option<(u16, usize)>,
    telemetry: Option<(u16, usize)>,
    frame: Option<(u16, usize)>,
    device_name: Option<(u16, usize)>,
    update: Option<(u16, usize)>,
    diagnostics: Option<(u16, usize)>,
}

impl ReadContinuations {
    fn slot_mut(
        &mut self,
        server: &BulbGattServer<'_>,
        device_name_char: &Characteristic<Vec<u8, MAX_NAME_LEN>>,
        handle: u16,
    ) -> Option<&mut Option<(u16, usize)>> {
        if handle == server.bulb.state.handle {
            Some(&mut self.state)
        } else if handle == server.bulb.telemetry.handle {
            Some(&mut self.telemetry)
        } else if handle == server.bulb.frame.handle {
            Some(&mut self.frame)
        } else if handle == device_name_char.handle {
            Some(&mut self.device_name)
        } else if handle == server.bulb.update.handle {
            Some(&mut self.update)
        } else if handle == server.bulb.diagnostics.handle {
            Some(&mut self.diagnostics)
        } else {
            None
        }
    }

    fn clear(
        &mut self,
        server: &BulbGattServer<'_>,
        device_name_char: &Characteristic<Vec<u8, MAX_NAME_LEN>>,
        handle: u16,
    ) {
        if let Some(slot) = self.slot_mut(server, device_name_char, handle) {
            *slot = None;
        }
    }

    fn take_if(
        &mut self,
        server: &BulbGattServer<'_>,
        device_name_char: &Characteristic<Vec<u8, MAX_NAME_LEN>>,
        handle: u16,
        offset: u16,
    ) -> Option<usize> {
        let slot = self.slot_mut(server, device_name_char, handle)?;
        if let Some((expected, len)) = *slot {
            if expected == offset {
                *slot = None;
                return Some(len);
            }
        }
        None
    }

    fn record(
        &mut self,
        server: &BulbGattServer<'_>,
        device_name_char: &Characteristic<Vec<u8, MAX_NAME_LEN>>,
        handle: u16,
        offset: u16,
        capacity: u16,
        len: usize,
    ) {
        if let Some(slot) = self.slot_mut(server, device_name_char, handle) {
            let remaining = len.saturating_sub(usize::from(offset));
            *slot = if remaining >= usize::from(capacity) && capacity > 0 {
                Some((offset.saturating_add(capacity), len))
            } else {
                None
            };
        }
    }
}

/// Values actually sent to a subscribed client, and the expected `ReadBlob` offset when a
/// notification was truncated to `ATT_MTU - 3`.
struct NotifiedState {
    snapshot: BleGattSnapshot,
    state_cont: Option<u16>,
    telemetry_cont: Option<u16>,
    frame_cont: Option<u16>,
}

impl NotifiedState {
    fn new(snapshot: BleGattSnapshot) -> Self {
        Self {
            snapshot,
            state_cont: None,
            telemetry_cont: None,
            frame_cont: None,
        }
    }

    fn slot_mut(&mut self, server: &BulbGattServer<'_>, handle: u16) -> Option<&mut Option<u16>> {
        if handle == server.bulb.state.handle {
            Some(&mut self.state_cont)
        } else if handle == server.bulb.telemetry.handle {
            Some(&mut self.telemetry_cont)
        } else if handle == server.bulb.frame.handle {
            Some(&mut self.frame_cont)
        } else {
            None
        }
    }

    fn clear_continuation(&mut self, server: &BulbGattServer<'_>, handle: u16) {
        if let Some(slot) = self.slot_mut(server, handle) {
            *slot = None;
        }
    }

    fn take_continuation_if(
        &mut self,
        server: &BulbGattServer<'_>,
        handle: u16,
        offset: u16,
    ) -> bool {
        if let Some(slot) = self.slot_mut(server, handle) {
            if *slot == Some(offset) {
                *slot = None;
                return true;
            }
        }
        false
    }
}

async fn send_reply<'stack, P: PacketPool>(
    replies: &Channel<NoopRawMutex, Reply<'stack, P>, 1>,
    reply: Reply<'stack, P>,
    is_command: bool,
) {
    if is_command {
        // Commands such as Write Without Response carry no ATT reply PDU, so `try_send` finishes
        // immediately without waiting on outbound credits.
        let _ = reply.try_send();
    } else {
        replies.send(reply).await;
    }
}

async fn handle_connection<P: PacketPool, H: BoardHal>(
    server: &BulbGattServer<'_>,
    device_name_char: &Characteristic<Vec<u8, MAX_NAME_LEN>>,
    conn: &GattConnection<'_, '_, P>,
    app: &SharedApp<H>,
) {
    let cmd_handle = server.bulb.command.handle;
    let update_handle = server.bulb.update.handle;
    let notified = RefCell::new(NotifiedState::new(app.lock().await.gatt_snapshot().clone()));
    let replies: Channel<NoopRawMutex, Reply<'_, P>, 1> = Channel::new();
    let notify_now: Signal<NoopRawMutex, ()> = Signal::new();

    let idle_at = Cell::new(Instant::now() + CLIENT_IDLE_TIMEOUT);

    // Receive incoming ATT events independently from outbound reply/notification sends so a full
    // outbound queue while sending a reply never stalls Write-Without-Response bursts and incoming
    // writes never cancel or starve Telemetry/Frame notifications.
    let events_fut = async {
        // Expected next `ReadBlob` offset per characteristic so interleaved reads never mix states.
        let mut read_cont = ReadContinuations::default();
        loop {
            match conn.next().await {
                GattConnectionEvent::Disconnected { .. } => break,
                GattConnectionEvent::Gatt { event } => match event {
                    GattEvent::Read(read_ev) => {
                        idle_at.set(Instant::now() + CLIENT_IDLE_TIMEOUT);
                        // Refresh only the requested characteristic right before a fresh read, and
                        // never between the parts of an in-progress long read.
                        let (handle, offset) = match read_ev.payload().incoming() {
                            AttClient::Request(AttReq::ReadBlob { handle, offset }) => {
                                (handle, offset)
                            }
                            _ => (read_ev.handle(), 0),
                        };
                        let att_mtu = conn.raw().att_mtu();
                        let part_len = att_mtu - 1;
                        if offset == 0 {
                            let len = sync_single_attribute(
                                server,
                                device_name_char,
                                handle,
                                att_mtu,
                                app,
                            )
                            .await;
                            notified.borrow_mut().clear_continuation(server, handle);
                            read_cont.record(server, device_name_char, handle, 0, part_len, len);
                        } else if let Some(len) =
                            read_cont.take_if(server, device_name_char, handle, offset)
                        {
                            read_cont.record(
                                server,
                                device_name_char,
                                handle,
                                offset,
                                part_len,
                                len,
                            );
                        } else if notified
                            .borrow_mut()
                            .take_continuation_if(server, handle, offset)
                        {
                            // Genuine continuation of a notification that was cut to `ATT_MTU - 3`.
                            let len = set_single_value(server, handle, &notified.borrow().snapshot);
                            read_cont.record(
                                server,
                                device_name_char,
                                handle,
                                offset,
                                part_len,
                                len,
                            );
                        } else {
                            // Unmatched ReadBlob: refresh this characteristic from live state so
                            // notifications sent with `store = false` or prior writes cannot leave
                            // stale bytes.
                            let len = sync_single_attribute(
                                server,
                                device_name_char,
                                handle,
                                att_mtu,
                                app,
                            )
                            .await;
                            notified.borrow_mut().clear_continuation(server, handle);
                            read_cont.record(
                                server,
                                device_name_char,
                                handle,
                                offset,
                                part_len,
                                len,
                            );
                        }
                        if let Ok(reply) = read_ev.accept() {
                            replies.send(reply).await;
                        }
                    }
                    GattEvent::Write(write_ev) => {
                        idle_at.set(Instant::now() + CLIENT_IDLE_TIMEOUT);
                        let handle = write_ev.handle();
                        let is_command =
                            matches!(write_ev.payload().incoming(), AttClient::Command(_));
                        if handle == cmd_handle {
                            let now_ms = Instant::now().as_millis();
                            let cmd_copy = write_ev.with_data(|_offset, raw| {
                                let mut v = Vec::<u8, MAX_PACKET_LEN>::new();
                                let _ = v.extend_from_slice(raw);
                                v
                            });
                            let res = {
                                let mut guard = app.lock().await;
                                guard.handle_gatt_command(&cmd_copy, now_ms)
                            };
                            if res.is_ok() {
                                if let Ok(reply) = write_ev.accept() {
                                    send_reply(&replies, reply, is_command).await;
                                }
                                notify_now.signal(());
                            } else if let Ok(reply) =
                                write_ev.reject(AttErrorCode::VALUE_NOT_ALLOWED)
                            {
                                send_reply(&replies, reply, is_command).await;
                            }
                        } else if is_command {
                            // Only the lighting command characteristic supports writes without
                            // responses. Never change a subscription or flash on a Write Command.
                            if let Ok(reply) = write_ev.reject(AttErrorCode::WRITE_NOT_PERMITTED) {
                                send_reply(&replies, reply, true).await;
                            }
                        } else if handle == update_handle {
                            read_cont.clear(server, device_name_char, handle);
                            let now_ms = Instant::now().as_millis();
                            let message = write_ev.with_data(|_offset, raw| {
                                Vec::<u8, MAX_UPDATE_LEN>::from_slice(raw).ok()
                            });
                            let reply = match message {
                                Some(message) => {
                                    let result = app.lock().await.handle_update(
                                        &message,
                                        UpdateLink::Bluetooth,
                                        now_ms,
                                    );
                                    // The sender waits for the reply, which paces it to the flash.
                                    match result {
                                        Ok(()) => write_ev.accept(),
                                        Err(_) => write_ev.reject(AttErrorCode::VALUE_NOT_ALLOWED),
                                    }
                                }
                                None => {
                                    let _ = app.lock().await.handle_update(
                                        &[],
                                        UpdateLink::Bluetooth,
                                        now_ms,
                                    );
                                    write_ev.reject(AttErrorCode::INVALID_ATTRIBUTE_VALUE_LENGTH)
                                }
                            };
                            if let Ok(reply) = reply {
                                send_reply(&replies, reply, is_command).await;
                            }
                        } else if let Ok(reply) = write_ev.accept() {
                            send_reply(&replies, reply, is_command).await;
                        }
                    }
                    GattEvent::Other(other) => {
                        let incoming = other.payload().incoming();
                        let is_command = matches!(incoming, AttClient::Command(_));
                        // The host rejects handle zero. Don't replace an in-progress read
                        // with a new snapshot for a request that will get no data.
                        if let AttClient::Request(AttReq::ReadByType {
                            start: start @ 1..,
                            end,
                            attribute_type,
                        }) = incoming
                        {
                            idle_at.set(Instant::now() + CLIENT_IDLE_TIMEOUT);
                            let by_type_cap = conn.raw().att_mtu().saturating_sub(4);
                            if attribute_type == Uuid::from(characteristic::DEVICE_NAME) {
                                // Android reads the device name by its type.
                                if start <= device_name_char.handle
                                    && device_name_char.handle <= end
                                {
                                    let len = sync_device_name(server, device_name_char, app).await;
                                    read_cont.record(
                                        server,
                                        device_name_char,
                                        device_name_char.handle,
                                        0,
                                        by_type_cap,
                                        len,
                                    );
                                }
                            } else if let Some(handle) =
                                value_handle_for_uuid(server, attribute_type)
                            {
                                if start <= handle && handle <= end {
                                    let len = sync_single_attribute(
                                        server,
                                        device_name_char,
                                        handle,
                                        conn.raw().att_mtu(),
                                        app,
                                    )
                                    .await;
                                    notified.borrow_mut().clear_continuation(server, handle);
                                    // ATT Read By Type Response uses 4 bytes of header + handle
                                    // before the value, so a long value continues at `ATT_MTU - 4`.
                                    read_cont.record(
                                        server,
                                        device_name_char,
                                        handle,
                                        0,
                                        by_type_cap,
                                        len,
                                    );
                                }
                            }
                        }
                        if let Ok(reply) = other.accept() {
                            send_reply(&replies, reply, is_command).await;
                        }
                    }
                    GattEvent::NotAllowed(not_allowed) => {
                        let is_command =
                            matches!(not_allowed.payload().incoming(), AttClient::Command(_));
                        if let Ok(reply) = not_allowed.accept() {
                            send_reply(&replies, reply, is_command).await;
                        }
                    }
                },
                _ => {}
            }
        }
    };

    let outbound_fut = async {
        let mut notify_at = Instant::now() + NOTIFY_INTERVAL;
        let mut next_notify: u8 = 0;
        loop {
            // ATT replies always take priority over notifications.
            if let Ok(reply) = replies.try_receive() {
                reply.send().await;
                continue;
            }
            match select3(replies.receive(), notify_now.wait(), Timer::at(notify_at)).await {
                Either3::First(reply) => {
                    reply.send().await;
                }
                Either3::Second(()) | Either3::Third(()) => {
                    let more =
                        push_one_dirty_notification(server, conn, app, &notified, &mut next_notify)
                            .await;
                    notify_at = if more {
                        Instant::now()
                    } else {
                        Instant::now() + NOTIFY_INTERVAL
                    };
                }
            }
        }
    };

    // Keep the timeout independent of outbound backpressure. Recheck the deadline on
    // wake so bursts of writes need neither a new timer nor a wakeup for each packet.
    let idle_fut = async {
        while Instant::now() < idle_at.get() {
            Timer::at(idle_at.get()).await;
        }
    };
    select3(events_fut, outbound_fut, idle_fut).await;
}

/// Push at most one dirty characteristic in round-robin order (`next_notify`), returning `true` if
/// another characteristic is still dirty and ready to send next.
async fn push_one_dirty_notification<P: PacketPool, H: BoardHal>(
    server: &BulbGattServer<'_>,
    conn: &GattConnection<'_, '_, P>,
    app: &SharedApp<H>,
    notified: &RefCell<NotifiedState>,
    next_notify: &mut u8,
) -> bool {
    let (state_opt, telem_opt, frame_opt) = {
        let guard = app.lock().await;
        let g = guard.gatt_snapshot();
        let s = if g.state_dirty {
            let mut v = Vec::<u8, MAX_PACKET_LEN>::new();
            let _ = v.extend_from_slice(g.state_bytes());
            Some((v, g.state_seq))
        } else {
            None
        };
        let t = if g.telemetry_dirty {
            Some((g.telemetry_buf, g.telemetry_seq))
        } else {
            None
        };
        let f = if g.frame_dirty {
            let mut fv = Vec::<u8, 36>::new();
            let _ = fv.extend_from_slice(&g.frame_buf);
            Some((fv, g.frame_seq))
        } else {
            None
        };
        (s, t, f)
    };

    let dirty_count = usize::from(state_opt.is_some())
        + usize::from(telem_opt.is_some())
        + usize::from(frame_opt.is_some());
    if dirty_count == 0 {
        return false;
    }

    let max_inline = usize::from(conn.raw().att_mtu().saturating_sub(3));
    for step in 0..3u8 {
        let idx = (*next_notify + step) % 3;
        match idx {
            0 => {
                if let Some((sv, seq)) = state_opt {
                    let subscribed = server.bulb.state.should_notify(conn);
                    if server.bulb.state.notify(conn, &sv, false).await.is_ok() {
                        if subscribed {
                            let mut n = notified.borrow_mut();
                            n.snapshot.state_len = sv.len();
                            n.snapshot.state_buf[..sv.len()].copy_from_slice(&sv);
                            n.state_cont = (sv.len() > max_inline).then_some(max_inline as u16);
                        }
                        app.lock().await.acknowledge_gatt_notifications(
                            Some((seq, subscribed)),
                            None,
                            None,
                        );
                        *next_notify = 1;
                        return dirty_count > 1;
                    }
                    return false;
                }
            }
            1 => {
                if let Some((tb, seq)) = telem_opt {
                    let subscribed = server.bulb.telemetry.should_notify(conn);
                    if server.bulb.telemetry.notify(conn, &tb, false).await.is_ok() {
                        if subscribed {
                            let mut n = notified.borrow_mut();
                            n.snapshot.telemetry_buf = tb;
                            n.telemetry_cont = (tb.len() > max_inline).then_some(max_inline as u16);
                        }
                        app.lock().await.acknowledge_gatt_notifications(
                            None,
                            Some((seq, subscribed)),
                            None,
                        );
                        *next_notify = 2;
                        return dirty_count > 1;
                    }
                    return false;
                }
            }
            _ => {
                if let Some((fb, seq)) = frame_opt {
                    let subscribed = server.bulb.frame.should_notify(conn);
                    if server.bulb.frame.notify(conn, &fb, false).await.is_ok() {
                        if subscribed {
                            let mut n = notified.borrow_mut();
                            n.snapshot.frame_buf.copy_from_slice(&fb);
                            n.frame_cont = (fb.len() > max_inline).then_some(max_inline as u16);
                        }
                        app.lock().await.acknowledge_gatt_notifications(
                            None,
                            None,
                            Some((seq, subscribed)),
                        );
                        *next_notify = 0;
                        return dirty_count > 1;
                    }
                    return false;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnect_command_status_error_clears_exact_in_flight_handle() {
        let hci = HciState::new();
        // LE Connection Complete for handles 0x0010 and 0x0020.
        hci.observe_event(&[0x3E, 19, 0x01, 0x00, 0x10, 0x00]);
        hci.observe_event(&[0x3E, 19, 0x0A, 0x00, 0x20, 0x00]);
        assert_eq!(hci.active_handles.borrow().as_slice(), &[0x0010, 0x0020]);

        // Disconnect handle 0x0010 succeeds with CommandStatus(0x00) -> remains pending.
        let _ = hci.begin_cmd(&[0x06, 0x04, 0x03, 0x10, 0x00, 0x13]);
        hci.observe_event(&[0x0F, 0x04, 0x00, 0x01, 0x06, 0x04]);
        assert_eq!(hci.disconnect_pending.borrow().as_slice(), &[0x0010]);

        // Disconnect handle 0x0020 fails with 0x02 (Unknown Connection Identifier).
        // Must clear handle 0x0020 from both disconnect_pending and active_handles while leaving
        // handle 0x0010 intact.
        let _ = hci.begin_cmd(&[0x06, 0x04, 0x03, 0x20, 0x00, 0x13]);
        hci.observe_event(&[0x0F, 0x04, 0x02, 0x01, 0x06, 0x04]);
        assert_eq!(hci.disconnect_pending.borrow().as_slice(), &[0x0010]);
        assert_eq!(hci.active_handles.borrow().as_slice(), &[0x0010]);
        assert!(!hci.is_quiesced());

        // DisconnectionComplete for handle 0x0010 finishes quiescing cleanly.
        hci.observe_event(&[0x05, 0x04, 0x00, 0x10, 0x00, 0x16]);
        assert!(hci.is_quiesced());
    }

    #[test]
    fn hci_reset_and_stop_tracking_maintain_exact_stall_state() {
        let hci = HciState::new();
        let before = hci.adv_stop_writes.get();
        // Until LeSetAdvEnable(false) is actually written, stop_written(Some(before)) is false.
        assert!(hci.has_hci_stall(Some(before)));
        assert!(!hci.adv_stop_done(before));

        // Populate active handle, pending disconnect, pending command, and ACL flag.
        hci.observe_event(&[0x3E, 19, 0x01, 0x00, 0x01, 0x00]);
        let _ = hci.begin_cmd(&[0x06, 0x04, 0x03, 0x01, 0x00, 0x13]);
        hci.last_write_was_acl.set(true);
        assert!(!hci.is_quiesced());

        // HCI Reset CommandComplete clears all pre-reset tracked state.
        hci.observe_event(&[0x0E, 0x04, 0x01, 0x03, 0x0C, 0x00]);
        assert!(hci.is_quiesced());
    }
}
