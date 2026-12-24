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

use core::cell::RefCell;
use core::convert::Infallible;

use bt_hci_transport::{PacketToController, PacketToHost, ReadHciError, Transport};
use bulb_core::protocol::{
    CHAR_COMMAND_UUID_BYTES, CHAR_FRAME_UUID_BYTES, CHAR_STATE_UUID_BYTES,
    CHAR_TELEMETRY_UUID_BYTES, SERVICE_UUID_BYTES,
};
use bulb_core::update::{CHAR_UPDATE_UUID_BYTES, MAX_UPDATE_LEN};
use bulb_core::{MAX_NAME_LEN, MAX_PACKET_LEN, TELEMETRY_LEN};
use embassy_futures::select::{select, Either};
use embassy_futures::yield_now;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use embedded_io::ErrorType;
use heapless::Vec;
use trouble_host::att::{AttClient, AttReq};
use trouble_host::prelude::*;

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
/// Time for the controller to stop advertising and report a last connection.
const ADVERTISING_STOP_TIME: Duration = Duration::from_millis(20);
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
    telemetry: [u8; TELEMETRY_LEN],

    #[characteristic(uuid = uuid_be_to_le(CHAR_FRAME_UUID_BYTES), read, notify)]
    frame: Vec<u8, 36>,

    // Last, so that the handles above stay the same for phones that remember them.
    #[characteristic(uuid = uuid_be_to_le(CHAR_UPDATE_UUID_BYTES), read, write)]
    update: Vec<u8, MAX_UPDATE_LEN>,
}

/// Lets the server deal with each packet before the host stack takes the next one. The stack keeps
/// eight messages for the server and ends the connection when there are more, which happens when a
/// burst of commands arrives while the firmware is busy. The server also has to see a connection
/// that fails at once. The controller has stopped advertising for it.
struct OneByOne<T>(T);

impl<T: ErrorType> ErrorType for OneByOne<T> {
    type Error = T::Error;
}

impl<T: Transport> Transport for OneByOne<T> {
    async fn read<'a, P: PacketToHost<'a>>(&self, rx: &'a mut [u8]) -> Result<P, Self::Error> {
        yield_now().await;
        self.0.read(rx).await
    }

    async fn write<P: PacketToController>(&self, tx: &P) -> Result<(), Self::Error> {
        self.0.write(tx).await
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
            let guard = app.lock().await;
            adv_ctrl.reset();
            guard.drivers_wanted()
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
    let controller: ExternalController<_, 20> = ExternalController::new(OneByOne(connector));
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
            // Check whether advertising is allowed right now and capture the latest BulbName.
            // Resetting `adv_ctrl` inside the lock avoids missing a wake/sleep/rename signal.
            let adv_prep = {
                let mut guard = app.lock().await;
                adv_ctrl.reset();
                guard.set_ble_connection_state(false, false);
                if !guard.drivers_wanted() {
                    break;
                }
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
                // Sleeping outside a BLE wake window: keep advertising paused until signaled.
                adv_ctrl.wait().await;
                continue;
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
                    Timer::after(Duration::from_millis(500)).await;
                    continue;
                }
            };

            // Only report success, because the firmware restarts the chip if the radio stays silent.
            app.lock().await.set_ble_connection_state(false, true);

            // Race connection accept against sleep-pause or live rename signals.
            // Dropping `advertiser.accept()` cancels active advertising in `trouble-host`.
            let conn = match select(advertiser.accept(), adv_ctrl.wait()).await {
                Either::First(Ok(c)) => c,
                Either::First(Err(err)) => {
                    log::warn!("BLE accept error: {:?}", err);
                    continue;
                }
                Either::Second(()) => {
                    app.lock().await.set_ble_connection_state(false, false);
                    // A client can still connect until the controller has stopped. Left alone, it
                    // would get no answers, and advertising again would invite another one.
                    Timer::after(ADVERTISING_STOP_TIME).await;
                    match peripheral.try_accept() {
                        Some(c) => c,
                        None => continue,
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
                refuse_others(&mut peripheral),
            )
            .await;

            {
                let mut guard = app.lock().await;
                guard.set_ble_connection_state(false, false);
            }
        }
        // Give the controller time to stop advertising before it is switched off.
        Timer::after(Duration::from_millis(50)).await;
    };

    select(runner_fut, peripheral_fut).await;
}

