//! WebSocket & HTTP Firmware Simulator Bridge (`bulb-fw-sim`).
//!
//! Speaks the exact `bulb_client::{WsClientMessage, WsServerMessage, WsDeviceSnapshot}` schema
//! so `bulb --transport ws --ws-url ws://127.0.0.1:9754/ws` (and the web app) can interact live
//! with the actual `bulb-fw-core` firmware running on the simulated Rev A PCB!

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use bulb_client::{decode_hex, encode_hex, WsClientMessage, WsDeviceSnapshot, WsServerMessage};
use bulb_core::text_cmd::TextResult;
use bulb_fw_core::{FW_VERSION_MAJOR, FW_VERSION_MINOR, FW_VERSION_PATCH, HW_REV_A};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{broadcast, mpsc, RwLock};

use crate::board::VirtualBoard;

const DEVICE_ID: &str = "fw-sim-1";

/// Shared live virtual firmware server state.
pub struct FirmwareSimServer {
    board: RwLock<VirtualBoard>,
    broadcast_tx: broadcast::Sender<String>,
    connected_clients: AtomicUsize,
}

impl FirmwareSimServer {
    pub fn new() -> Arc<Self> {
        let mut board = VirtualBoard::new();
        // Let boost settle and render initial boot frame immediately
        board.advance(20, 4);
        board.app.set_ble_connection_state(false, true);
        let (broadcast_tx, _) = broadcast::channel(256);
        Arc::new(Self {
            board: RwLock::new(board),
            broadcast_tx,
            connected_clients: AtomicUsize::new(0),
        })
    }

    fn snapshot_from_board(board: &VirtualBoard) -> WsDeviceSnapshot {
        let gatt = board.app.gatt_snapshot();
        WsDeviceSnapshot {
            id: DEVICE_ID.to_string(),
            name: board.app.state().name.to_string(),
            state: *board.app.state(),
            telemetry: board.app.telemetry(),
            frame: Some(board.app.hal().physical_leds()),
            state_hex: Some(encode_hex(gatt.state_bytes())),
            telemetry_hex: Some(encode_hex(&gatt.telemetry_buf)),
            frame_hex: Some(encode_hex(&gatt.frame_buf)),
        }
    }

    fn broadcast_msg(&self, msg: &WsServerMessage) {
        if let Ok(text) = serde_json::to_string(msg) {
            let _ = self.broadcast_tx.send(text);
        }
    }

    async fn broadcast_updates(&self) {
        let snap = {
            let guard = self.board.read().await;
            Self::snapshot_from_board(&guard)
        };
        if let Some(hex) = &snap.state_hex {
            self.broadcast_msg(&WsServerMessage::GattNotify {
                device_id: DEVICE_ID.to_string(),
                characteristic: "state".to_string(),
                hex: hex.clone(),
                req_id: None,
            });
        }
        if let Some(hex) = &snap.telemetry_hex {
            self.broadcast_msg(&WsServerMessage::GattNotify {
                device_id: DEVICE_ID.to_string(),
                characteristic: "telemetry".to_string(),
                hex: hex.clone(),
                req_id: None,
            });
        }
        self.broadcast_msg(&WsServerMessage::Devices {
            devices: vec![snap],
        });
    }
}

/// Build the Axum router serving `/ws`, `/api/devices`, `/api/hardware`, and `/api/console`.
pub fn build_router(hub: Arc<FirmwareSimServer>) -> Router {
    Router::new()
        .route("/ws", get(ws_handler))
        .route("/api/devices", get(http_devices))
        .route("/api/hardware", get(http_hardware))
        .route("/api/console", post(http_console))
        .with_state(hub)
}

/// Handle to an in-process ephemeral `FirmwareSimServer` bound on `127.0.0.1:0`.
/// Aborts background server and simulator ticker tasks automatically on drop.
pub struct EphemeralSimServer {
    pub addr: SocketAddr,
    server_task: tokio::task::JoinHandle<()>,
    ticker_task: tokio::task::JoinHandle<()>,
}

impl EphemeralSimServer {
    pub fn ws_url(&self) -> String {
        format!("ws://{}/ws", self.addr)
    }
}

