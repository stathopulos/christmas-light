//! Local multi-bulb Virtual Bulb Hub (`bulb sim-server`) serving WebSocket `/ws` + CORS HTTP APIs.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bulb_client::controller::execute_text_on_sim_ext;
use bulb_client::{
    decode_hex, encode_hex, BulbController, BulbError, WsClientMessage, WsDeviceSnapshot,
    WsServerMessage,
};
use bulb_core::{BuiltinPattern, Command, VirtualBulb, MAX_PACKET_LEN};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{broadcast, RwLock};
use tower_http::cors::CorsLayer;

struct HubEntry {
    id: String,
    bulb: VirtualBulb,
}

impl HubEntry {
    fn notify(&self, characteristic: &str, req_id: Option<u64>) -> Result<WsServerMessage, String> {
        let mut buf = [0u8; MAX_PACKET_LEN];
        let n = match characteristic {
            "state" => self.bulb.read_state_gatt(&mut buf),
            "telemetry" => self.bulb.read_telemetry_gatt(&mut buf),
            "frame" => self.bulb.read_frame_gatt(&mut buf),
            other => return Err(format!("unknown characteristic '{other}'")),
        }
        .map_err(|e| format!("encode error: {e}"))?;
        Ok(WsServerMessage::GattNotify {
            device_id: self.id.clone(),
            characteristic: characteristic.to_string(),
            hex: encode_hex(&buf[..n]),
            req_id,
        })
    }

    fn snapshot(&self) -> WsDeviceSnapshot {
        WsDeviceSnapshot::from_virtual_bulb(self.id.clone(), &self.bulb)
    }
}

fn snapshots(bulbs: &[HubEntry]) -> Vec<WsDeviceSnapshot> {
    bulbs.iter().map(HubEntry::snapshot).collect()
}

#[derive(Clone, Copy)]
enum Audience {
    Everyone,
    Only(u64),
    Except(u64),
}

impl Audience {
    fn includes(self, conn_id: u64) -> bool {
        match self {
            Self::Everyone => true,
            Self::Only(id) => id == conn_id,
            Self::Except(id) => id != conn_id,
        }
    }
}

/// JSON messages delivered in a single total order across all WebSocket connections, so a direct
/// tagged reply can never overtake an earlier broadcast (or vice versa).
type HubEvent = Arc<[(Audience, String)]>;

/// Shared state across all HTTP and WebSocket connections in `sim-server`.
pub struct SimHub {
    bulbs: RwLock<Vec<HubEntry>>,
    events: broadcast::Sender<HubEvent>,
    next_conn_id: AtomicU64,
}

impl SimHub {
    /// Construct a hub pre-populated with "Porch Left" (`sim-1`) and "Tree Top" (`sim-2`).
    pub fn new_default() -> Arc<Self> {
        let mut porch = VirtualBulb::new("Porch Left");
        let clock = BulbController::local_clock_command();
        porch.apply_command(clock);

        let mut tree = VirtualBulb::new("Tree Top");
        tree.apply_command(clock);
        tree.apply_command(Command::SetBuiltinPattern {
            pattern: BuiltinPattern::Fire,
            params: BuiltinPattern::Fire.default_params(),
        });

        let (events, _) = broadcast::channel(512);
        Arc::new(Self {
            bulbs: RwLock::new(vec![
                HubEntry {
                    id: "sim-1".to_string(),
                    bulb: porch,
                },
                HubEntry {
                    id: "sim-2".to_string(),
                    bulb: tree,
                },
            ]),
            events,
            next_conn_id: AtomicU64::new(1),
        })
    }

    /// Hold the lock on `bulbs` while sending, so that messages keep the order of the changes.
    fn send(&self, messages: impl IntoIterator<Item = (Audience, WsServerMessage)>) {
        let event: HubEvent = messages
            .into_iter()
            .filter_map(|(audience, m)| Some((audience, serde_json::to_string(&m).ok()?)))
            .collect();
        if !event.is_empty() {
            let _ = self.events.send(event);
        }
    }

