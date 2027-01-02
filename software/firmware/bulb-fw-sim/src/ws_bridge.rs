//! Serves the firmware running on the simulated Rev A board over WebSocket and HTTP.
//!
//! It speaks the messages of `bulb_client::ws`, so the CLI
//! (`bulb --transport ws --ws-url ws://127.0.0.1:9754/ws`) and the web app can control it.

use std::net::SocketAddr;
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
use tokio::sync::mpsc::{self, UnboundedSender};
use tokio::sync::RwLock;

use crate::board::VirtualBoard;

const DEVICE_ID: &str = "fw-sim-1";
const TICK: Duration = Duration::from_millis(33);
const IN_DEEP_SLEEP: &str = "the simulated bulb is in deep sleep until its timer wakes it";

/// Shared live virtual firmware server state.
pub struct FirmwareSimServer {
    bulb: RwLock<Bulb>,
}

struct Bulb {
    board: VirtualBoard,
    /// The open WebSockets, each with one queue that keeps messages in order. Together they count
    /// as one Bluetooth connection, which keeps the bulb awake.
    clients: Vec<UnboundedSender<Message>>,
    /// State and telemetry that the clients know, in hex.
    sent: [String; 2],
}

impl Bulb {
    /// Keep the connection of the clients, also after the bulb restarted.
    fn reconnect(&mut self) {
        if !self.clients.is_empty()
            && !self.board.app.ble_stats().connected
            && !self.board.is_deep_sleeping()
        {
            // Mark it before the step, or the bulb goes straight back to sleep.
            self.board.app.set_ble_connection_state(true, false);
            self.board.step_now();
        }
    }

    /// Run a console line. The next tick moves the time.
    fn console(&mut self, line: &str) -> (bool, String) {
        if self.board.is_deep_sleeping() {
            return (false, IN_DEEP_SLEEP.to_string());
        }
        let reply = self.board.console_cmd(line);
        self.board.step_now();
        reply
    }

    fn write(&mut self, hex: &str) -> Result<(), String> {
        let bytes = decode_hex(hex).map_err(|e| e.to_string())?;
        self.board
            .write_gatt_raw(&bytes)
            .map_err(|e| e.to_string())?;
        self.board.step_now();
        Ok(())
    }

    fn read(&self, characteristic: &str) -> Result<String, String> {
        let gatt = self.board.app.gatt_snapshot();
        match characteristic {
            "state" => Ok(encode_hex(gatt.state_bytes())),
            "telemetry" => Ok(encode_hex(&gatt.telemetry_buf)),
            "frame" => Ok(encode_hex(&gatt.frame_buf)),
            other => Err(format!("unknown characteristic '{other}'")),
        }
    }

    fn snapshot(&self) -> WsDeviceSnapshot {
        let board = &self.board;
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

    /// Tell every client what it doesn't know yet.
    fn broadcast_changes(&mut self) {
        let gatt = self.board.app.gatt_snapshot();
        let now = [
            encode_hex(gatt.state_bytes()),
            encode_hex(&gatt.telemetry_buf),
        ];
        if now == self.sent {
            return;
        }
        for (i, characteristic) in ["state", "telemetry"].into_iter().enumerate() {
            if now[i] != self.sent[i] {
                self.broadcast(&notification(characteristic, now[i].clone(), None));
            }
        }
        self.broadcast(&WsServerMessage::Devices {
            devices: vec![self.snapshot()],
        });
        self.sent = now;
    }

    fn broadcast(&self, msg: &WsServerMessage) {
        for client in &self.clients {
            send(client, msg);
        }
    }
}

fn send(client: &UnboundedSender<Message>, msg: &WsServerMessage) {
    if let Ok(text) = serde_json::to_string(msg) {
        let _ = client.send(Message::Text(text.into()));
    }
}

impl FirmwareSimServer {
    pub fn new() -> Arc<Self> {
        let mut board = VirtualBoard::new();
        // Let boost settle and render initial boot frame immediately
        board.advance(20, 4);
        Arc::new(Self {
            bulb: RwLock::new(Bulb {
                board,
                clients: Vec::new(),
                sent: Default::default(),
            }),
        })
    }