impl Drop for EphemeralSimServer {
    fn drop(&mut self) {
        self.server_task.abort();
        self.ticker_task.abort();
    }
}

/// Start an in-process `FirmwareSimServer` on an OS-assigned loopback port (`127.0.0.1:0`).
pub async fn spawn_ephemeral_sim_server() -> Result<EphemeralSimServer, std::io::Error> {
    let hub = FirmwareSimServer::new();
    let ticker = Arc::clone(&hub);
    let ticker_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(33));
        loop {
            interval.tick().await;
            let mut guard = ticker.board.write().await;
            guard.advance(33, 16);
        }
    });

    let app = build_router(hub);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    Ok(EphemeralSimServer {
        addr,
        server_task,
        ticker_task,
    })
}

/// Run the live virtual Rev A firmware server on `host:port` until Ctrl-C.
pub async fn run_firmware_sim_server(
    host: &str,
    port: u16,
) -> Result<(), Box<dyn std::error::Error>> {
    let hub = FirmwareSimServer::new();

    // Background 30 Hz firmware tick loop updating the board model and SK6812 waveforms
    let ticker = Arc::clone(&hub);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(33));
        loop {
            interval.tick().await;
            let mut guard = ticker.board.write().await;
            guard.advance(33, 16);
        }
    });

    let app = build_router(hub);
    let addr: SocketAddr = format!("{host}:{port}").parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!(
        "Virtual Rev A Firmware Bridge listening on http://{addr} (fw {FW_VERSION_MAJOR}.{FW_VERSION_MINOR}.{FW_VERSION_PATCH} hw_rev {HW_REV_A})"
    );
    println!("  WebSocket (bulb-cli compatible): ws://{addr}/ws");
    println!("  Hardware PCB diagnostics:        http://{addr}/api/hardware");
    println!("  USB console HTTP endpoint:       POST http://{addr}/api/console");

    axum::serve(listener, app).await?;
    Ok(())
}

async fn http_devices(State(hub): State<Arc<FirmwareSimServer>>) -> impl IntoResponse {
    let guard = hub.board.read().await;
    let snap = FirmwareSimServer::snapshot_from_board(&guard);
    Json(json!({ "devices": [snap] }))
}

async fn http_hardware(State(hub): State<Arc<FirmwareSimServer>>) -> impl IntoResponse {
    let guard = hub.board.read().await;
    Json(guard.pcb_snapshot())
}

#[derive(Deserialize)]
struct ConsoleReq {
    line: String,
}

async fn http_console(
    State(hub): State<Arc<FirmwareSimServer>>,
    Json(req): Json<ConsoleReq>,
) -> impl IntoResponse {
    let (ok, output, snap) = {
        let mut guard = hub.board.write().await;
        let (ok, output) = guard.console_cmd(&req.line);
        guard.advance(16, 8);
        (ok, output, guard.pcb_snapshot())
    };
    hub.broadcast_updates().await;
    Json(json!({ "ok": ok, "output": output, "hardware": snap }))
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(hub): State<Arc<FirmwareSimServer>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws_socket(socket, hub))
}

