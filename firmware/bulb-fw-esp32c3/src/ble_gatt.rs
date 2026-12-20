//! BLE 5.0 GATT Peripheral Server built on `esp-radio` + `trouble-host`.
//!
//! Exposes the exact `bulb-core` GATT service and characteristics:
//! - Service:   `c1050001-b01b-4c48-9a54-786d61730001`
//! - Command:   `c1050002-b01b-4c48-9a54-786d61730001` (Write, WriteWithoutResponse, `<= 128 B`)
//! - State:     `c1050003-b01b-4c48-9a54-786d61730001` (Read, Notify, `<= 128 B`)
//! - Telemetry: `c1050004-b01b-4c48-9a54-786d61730001` (Read, Notify, `23 B`)
//! - Frame:     `c1050005-b01b-4c48-9a54-786d61730001` (Read, Notify, `36 B`)
//!
//! Legacy Advertising carries AD Flags + 128-bit Service UUID (`bulb_fw_core::build_adv_data`),
//! and Scan Response carries the live `BulbName` (`bulb_fw_core::build_scan_response`).

use bulb_core::MAX_PACKET_LEN;
use bulb_fw_core::{build_adv_data, build_scan_response};
use embassy_futures::join::join;
use embassy_futures::select::{select, Either};
use embassy_time::{Duration, Instant, Timer};
use esp_radio::ble::controller::BleConnector;
use heapless::Vec;
use trouble_host::prelude::*;

use crate::SharedApp;

/// Maximum simultaneous BLE connections (1 control app at a time keeps SRAM lean).
const CONNECTIONS_MAX: usize = 1;
/// L2CAP channels (ATT + signaling).
const L2CAP_CHANNELS_MAX: usize = 2;

#[gatt_server]
struct BulbGattServer {
    bulb: BulbService,
}

#[gatt_service(uuid = "c1050001-b01b-4c48-9a54-786d61730001")]
struct BulbService {
    #[characteristic(
        uuid = "c1050002-b01b-4c48-9a54-786d61730001",
        write,
        write_without_response
    )]
    command: Vec<u8, MAX_PACKET_LEN>,

    #[characteristic(uuid = "c1050003-b01b-4c48-9a54-786d61730001", read, notify)]
    state: Vec<u8, MAX_PACKET_LEN>,

    #[characteristic(uuid = "c1050004-b01b-4c48-9a54-786d61730001", read, notify)]
    telemetry: [u8; 23],

    #[characteristic(uuid = "c1050005-b01b-4c48-9a54-786d61730001", read, notify)]
    frame: Vec<u8, 36>,
}

/// Run the BLE HCI runner + GATT peripheral advertising/connection loop indefinitely.
pub async fn run_ble_peripheral(
    connector: BleConnector<'static>,
    app: &'static SharedApp,
    bd_addr_bytes: [u8; 6],
) -> ! {
    let controller: ExternalController<_, 20> = ExternalController::new(connector);
    let mut resources: HostResources<_, DefaultPacketPool, CONNECTIONS_MAX, L2CAP_CHANNELS_MAX> =
        HostResources::new();
    let address = Address::random(bd_addr_bytes);
    let stack = trouble_host::new(controller, &mut resources)
        .set_random_address(address)
        .build();
    let mut runner = stack.runner();
    let mut peripheral = stack.peripheral();

    let server = BulbGattServer::new_with_config(GapConfig::Peripheral(PeripheralConfig {
        name: "Christmas Bulb",
        appearance: &appearance::light_fixtures::GENERIC_LIGHT_FIXTURES,
    }))
    .expect("GATT server init");

    // Seed initial characteristic values from booted FirmwareApp
    sync_server_attributes(&server, app).await;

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
            // Rebuild scan response each advertising cycle so renames propagate cleanly
            let (scan_buf, scan_len) = {
                let mut guard = app.lock().await;
                guard.set_ble_connection_state(false, true);
                guard.acknowledge_adv_name_updated();
                build_scan_response(&guard.state().name)
            };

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

            let conn = match advertiser.accept().await {
                Ok(c) => c,
                Err(err) => {
                    log::warn!("BLE accept error: {:?}", err);
                    continue;
                }
            };

            let gatt_conn = match conn.with_attribute_server(&server) {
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
            sync_server_attributes(&server, app).await;

            handle_connection(&server, &gatt_conn, app).await;

            {
                let mut guard = app.lock().await;
                guard.set_ble_connection_state(false, false);
            }
        }
    };

    join(runner_fut, peripheral_fut).await;
    unreachable!()
}