    /// Tell everyone about a change. Only the `(conn_id, req_id)` that asked for it with a
    /// `gatt_write` gets that `req_id` back on the new state.
    fn announce_change(&self, bulbs: &[HubEntry], changed: usize, origin: Option<(u64, u64)>) {
        let entry = &bulbs[changed];
        let mut messages = Vec::new();
        let others = match origin {
            Some((conn_id, req_id)) => {
                let reply = entry.notify("state", Some(req_id));
                messages.extend(reply.map(|m| (Audience::Only(conn_id), m)));
                Audience::Except(conn_id)
            }
            None => Audience::Everyone,
        };
        messages.extend(entry.notify("state", None).map(|m| (others, m)));
        let devices = WsServerMessage::Devices {
            devices: snapshots(bulbs),
        };
        let telemetry = entry.notify("telemetry", None);
        messages.extend(telemetry.into_iter().chain([devices]).map(everyone));
        self.send(messages);
    }
}

fn everyone(message: WsServerMessage) -> (Audience, WsServerMessage) {
    (Audience::Everyone, message)
}

fn find_entry_index(entries: &[HubEntry], selector: Option<&str>) -> Option<usize> {
    match selector.map(str::trim) {
        Some("") => None,
        None => (!entries.is_empty()).then_some(0),
        Some(needle) => entries
            .iter()
            .position(|e| e.id.eq_ignore_ascii_case(needle))
            .or_else(|| {
                entries
                    .iter()
                    .position(|e| e.bulb.state.name.as_str().eq_ignore_ascii_case(needle))
            })
            .or_else(|| {
                let lower = needle.to_ascii_lowercase();
                entries.iter().position(|e| {
                    e.bulb
                        .state
                        .name
                        .as_str()
                        .to_ascii_lowercase()
                        .contains(&lower)
                })
            }),
    }
}

/// Build the Axum router with WebSocket `/ws` and CORS-enabled HTTP endpoints.
pub fn build_router(hub: Arc<SimHub>) -> Router {
    Router::new()
        .route("/health", get(http_health))
        .route("/api/devices", get(http_devices))
        .route("/api/state", get(http_state))
        .route("/api/cmd", post(http_cmd))
        .route("/ws", get(ws_upgrade))
        .layer(CorsLayer::permissive())
        .with_state(hub)
}

/// Spawn the background 250ms simulation ticker and periodic 1s telemetry broadcaster.
pub fn spawn_ticker(hub: Arc<SimHub>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        // Skip immediate burst tick.
        interval.tick().await;
        let mut tick_count: u64 = 0;

        loop {
            interval.tick().await;
            tick_count = tick_count.wrapping_add(1);

            let mut bulbs = hub.bulbs.write().await;
            let mut messages = Vec::new();
            for entry in bulbs.iter_mut() {
                let before = (entry.bulb.state.power, entry.bulb.is_sleeping);
                entry.bulb.tick(250);
                if before != (entry.bulb.state.power, entry.bulb.is_sleeping) {
                    messages.extend(entry.notify("state", None));
                }
            }
            if tick_count.is_multiple_of(4) {
                messages.extend(bulbs.iter().flat_map(|e| e.notify("telemetry", None)));
            }
            if !messages.is_empty() {
                messages.push(WsServerMessage::Devices {
                    devices: snapshots(&bulbs),
                });
                hub.send(messages.into_iter().map(everyone));
            }
        }
    })
}

