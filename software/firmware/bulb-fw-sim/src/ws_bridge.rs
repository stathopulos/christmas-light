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
        // Mark connected before stepping so `step_now()` wakes standby instead of re-sleeping.
        guard.app.set_ble_connection_state(true, false);
        guard.step_now();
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn read_ws_text_frame(stream: &mut tokio::net::TcpStream) -> String {
        let mut hdr = [0u8; 2];
        stream.read_exact(&mut hdr).await.unwrap();
        let opcode = hdr[0] & 0x0F;
        assert_eq!(opcode, 0x1, "expected text frame, got opcode {opcode:#x}");
        let len_code = hdr[1] & 0x7F;
        let len = match len_code {
            0..=125 => usize::from(len_code),
            126 => {
                let mut ext = [0u8; 2];
                stream.read_exact(&mut ext).await.unwrap();
                usize::from(u16::from_be_bytes(ext))
            }
            127 => {
                let mut ext = [0u8; 8];
                stream.read_exact(&mut ext).await.unwrap();
                u64::from_be_bytes(ext) as usize
            }
            _ => unreachable!(),
        };
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload).await.unwrap();
        String::from_utf8(payload).unwrap()
    }

    #[tokio::test]
    async fn readonly_ws_client_wakes_sleeping_board_and_receives_telemetry() {
        let server = FirmwareSimServer::new();
        {
            let mut board = server.board.write().await;
            board.advance(1_000, 16);
            board
                .send_ble_command(&bulb_core::Command::SleepNow { fade_out_secs: 0 })
                .unwrap();
            // Advance until the board enters light sleep with drivers off.
            for _ in 0..2_000 {
                if board.is_light_sleeping() {
                    break;
                }
                board.advance(20, 20);
            }
            assert!(
                board.is_light_sleeping(),
                "board should start in light sleep"
            );
        }

        let ticker_hub = Arc::clone(&server);
        let ticker = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(20));
            let mut ticks = 0u32;
            loop {
                interval.tick().await;
                ticks = ticks.wrapping_add(1);
                {
                    let mut guard = ticker_hub.board.write().await;
                    guard.advance(50, 25);
                }
                if ticks.is_multiple_of(5) {
                    ticker_hub.broadcast_updates().await;
                }
            }
        });
        let app = build_router(Arc::clone(&server));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let http = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.unwrap();

        // Read HTTP 101 Switching Protocols response headers.
        let mut resp = Vec::new();
        let mut byte = [0u8; 1];
        while !resp.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).await.unwrap();
            resp.push(byte[0]);
        }
        let resp_str = String::from_utf8_lossy(&resp);
        assert!(resp_str.starts_with("HTTP/1.1 101"), "{resp_str}");

        // Initial snapshot arrives and the board must remain awake (not re-enter light sleep).
        let first = tokio::time::timeout(Duration::from_secs(2), read_ws_text_frame(&mut stream))
            .await
            .unwrap();
        assert!(first.contains("\"type\":\"devices\""), "{first}");
        let initial_uptime = {
            let guard = server.board.read().await;
            assert!(
                !guard.is_light_sleeping(),
                "read-only WebSocket connection must keep the board awake"
            );
            assert!(guard.app.ble_stats().connected);
            guard.app.telemetry().uptime_secs
        };

        // Wait for telemetry to progress while the read-only client stays connected and awake.
        let mut saw_telemetry = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            if let Ok(txt) =
                tokio::time::timeout(Duration::from_millis(500), read_ws_text_frame(&mut stream))
                    .await
            {
                if txt.contains("\"char\":\"telemetry\"") {
                    let guard = server.board.read().await;
                    assert!(
                        !guard.is_light_sleeping(),
                        "board re-entered sleep while read-only WS client stayed connected"
                    );
                    if guard.app.telemetry().uptime_secs > initial_uptime {
                        saw_telemetry = true;
                        break;
                    }
                }
            }
        }
        assert!(
            saw_telemetry,
            "expected telemetry uptime progression on read-only WS client"
        );

        drop(stream);
        ticker.abort();
        http.abort();
    }
}