async fn sync_server_attributes(server: &BulbGattServer<'_>, app: &'static SharedApp) {
    let (state_vec, telemetry, frame_vec) = {
        let guard = app.lock().await;
        let g = guard.gatt_snapshot();
        let mut sv = Vec::<u8, MAX_PACKET_LEN>::new();
        let _ = sv.extend_from_slice(g.state_bytes());
        let mut fv = Vec::<u8, 36>::new();
        let _ = fv.extend_from_slice(&g.frame_buf);
        (sv, g.telemetry_buf, fv)
    };
    let _ = server.set(&server.bulb.state, &state_vec);
    let _ = server.set(&server.bulb.telemetry, &telemetry);
    let _ = server.set(&server.bulb.frame, &frame_vec);
}

async fn handle_connection<P: PacketPool>(
    server: &BulbGattServer<'_>,
    conn: &GattConnection<'_, '_, P>,
    app: &'static SharedApp,
) {
    let cmd_handle = server.bulb.command.handle;
    let state_handle = server.bulb.state.handle;
    let telem_handle = server.bulb.telemetry.handle;
    let frame_handle = server.bulb.frame.handle;

    loop {
        match select(conn.next(), Timer::after(Duration::from_millis(120))).await {
            Either::First(event) => match event {
                GattConnectionEvent::Disconnected { .. } => break,
                GattConnectionEvent::Gatt { event } => match event {
                    GattEvent::Read(read_ev) => {
                        let handle = read_ev.handle();
                        // Refresh attribute buffer right before read response so reads are always fresh
                        if handle == state_handle
                            || handle == telem_handle
                            || handle == frame_handle
                        {
                            sync_server_attributes(server, app).await;
                        }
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
                                sync_server_attributes(server, app).await;
                                if let Ok(reply) = write_ev.accept() {
                                    reply.send().await;
                                }
                                push_dirty_notifications(server, conn, app).await;
                            } else if let Ok(reply) =
                                write_ev.reject(AttErrorCode::VALUE_NOT_ALLOWED)
                            {
                                reply.send().await;
                            }
                        } else if let Ok(reply) = write_ev.accept() {
                            reply.send().await;
                        }
                    }
                    other => {
                        if let Ok(reply) = other.accept() {
                            reply.send().await;
                        }
                    }
                },
                _ => {}
            },
            Either::Second(()) => {
                // Periodic notification push for live telemetry / frame / state changes
                push_dirty_notifications(server, conn, app).await;
            }
        }
    }
}

async fn push_dirty_notifications<P: PacketPool>(
    server: &BulbGattServer<'_>,
    conn: &GattConnection<'_, '_, P>,
    app: &'static SharedApp,
) {
    let (state_opt, telem_opt, frame_opt) = {
        let mut guard = app.lock().await;
        let g = guard.gatt_snapshot();
        let s = if g.state_dirty {
            let mut v = Vec::<u8, MAX_PACKET_LEN>::new();
            let _ = v.extend_from_slice(g.state_bytes());
            Some(v)
        } else {
            None
        };
        let t = if g.telemetry_dirty {
            Some(g.telemetry_buf)
        } else {
            None
        };
        let f = if g.frame_dirty {
            let mut fv = Vec::<u8, 36>::new();
            let _ = fv.extend_from_slice(&g.frame_buf);
            Some(fv)
        } else {
            None
        };
        guard.acknowledge_gatt_notifications(s.is_some(), t.is_some(), f.is_some());
        (s, t, f)
    };

    if let Some(sv) = state_opt {
        let _ = server.bulb.state.notify(conn, &sv, true).await;
    }
    if let Some(tb) = telem_opt {
        let _ = server.bulb.telemetry.notify(conn, &tb, true).await;
    }
    if let Some(fb) = frame_opt {
        let _ = server.bulb.frame.notify(conn, &fb, true).await;
    }
}