/// Turn away every client that connects while another one is being served.
async fn refuse_others<C: Controller, P: PacketPool>(peripheral: &mut Peripheral<'_, C, P>) {
    loop {
        drop(peripheral.try_accept());
        Timer::after(NOTIFY_INTERVAL).await;
    }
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

async fn handle_connection<P: PacketPool, H: BoardHal>(
    server: &BulbGattServer<'_>,
    device_name_char: &Characteristic<Vec<u8, MAX_NAME_LEN>>,
    conn: &GattConnection<'_, '_, P>,
    app: &SharedApp<H>,
) {
    let cmd_handle = server.bulb.command.handle;
    let update_handle = server.bulb.update.handle;

    let mut notify_at = Instant::now() + NOTIFY_INTERVAL;
    // The values that the client was last notified of.
    let notified = RefCell::new(app.lock().await.gatt_snapshot().clone());
    // Attribute and offset at which a read of a long value would go on.
    let mut next_part = None;
    loop {
        // Messages from the client come first. One that arrives while a notification waits for
        // room in the send queue interrupts it, and what was not sent stays marked as changed.
        // Otherwise a burst of writes overflows the receive queue, which drops the last ones.
        let notify = async {
            Timer::at(notify_at).await;
            push_dirty_notifications(server, conn, app, &notified).await;
        };
        match select(conn.next(), notify).await {
            Either::First(event) => match event {
                GattConnectionEvent::Disconnected { .. } => break,
                GattConnectionEvent::Gatt { event } => match event {
                    GattEvent::Read(read_ev) => {
                        // Refresh the values right before a read, but not between the parts of a
                        // long one. The client would put together pieces of different states.
                        let (handle, offset) = match read_ev.payload().incoming() {
                            AttClient::Request(AttReq::ReadBlob { handle, offset }) => {
                                (handle, offset)
                            }
                            _ => (read_ev.handle(), 0),
                        };
                        if handle == update_handle {
                            // An ATT write leaves three bytes less than the MTU for its value.
                            let room = usize::from(conn.raw().att_mtu()) - 3;
                            let status = app.lock().await.update_status(room).encode();
                            let _ =
                                server.set(&server.bulb.update, &status.iter().copied().collect());
                        } else if offset == 0 {
                            sync_server_attributes(server, device_name_char, app).await;
                        } else if next_part != Some((handle, offset)) {
                            // Not a read that began here, so the rest of a notification that was
                            // cut to the MTU.
                            set_values(server, &notified.borrow());
                        }
                        let part_len = conn.raw().att_mtu() - 1;
                        next_part = Some((handle, offset.saturating_add(part_len)));
                        if let Ok(reply) = read_ev.accept() {
                            reply.send().await;
                        }
                    }
                    GattEvent::Write(write_ev) => {
                        let handle = write_ev.handle();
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
                                    reply.send().await;
                                }
                                notify_at = Instant::now();
                            } else if let Ok(reply) =
                                write_ev.reject(AttErrorCode::VALUE_NOT_ALLOWED)
                            {
                                reply.send().await;
                            }
                        } else if handle == update_handle {
                            let now_ms = Instant::now().as_millis();
                            let message = write_ev.with_data(|_offset, raw| {
                                raw.iter()
                                    .copied()
                                    .take(MAX_UPDATE_LEN)
                                    .collect::<Vec<u8, MAX_UPDATE_LEN>>()
                            });
                            let result = app.lock().await.handle_update(
                                &message,
                                UpdateLink::Bluetooth,
                                now_ms,
                            );
                            // The sender waits for the reply, which paces it to the flash.
                            let reply = match result {
                                Ok(()) => write_ev.accept(),
                                Err(_) => write_ev.reject(AttErrorCode::VALUE_NOT_ALLOWED),
                            };
                            if let Ok(reply) = reply {
                                reply.send().await;
                            }
                        } else if let Ok(reply) = write_ev.accept() {
                            reply.send().await;
                        }
                    }
                    other => {
                        // Android reads the device name by its type, which ends up here.
                        sync_server_attributes(server, device_name_char, app).await;
                        if let Ok(reply) = other.accept() {
                            reply.send().await;
                        }
                    }
                },
                _ => {}
            },
            Either::Second(()) => notify_at = Instant::now() + NOTIFY_INTERVAL,
        }
    }
}

async fn push_dirty_notifications<P: PacketPool, H: BoardHal>(
    server: &BulbGattServer<'_>,
    conn: &GattConnection<'_, '_, P>,
    app: &SharedApp<H>,
    notified: &RefCell<BleGattSnapshot>,
) {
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

    if let Some((sv, seq)) = state_opt {
        let subscribed = server.bulb.state.should_notify(conn);
        if server.bulb.state.notify(conn, &sv, false).await.is_ok() {
            {
                let mut notified = notified.borrow_mut();
                notified.state_len = sv.len();
                notified.state_buf[..sv.len()].copy_from_slice(&sv);
            }
            app.lock()
                .await
                .acknowledge_gatt_notifications(Some((seq, subscribed)), None, None);
        }
    }
    if let Some((tb, seq)) = telem_opt {
        let subscribed = server.bulb.telemetry.should_notify(conn);
        if server.bulb.telemetry.notify(conn, &tb, false).await.is_ok() {
            notified.borrow_mut().telemetry_buf = tb;
            app.lock()
                .await
                .acknowledge_gatt_notifications(None, Some((seq, subscribed)), None);
        }
    }
    if let Some((fb, seq)) = frame_opt {
        let subscribed = server.bulb.frame.should_notify(conn);
        if server.bulb.frame.notify(conn, &fb, false).await.is_ok() {
            notified.borrow_mut().frame_buf.copy_from_slice(&fb);
            app.lock()
                .await
                .acknowledge_gatt_notifications(None, None, Some((seq, subscribed)));
        }
    }
}