/// Start `bulb sim-server` bound to `{host}:{port}` until Ctrl-C.
pub async fn run_sim_server(host: &str, port: u16, json_mode: bool) -> Result<(), BulbError> {
    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .map_err(|e| BulbError::Transport(format!("invalid bind address '{host}:{port}': {e}")))?;

    let hub = SimHub::new_default();
    let ticker = spawn_ticker(Arc::clone(&hub));
    let app = build_router(hub);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;

    if json_mode {
        println!(
            "{}",
            json!({"ok":true, "http": format!("http://{bound}"), "ws": format!("ws://{bound}/ws")})
        );
    } else {
        println!("Christmas Bulb Virtual Hub listening on http://{bound}");
        println!("  WebSocket: ws://{bound}/ws");
        println!("  HTTP API:  GET /api/devices | GET /api/state | POST /api/cmd");
        println!("  Bulbs:     sim-1 (\"Porch Left\" - Warm White), sim-2 (\"Tree Top\" - Fire)");
        println!("Press Ctrl-C to stop.");
    }

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .map_err(|e| BulbError::Transport(format!("sim-server failed: {e}")))?;

    ticker.abort();
    Ok(())
}

#[derive(Debug, Deserialize)]
struct DeviceQuery {
    device: Option<String>,
}

async fn http_health() -> impl IntoResponse {
    Json(json!({ "ok": true }))
}

async fn http_devices(State(hub): State<Arc<SimHub>>) -> impl IntoResponse {
    Json(json!({ "devices": snapshots(&hub.bulbs.read().await) }))
}

fn http_error(status: StatusCode, error: impl Into<String>) -> Response {
    (status, Json(json!({ "ok": false, "error": error.into() }))).into_response()
}

fn http_not_found(selector: Option<&str>) -> Response {
    http_error(
        StatusCode::NOT_FOUND,
        format!("device '{}' not found", selector.unwrap_or_default()),
    )
}

async fn http_state(State(hub): State<Arc<SimHub>>, Query(q): Query<DeviceQuery>) -> Response {
    let bulbs = hub.bulbs.read().await;
    match find_entry_index(&bulbs, q.device.as_deref()) {
        Some(idx) => Json(bulbs[idx].snapshot()).into_response(),
        None => http_not_found(q.device.as_deref()),
    }
}

/// Read a plain command line, or JSON such as `{"cmd": "on", "device": "sim-1"}`.
fn parse_cmd_body(body: &str) -> Result<(String, Option<String>), String> {
    if body.is_empty() {
        return Err("empty command body".into());
    }
    if !body.starts_with('{') {
        return Ok((body.to_string(), None));
    }
    let map: HashMap<String, serde_json::Value> =
        serde_json::from_str(body).map_err(|e| format!("invalid JSON body: {e}"))?;
    let device = match map.get("device_id").or_else(|| map.get("device")) {
        None => None,
        Some(serde_json::Value::String(id)) => Some(id.clone()),
        Some(_) => return Err("device selector must be a string".into()),
    };
    let line = map
        .get("cmd")
        .or_else(|| map.get("line"))
        .and_then(|v| v.as_str())
        .ok_or("JSON body must contain string field 'cmd'")?;
    Ok((line.to_string(), device))
}

async fn http_cmd(
    State(hub): State<Arc<SimHub>>,
    Query(q): Query<DeviceQuery>,
    body: String,
) -> Response {
    let (line, device) = match parse_cmd_body(body.trim()) {
        Ok(cmd) => cmd,
        Err(error) => return http_error(StatusCode::BAD_REQUEST, error),
    };
    let selector = device.as_deref().or(q.device.as_deref());
    let mut bulbs = hub.bulbs.write().await;
    let Some(idx) = find_entry_index(&bulbs, selector) else {
        return http_not_found(selector);
    };
    match execute_text_on_sim_ext(&mut bulbs[idx].bulb, &line) {
        Ok(result) => {
            hub.announce_change(&bulbs, idx, None);
            Json(result).into_response()
        }
        Err(error) => http_error(StatusCode::BAD_REQUEST, error),
    }
}

async fn ws_upgrade(ws: WebSocketUpgrade, State(hub): State<Arc<SimHub>>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, hub))
}

