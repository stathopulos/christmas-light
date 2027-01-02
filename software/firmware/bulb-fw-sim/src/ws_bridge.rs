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
const TICK: Duration = Duration::from_millis(33);
const IN_DEEP_SLEEP: &str = "the simulated bulb is in deep sleep until its timer wakes it";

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

    /// Keep the bulb running in real time and tell the clients what changes.
    async fn run(self: Arc<Self>) {
        let mut interval = tokio::time::interval(TICK);
        loop {
            interval.tick().await;
            let changed = {
                let mut board = self.board.write().await;
                let before = board.app.gatt_snapshot().clone();
                board.run(TICK.as_millis() as u64, 16);
                // The WebSockets stay open when the bulb restarts.
                if self.connected_clients.load(Ordering::Acquire) > 0 {
                    connect(&mut board);
                }
                let after = board.app.gatt_snapshot();
                after.state_bytes() != before.state_bytes()
                    || after.telemetry_buf != before.telemetry_buf
            };
            if changed {
                self.broadcast_updates().await;
            }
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

fn in_deep_sleep(board: &VirtualBoard) -> bool {
    board.app.hal().deep_sleep_remaining_ms().is_some()
}

/// Count a WebSocket as a Bluetooth connection, which keeps the bulb awake.
fn connect(board: &mut VirtualBoard) {
    if !board.app.ble_stats().connected && !in_deep_sleep(board) {
        // Mark it before the step, or the bulb goes straight back to sleep.
        board.app.set_ble_connection_state(true, false);
        board.step_now();
    }
}

/// Run a console line. The next tick moves the time.
fn run_console(board: &mut VirtualBoard, line: &str) -> (bool, String) {
    if in_deep_sleep(board) {
        return (false, IN_DEEP_SLEEP.to_string());
    }
    let reply = board.console_cmd(line);
    board.step_now();
    reply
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
    let ticker_task = tokio::spawn(Arc::clone(&hub).run());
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
    tokio::spawn(Arc::clone(&hub).run());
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
        let (ok, output) = run_console(&mut guard, &req.line);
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
        connect(&mut guard);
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
                    if in_deep_sleep(&guard) {
                        Err(IN_DEEP_SLEEP.to_string())
                    } else {
                        decode_hex(&hex)
                            .map_err(|e| e.to_string())
                            .and_then(|bytes| {
                                guard.write_gatt_raw(&bytes).map_err(|e| e.to_string())
                            })
                            .map(|_| {
                                guard.step_now();
                            })
                    }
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
                    let (ok, message) = run_console(&mut guard, &line);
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
    use bulb_fw_core::ResetReason;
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

    #[test]
    fn requests_take_no_time_and_the_chip_restarts_by_itself() {
        let mut board = VirtualBoard::new();
        board.run(1_000, 16);
        connect(&mut board);
        for _ in 0..100 {
            assert!(run_console(&mut board, "brightness 50").0);
        }
        assert_eq!(board.now_ms(), 1_000);

        assert!(run_console(&mut board, "reboot").0);
        board.run(100, 16);
        assert_eq!(board.app.reset_reason(), ResetReason::Software);
        assert_eq!(board.app.state().brightness, 50);

        board.app.hal_mut().usb_vbus_present = true;
        assert!(run_console(&mut board, "hw sleep deep 600").0);
        board.run(5_000, 16);
        let asleep_uv = board.app.hal().battery_ocv_uv;
        assert_eq!(
            run_console(&mut board, "on"),
            (false, IN_DEEP_SLEEP.to_string())
        );
        connect(&mut board);
        board.run(590_000, 1_000);
        assert!(in_deep_sleep(&board));
        assert!(board.app.hal().battery_ocv_uv > asleep_uv, "no charge");
        board.run(10_000, 16);
        assert_eq!(board.app.reset_reason(), ResetReason::DeepSleepWakeTimer);
        assert!(board.app.is_sleeping());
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

        let ticker = tokio::spawn(Arc::clone(&server).run());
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