    /// Keep the bulb running in real time.
    async fn run(self: Arc<Self>) {
        let mut interval = tokio::time::interval(TICK);
        loop {
            interval.tick().await;
            let mut bulb = self.bulb.write().await;
            bulb.board.run(TICK.as_millis() as u64, 16);
            bulb.reconnect();
            bulb.broadcast_changes();
        }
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
    Json(json!({ "devices": [hub.bulb.read().await.snapshot()] }))
}

async fn http_hardware(State(hub): State<Arc<FirmwareSimServer>>) -> impl IntoResponse {
    Json(hub.bulb.read().await.board.pcb_snapshot())
}

#[derive(Deserialize)]
struct ConsoleReq {
    line: String,
}

async fn http_console(
    State(hub): State<Arc<FirmwareSimServer>>,
    Json(req): Json<ConsoleReq>,
) -> impl IntoResponse {
    let mut bulb = hub.bulb.write().await;
    let (ok, output) = bulb.console(&req.line);
    bulb.broadcast_changes();
    Json(json!({ "ok": ok, "output": output, "hardware": bulb.board.pcb_snapshot() }))
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(hub): State<Arc<FirmwareSimServer>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws_socket(socket, hub))
}

async fn handle_ws_socket(socket: WebSocket, hub: Arc<FirmwareSimServer>) {
    let (mut sender, mut receiver) = socket.split();
    let (client, mut queue) = mpsc::unbounded_channel();
    {
        let mut bulb = hub.bulb.write().await;
        bulb.clients.push(client.clone());
        bulb.reconnect();
        let devices = vec![bulb.snapshot()];
        send(&client, &WsServerMessage::Devices { devices });
    }

    let send_task = tokio::spawn(async move {
        while let Some(msg) = queue.recv().await {
            if sender.send(msg).await.is_err() {
                break;
            }
        }
    });

    while let Some(Ok(msg)) = receiver.next().await {
        let Message::Text(text) = msg else { continue };
        let Ok(client_msg) = serde_json::from_str::<WsClientMessage>(&text) else {
            continue;
        };
        let mut bulb = hub.bulb.write().await;
        let deep_sleep = bulb.board.is_deep_sleeping();
        match client_msg {
            WsClientMessage::Ping => send(&client, &WsServerMessage::Pong),
            WsClientMessage::Select { req_id, .. }
            | WsClientMessage::GattWrite { req_id, .. }
            | WsClientMessage::GattRead { req_id, .. }
                if deep_sleep =>
            {
                send(&client, &error(IN_DEEP_SLEEP.to_string(), req_id));
            }
            WsClientMessage::Select { req_id, .. } => {
                for characteristic in ["state", "telemetry"] {
                    send(&client, &reply(&bulb, characteristic, req_id));
                }
            }
            WsClientMessage::GattWrite { hex, req_id, .. } => match bulb.write(&hex) {
                Ok(()) => {
                    send(&client, &reply(&bulb, "state", req_id));
                    bulb.broadcast_changes();
                }
                Err(message) => send(&client, &error(message, req_id)),
            },
            WsClientMessage::GattRead {
                characteristic,
                req_id,
                ..
            } => send(&client, &reply(&bulb, &characteristic, req_id)),
            WsClientMessage::TextCmd { line, .. } => {
                let (ok, message) = bulb.console(&line);
                let board = &bulb.board;
                send(
                    &client,
                    &WsServerMessage::TextResult {
                        device_id: DEVICE_ID.to_string(),
                        result: TextResult {
                            ok,
                            message: message.trim_end().to_string(),
                            gatt_hex: None,
                            state: *board.app.state(),
                            telemetry: board.app.telemetry(),
                            frame: board.app.hal().physical_leds(),
                        },
                    },
                );
                bulb.broadcast_changes();
            }
        }
    }

    send_task.abort();
    let mut bulb = hub.bulb.write().await;
    bulb.clients.retain(|other| !other.same_channel(&client));
    if bulb.clients.is_empty() {
        bulb.board.disconnect_ble();
    }
}

fn notification(characteristic: &str, hex: String, req_id: Option<u64>) -> WsServerMessage {
    WsServerMessage::GattNotify {
        device_id: DEVICE_ID.to_string(),
        characteristic: characteristic.to_string(),
        hex,
        req_id,
    }
}

fn error(message: String, req_id: Option<u64>) -> WsServerMessage {
    WsServerMessage::Error {
        device_id: Some(DEVICE_ID.to_string()),
        message,
        req_id,
    }
}

/// The value of a characteristic, for the client that asked.
fn reply(bulb: &Bulb, characteristic: &str, req_id: Option<u64>) -> WsServerMessage {
    match bulb.read(characteristic) {
        Ok(hex) => notification(characteristic, hex, req_id),
        Err(message) => error(message, req_id),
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
        let server = FirmwareSimServer::new();
        let mut bulb = server.bulb.blocking_write();
        bulb.clients.push(mpsc::unbounded_channel().0);
        bulb.board.run(1_000, 16);
        bulb.reconnect();
        let started_ms = bulb.board.now_ms();
        for _ in 0..100 {
            assert!(bulb.console("brightness 50").0);
        }
        assert_eq!(bulb.board.now_ms(), started_ms);

        assert!(bulb.console("reboot").0);
        bulb.board.run(100, 16);
        assert_eq!(bulb.board.app.reset_reason(), ResetReason::Software);
        assert_eq!(bulb.board.app.state().brightness, 50);

        bulb.board.app.hal_mut().usb_vbus_present = true;
        assert!(bulb.console("hw sleep deep 600").0);
        bulb.board.run(5_000, 16);
        let asleep_uv = bulb.board.app.hal().battery_ocv_uv;
        assert_eq!(bulb.console("on"), (false, IN_DEEP_SLEEP.to_string()));
        bulb.reconnect();
        bulb.board.run(590_000, 1_000);
        assert!(bulb.board.is_deep_sleeping());
        assert!(bulb.board.app.hal().battery_ocv_uv > asleep_uv, "no charge");
        bulb.board.run(10_000, 16);
        assert_eq!(
            bulb.board.app.reset_reason(),
            ResetReason::DeepSleepWakeTimer
        );
        assert!(bulb.board.app.is_sleeping());
    }

    #[tokio::test]
    async fn readonly_ws_client_wakes_sleeping_board_and_receives_telemetry() {
        let server = FirmwareSimServer::new();
        {
            let board = &mut server.bulb.write().await.board;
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
            let board = &server.bulb.read().await.board;
            assert!(
                !board.is_light_sleeping(),
                "read-only WebSocket connection must keep the board awake"
            );
            assert!(board.app.ble_stats().connected);
            board.app.telemetry().uptime_secs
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
                    let board = &server.bulb.read().await.board;
                    assert!(
                        !board.is_light_sleeping(),
                        "board re-entered sleep while read-only WS client stayed connected"
                    );
                    if board.app.telemetry().uptime_secs > initial_uptime {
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