async fn handle_ws(socket: WebSocket, hub: Arc<SimHub>) {
    let (mut sender, mut receiver) = socket.split();
    let conn_id = hub.next_conn_id.fetch_add(1, Ordering::Relaxed);
    let (mut events, greeting) = {
        let bulbs = hub.bulbs.read().await;
        let mut greeting = vec![WsServerMessage::Devices {
            devices: snapshots(&bulbs),
        }];
        if let Some(first) = bulbs.first() {
            greeting.extend(first.notify("state", None));
            greeting.extend(first.notify("telemetry", None));
        }
        (hub.events.subscribe(), greeting)
    };
    for message in &greeting {
        let Ok(json) = serde_json::to_string(message) else {
            continue;
        };
        if sender.send(Message::Text(json.into())).await.is_err() {
            return;
        }
    }

    loop {
        tokio::select! {
            biased;
            event = events.recv() => {
                match event {
                    Ok(event) => {
                        for (audience, json) in event.iter() {
                            if audience.includes(conn_id)
                                && sender.send(Message::Text(json.into())).await.is_err()
                            {
                                return;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // Direct tagged replies share this channel, so disconnect lagged clients
                        // instead of silently dropping acknowledgements.
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            maybe_msg = receiver.next() => {
                match maybe_msg {
                    Some(Ok(Message::Text(text))) => {
                        process_ws_client_text(&hub, conn_id, text.as_str()).await;
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if sender.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

async fn process_ws_client_text(hub: &SimHub, conn_id: u64, raw: &str) {
    let mut bulbs = hub.bulbs.write().await;
    let reply = |messages: Vec<WsServerMessage>| {
        hub.send(messages.into_iter().map(|m| (Audience::Only(conn_id), m)));
    };
    let fail = |device_id: Option<&String>, message: String, req_id| {
        reply(vec![WsServerMessage::Error {
            device_id: device_id.cloned(),
            message,
            req_id,
        }]);
    };

    let msg = match serde_json::from_str(raw) {
        Ok(msg) => msg,
        Err(e) => return fail(None, format!("invalid client message: {e}"), None),
    };
    let (device_id, req_id) = match &msg {
        WsClientMessage::Ping => return reply(vec![WsServerMessage::Pong]),
        WsClientMessage::Select { device_id, req_id }
        | WsClientMessage::GattRead {
            device_id, req_id, ..
        }
        | WsClientMessage::GattWrite {
            device_id, req_id, ..
        } => (device_id, *req_id),
        WsClientMessage::TextCmd { device_id, .. } => (device_id, None),
    };
    let Some(idx) = find_entry_index(&bulbs, Some(device_id)) else {
        let message = format!("device '{device_id}' not found");
        return fail(Some(device_id), message, req_id);
    };
    match run_client_message(&mut bulbs[idx], &msg) {
        Ok((messages, changed)) => {
            if changed {
                hub.announce_change(&bulbs, idx, req_id.map(|req_id| (conn_id, req_id)));
            }
            reply(messages);
        }
        Err(message) => fail(Some(&bulbs[idx].id), message, req_id),
    }
}

/// Returns the direct reply and whether everyone has to hear about a change.
fn run_client_message(
    entry: &mut HubEntry,
    msg: &WsClientMessage,
) -> Result<(Vec<WsServerMessage>, bool), String> {
    Ok(match msg {
        WsClientMessage::Ping => (vec![WsServerMessage::Pong], false),
        WsClientMessage::Select { req_id, .. } => (
            vec![
                entry.notify("state", *req_id)?,
                entry.notify("telemetry", *req_id)?,
            ],
            false,
        ),
        WsClientMessage::GattRead {
            characteristic,
            req_id,
            ..
        } => (vec![entry.notify(characteristic, *req_id)?], false),
        WsClientMessage::GattWrite { hex, .. } => {
            let payload = decode_hex(hex).map_err(|e| e.to_string())?;
            entry
                .bulb
                .handle_gatt_write(&payload)
                .map_err(|e| format!("protocol error: {e}"))?;
            (Vec::new(), true)
        }
        WsClientMessage::TextCmd { line, .. } => {
            let result = execute_text_on_sim_ext(&mut entry.bulb, line)?;
            let device_id = entry.id.clone();
            (
                vec![WsServerMessage::TextResult { device_id, result }],
                true,
            )
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bulb_core::{decode_state, encode_command};
    use tokio_tungstenite::tungstenite::Message as ClientMsg;

    #[tokio::test]
    async fn rapid_gatt_writes_never_deliver_older_broadcast_after_newer_reply() {
        let hub = SimHub::new_default();
        let app = build_router(hub);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
            .await
            .unwrap();

        // Drain initial devices + state + telemetry snapshot messages.
        for _ in 0..3 {
            let _ = tokio::time::timeout(Duration::from_secs(2), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }

        let write_hex = |brightness: u8| {
            let mut buf = [0u8; MAX_PACKET_LEN];
            let n = encode_command(&Command::SetBrightness { brightness }, &mut buf).unwrap();
            encode_hex(&buf[..n])
        };

        // Fire two rapid writes back-to-back before reading any replies.
        for (req_id, brightness) in [(1u64, 50u8), (2u64, 100u8)] {
            let msg = serde_json::to_string(&WsClientMessage::GattWrite {
                device_id: "sim-1".to_string(),
                hex: write_hex(brightness),
                req_id: Some(req_id),
            })
            .unwrap();
            ws.send(ClientMsg::Text(msg.into())).await.unwrap();
        }

        let mut seen_req2 = false;
        let mut saw_brightness_after_req2 = Vec::new();
        while let Ok(Some(Ok(ClientMsg::Text(text)))) =
            tokio::time::timeout(Duration::from_millis(200), ws.next()).await
        {
            let parsed: WsServerMessage = serde_json::from_str(text.as_str()).unwrap();
            match parsed {
                WsServerMessage::GattNotify {
                    device_id,
                    characteristic,
                    hex,
                    req_id,
                } if device_id == "sim-1" && characteristic == "state" => {
                    let b = decode_state(&decode_hex(&hex).unwrap()).unwrap().brightness;
                    if seen_req2 {
                        saw_brightness_after_req2.push(b);
                    }
                    if req_id == Some(2) {
                        assert_eq!(b, 100);
                        seen_req2 = true;
                    }
                }
                WsServerMessage::Devices { devices } => {
                    if let Some(d) = devices.iter().find(|d| d.id == "sim-1") {
                        if seen_req2 {
                            saw_brightness_after_req2.push(d.state.brightness);
                        }
                    }
                }
                _ => {}
            }
        }

        assert!(seen_req2, "expected tagged reply for second write");
        assert!(
            saw_brightness_after_req2.iter().all(|&b| b == 100),
            "older brightness broadcast arrived after req_id=2: {saw_brightness_after_req2:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn lagged_ws_client_is_disconnected_instead_of_dropping_replies() {
        let hub = SimHub::new_default();
        let app = build_router(Arc::clone(&hub));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
            .await
            .unwrap();
        // Wait for initial snapshot so the server task is subscribed and in its select loop.
        let _ = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        // Overflow the 512-entry broadcast channel without reading from `ws`.
        for _ in 0..600 {
            hub.send([everyone(WsServerMessage::Pong)]);
        }

        // Drain whatever buffered frames were already written before the server noticed lag, then
        // confirm the connection closes rather than silently skipping messages.
        let mut closed = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), ws.next()).await {
                Ok(None) | Ok(Some(Ok(ClientMsg::Close(_)))) | Ok(Some(Err(_))) => {
                    closed = true;
                    break;
                }
                Ok(Some(Ok(_))) => continue,
                Err(_) => break,
            }
        }
        assert!(closed, "lagged WebSocket client should be disconnected");
        server.abort();
    }
}
