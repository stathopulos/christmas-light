//! BLE 5.0 GATT Peripheral Server built on `trouble-host`.
//!
//! The board runs it on `esp-radio`. The tests in `bulb-fw-sim` run it on a virtual controller.
//!
//! Exposes the GATT service and characteristics from `bulb_core::protocol`:
//! - Command (Write, WriteWithoutResponse, `<= 128 B`)
//! - State (Read, Notify, `<= 128 B`)
//! - Telemetry (Read, Notify, `23 B`)
//! - Frame (Read, Notify, `36 B`)
//!
//! Legacy Advertising carries AD Flags + 128-bit Service UUID (`build_adv_data`),
//! and Scan Response carries the live `BulbName` (`build_scan_response`).

use core::cell::{Cell, RefCell};
use core::convert::Infallible;

use bt_hci_transport::{PacketKind, PacketToController, PacketToHost, ReadHciError, Transport};
use bulb_core::protocol::{
    CHAR_COMMAND_UUID_BYTES, CHAR_FRAME_UUID_BYTES, CHAR_STATE_UUID_BYTES,
    CHAR_TELEMETRY_UUID_BYTES, SERVICE_UUID_BYTES,
};
use bulb_core::{MAX_NAME_LEN, MAX_PACKET_LEN};
use embassy_futures::select::{select, select3, Either, Either3};
use embassy_futures::yield_now;
use embassy_sync::blocking_mutex::raw::{CriticalSectionRawMutex, NoopRawMutex};
use embassy_sync::channel::Channel;
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use embedded_io::{ErrorType, Write as EmbeddedWrite};
use heapless::Vec;
use trouble_host::att::{AttClient, AttReq};
use trouble_host::prelude::*;

use crate::{
    build_adv_data, build_scan_response, uuid_be_to_le, BleGattSnapshot, BoardHal, FirmwareApp,
    StepOutcome,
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

#[gatt_server]
struct BulbGattServer {
    bulb: BulbService,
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
    telemetry: [u8; 23],

    #[characteristic(uuid = uuid_be_to_le(CHAR_FRAME_UUID_BYTES), read, notify)]
    frame: Vec<u8, 36>,
}

/// Bounded safety timeout when waiting for controller stop/disconnect HCI completion before
/// shutting the radio down.
const RADIO_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(250);
/// HCI LE Set Advertising Enable (0x200A), 1 parameter byte = 0 (disable).
const HCI_LE_SET_ADV_DISABLE: [u8; 4] = [0x0A, 0x20, 0x01, 0x00];

/// Captures the first 4 bytes of an outgoing HCI packet so `OneByOne` can observe advertising-stop
/// commands without allocating.
struct CmdPrefix {
    buf: [u8; 4],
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

/// Shared single-task HCI progress state between `OneByOne` and `run_radio`.
struct HciState {
    hci_event: Signal<CriticalSectionRawMutex, ()>,
    tx_in_flight: Cell<bool>,
    rx_packets: Cell<u32>,
    adv_stop_writes: Cell<u32>,
    adv_stop_rx_target: Cell<u32>,
}

impl HciState {
    fn new() -> Self {
        Self {
            hci_event: Signal::new(),
            tx_in_flight: Cell::new(false),
            rx_packets: Cell::new(0),
            adv_stop_writes: Cell::new(0),
            adv_stop_rx_target: Cell::new(0),
        }
    }

    fn rx_reached(&self, target: u32) -> bool {
        self.rx_packets.get().wrapping_sub(target) < u32::MAX / 2
    }
}

/// Lets the server deal with each packet before the host stack takes the next one, and wakes the
/// peripheral task whenever an HCI packet arrives or finishes transmitting so late or unwanted
/// connections are handled and shutdown waits for controller completion without fixed delays.
struct OneByOne<'a, T> {
    inner: T,
    state: &'a HciState,
}

impl<T: ErrorType> ErrorType for OneByOne<'_, T> {
    type Error = T::Error;
}

impl<T: Transport> Transport for OneByOne<'_, T> {
    async fn read<'a, P: PacketToHost<'a>>(&self, rx: &'a mut [u8]) -> Result<P, Self::Error> {
        yield_now().await;
        let pkt = self.inner.read(rx).await?;
        self.state
            .rx_packets
            .set(self.state.rx_packets.get().wrapping_add(1));
        self.state.hci_event.signal(());
        Ok(pkt)
    }

    async fn write<P: PacketToController>(&self, tx: &P) -> Result<(), Self::Error> {
        let mut is_adv_disable = false;
        if P::KIND == PacketKind::Cmd && tx.size() == HCI_LE_SET_ADV_DISABLE.len() {
            let mut prefix = CmdPrefix {
                buf: [0; 4],
                len: 0,
            };
            if tx.write_hci(&mut prefix).is_ok()
                && prefix.len == 4
                && prefix.buf == HCI_LE_SET_ADV_DISABLE
            {
                is_adv_disable = true;
            }
        }
        self.state.tx_in_flight.set(true);
        let res = self.inner.write(tx).await;
        if is_adv_disable {
            self.state
                .adv_stop_rx_target
                .set(self.state.rx_packets.get().wrapping_add(1));
            self.state
                .adv_stop_writes
                .set(self.state.adv_stop_writes.get().wrapping_add(1));
        }
        self.state.tx_in_flight.set(false);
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
    table.add_service(Service::new(service::GATT));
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

/// Wait for `LeSetAdvEnable(false)` to complete in the controller (clearing `esp-radio`'s
/// `PACKET_IN_FLIGHT` and stopping advertising) while accepting any late client that connected
/// before advertising stopped.
async fn wait_adv_stopped_or_accept<'d, C: Controller, P: PacketPool>(
    peripheral: &mut Peripheral<'d, C, P>,
    hci: &HciState,
    stops_before: u32,
) -> Option<Connection<'d, P>> {
    let deadline = Instant::now() + RADIO_SHUTDOWN_TIMEOUT;
    loop {
        yield_now().await;
        if let Some(c) = peripheral.try_accept() {
            return Some(c);
        }
        if hci.adv_stop_writes.get() != stops_before
            && !hci.tx_in_flight.get()
            && hci.rx_reached(hci.adv_stop_rx_target.get())
        {
            return None;
        }
        match select(hci.hci_event.wait(), Timer::at(deadline)).await {
            Either::First(()) => {}
            Either::Second(()) => return peripheral.try_accept(),
        }
    }
}