async fn handle_ws_socket(socket: WebSocket, hub: Arc<FirmwareSimServer>) {
    let (mut sender, mut receiver) = socket.split();
    let mut bcast_rx = hub.broadcast_tx.subscribe();
    let (direct_tx, mut direct_rx) = mpsc::unbounded_channel::<String>();

    let send_direct = |msg: &WsServerMessage| {
        if let Ok(txt) = serde_json::to_string(msg) {
            let _ = direct_tx.send(txt);
        }
    };

    // Track active WS clients and send initial device snapshot only to this socket
    hub.connected_clients.fetch_add(1, Ordering::AcqRel);
    {
        let mut guard = hub.board.write().await;
        // A WebSocket client does not have to wait for the next wake window.
        guard.step_now();
        guard.app.set_ble_connection_state(true, false);
        send_direct(&WsServerMessage::Devices {
            devices: vec![FirmwareSimServer::snapshot_from_board(&guard)],
        });
    }

    let send_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                direct = direct_rx.recv() => {
                    let Some(msg) = direct else { break };
                    if sender.send(Message::Text(msg.into())).await.is_err() {
                        break;
                    }
                }
                bcast = bcast_rx.recv() => {
                    let Ok(msg) = bcast else { continue };
                    if sender.send(Message::Text(msg.into())).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    while let Some(Ok(msg)) = receiver.next().await {
        let Message::Text(text) = msg else { continue };
        let Ok(client_msg) = serde_json::from_str::<WsClientMessage>(&text) else {
            continue;
        };
        match client_msg {
            WsClientMessage::Ping => {
                send_direct(&WsServerMessage::Pong);
            }
            WsClientMessage::Select {
                device_id: _,
                req_id,
            } => {
                let (state_hex, telem_hex) = {
                    let guard = hub.board.read().await;
                    let g = guard.app.gatt_snapshot();
                    (encode_hex(g.state_bytes()), encode_hex(&g.telemetry_buf))
                };
                send_direct(&WsServerMessage::GattNotify {
                    device_id: DEVICE_ID.to_string(),
                    characteristic: "state".to_string(),
                    hex: state_hex,
                    req_id,
                });
                send_direct(&WsServerMessage::GattNotify {
                    device_id: DEVICE_ID.to_string(),
                    characteristic: "telemetry".to_string(),
                    hex: telem_hex,
                    req_id,
                });
            }
            WsClientMessage::GattWrite {
                device_id,
                hex,
                req_id,
            } => {
                let res = {
                    let mut guard = hub.board.write().await;
                    decode_hex(&hex)
                        .map_err(|e| e.to_string())
                        .and_then(|bytes| {
                            guard
                                .write_gatt_raw(&bytes)
                                .map(|_| {
                                    guard.advance(16, 8);
                                })
                                .map_err(|e| e.to_string())
                        })
                };
                match res {
                    Ok(()) => {
                        let state_hex = {
                            let guard = hub.board.read().await;
                            encode_hex(guard.app.gatt_snapshot().state_bytes())
                        };
                        send_direct(&WsServerMessage::GattNotify {
                            device_id,
                            characteristic: "state".to_string(),
                            hex: state_hex,
                            req_id,
                        });
                        hub.broadcast_updates().await;
                    }
                    Err(message) => {
                        send_direct(&WsServerMessage::Error {
                            device_id: Some(device_id),
                            message,
                            req_id,
                        });
                    }
                }
            }
            WsClientMessage::GattRead {
                device_id,
                characteristic,
                req_id,
            } => {
                let hex_res = {
                    let guard = hub.board.read().await;
                    let gatt = guard.app.gatt_snapshot();
                    match characteristic.as_str() {
                        "state" => Ok(encode_hex(gatt.state_bytes())),
                        "telemetry" => Ok(encode_hex(&gatt.telemetry_buf)),
                        "frame" => Ok(encode_hex(&gatt.frame_buf)),
                        other => Err(format!("unknown characteristic '{other}'")),
                    }
                };
                match hex_res {
                    Ok(hex) => {
                        send_direct(&WsServerMessage::GattNotify {
                            device_id,
                            characteristic,
                            hex,
                            req_id,
                        });
                    }
                    Err(message) => {
                        send_direct(&WsServerMessage::Error {
                            device_id: Some(device_id),
                            message,
                            req_id,
                        });
                    }
                }
            }
            WsClientMessage::TextCmd { device_id, line } => {
                let result = {
                    let mut guard = hub.board.write().await;
                    let (ok, message) = guard.console_cmd(&line);
                    guard.advance(16, 8);
                    TextResult {
                        ok,
                        message: message.trim_end().to_string(),
                        gatt_hex: None,
                        state: *guard.app.state(),
                        telemetry: guard.app.telemetry(),
                        frame: guard.app.hal().physical_leds(),
                    }
                };
                send_direct(&WsServerMessage::TextResult { device_id, result });
                hub.broadcast_updates().await;
            }
        }
    }

    send_task.abort();
    hub.connected_clients.fetch_sub(1, Ordering::AcqRel);
    let mut guard = hub.board.write().await;
    if hub.connected_clients.load(Ordering::Acquire) == 0 {
        guard.app.set_ble_connection_state(false, true);
    }
}