/// Wait until any in-flight HCI write finishes and `rx_packets` reaches `rx_target` so the
/// controller is not dropped mid-command or mid-disconnect.
async fn wait_hci_quiesced(hci: &HciState, rx_target: u32) {
    let deadline = Instant::now() + RADIO_SHUTDOWN_TIMEOUT;
    loop {
        yield_now().await;
        if !hci.tx_in_flight.get() && hci.rx_reached(rx_target) {
            return;
        }
        match select(hci.hci_event.wait(), Timer::at(deadline)).await {
            Either::First(()) => {}
            Either::Second(()) => return,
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
        inner: connector,
        state: &hci,
    });
    let mut resources: HostResources<DefaultPacketPool, CONNECTIONS_MAX, L2CAP_CHANNELS_MAX> =
        HostResources::new();
    let stack = trouble_host::new(controller, &mut resources)
        .set_random_address(address)
        .build();
    let mut runner = stack.runner();
    let mut peripheral = stack.peripheral();

    let runner_fut = async {
        loop {
            if let Err(err) = runner.run().await {
                log::warn!("BLE runner error: {:?}", err);
            }
        }
    };

    let peripheral_fut = async {
        let adv_data = build_adv_data();
        loop {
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
                        // Wait for the controller to finish disabling advertising so no late
                        // connection is dropped and `esp-radio`'s `PACKET_IN_FLIGHT` clears before
                        // `run_radio` exits.
                        match wait_adv_stopped_or_accept(&mut peripheral, &hci, stops_before).await
                        {
                            Some(c) => c,
                            None => continue,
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
            // neither stranded in sleep nor served on the next loop iteration.
            let rx_before_refuse = hci.rx_packets.get();
            let mut refused: u32 = 0;
            while let Some(c) = peripheral.try_accept() {
                drop(c);
                refused = refused.saturating_add(1);
            }
            if refused > 0 {
                // Wait for CommandStatus + DisconnectionComplete for each refused link before
                // potentially tearing down the radio.
                wait_hci_quiesced(&hci, rx_before_refuse.wrapping_add(refused * 2)).await;
            }

            {
                let mut guard = app.lock().await;
                guard.set_ble_connection_state(false, false);
            }
        }
        // Never drop `BleConnector` mid-HCI-write (`esp-radio` keeps `PACKET_IN_FLIGHT` static).
        wait_hci_quiesced(&hci, hci.rx_packets.get()).await;
    };

    select(runner_fut, peripheral_fut).await;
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
    } else {
        None
    }
}

async fn sync_single_attribute<H: BoardHal>(
    server: &BulbGattServer<'_>,
    device_name_char: &Characteristic<Vec<u8, MAX_NAME_LEN>>,
    handle: u16,
    app: &SharedApp<H>,
) -> usize {
    if handle == device_name_char.handle {
        sync_device_name(server, device_name_char, app).await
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
        } else {
            None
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
    let notified = RefCell::new(NotifiedState::new(app.lock().await.gatt_snapshot().clone()));
    let replies: Channel<NoopRawMutex, Reply<'_, P>, 1> = Channel::new();
    let notify_now: Signal<NoopRawMutex, ()> = Signal::new();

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
                        // Refresh only the requested characteristic right before a fresh read, and
                        // never between the parts of an in-progress long read.
                        let (handle, offset) = match read_ev.payload().incoming() {
                            AttClient::Request(AttReq::ReadBlob { handle, offset }) => {
                                (handle, offset)
                            }
                            _ => (read_ev.handle(), 0),
                        };
                        let part_len = conn.raw().att_mtu() - 1;
                        if offset == 0 {
                            let len =
                                sync_single_attribute(server, device_name_char, handle, app).await;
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
                            // notifications sent with `store = false` cannot leave stale bytes.
                            let len =
                                sync_single_attribute(server, device_name_char, handle, app).await;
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
                        } else if let Ok(reply) = write_ev.accept() {
                            send_reply(&replies, reply, is_command).await;
                        }
                    }
                    GattEvent::Other(other) => {
                        let incoming = other.payload().incoming();
                        let is_command = matches!(incoming, AttClient::Command(_));
                        if let AttClient::Request(AttReq::ReadByType {
                            start,
                            end,
                            attribute_type,
                        }) = incoming
                        {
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

    select(events_fut, outbound_fut).await;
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
