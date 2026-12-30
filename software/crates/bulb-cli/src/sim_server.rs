//! Local multi-bulb Virtual Bulb Hub (`bulb sim-server`) serving WebSocket `/ws` + CORS HTTP APIs.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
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

/// Events delivered in a single total order across all WebSocket connections so a direct tagged
/// reply can never overtake an earlier broadcast (or vice versa).
#[derive(Clone)]
enum HubEvent {
    StateChange {
        /// `(conn_id, req_id)` that initiated a `gatt_write`, so only that client gets `req_id`
        /// tagged on its state notification while every other client gets an untagged broadcast.
        origin: Option<(u64, u64)>,
        device_id: String,
        state_hex: Option<String>,
        telemetry_hex: Option<String>,
        devices: Vec<WsDeviceSnapshot>,
    },
    Broadcast(String),
    Direct {
        conn_id: u64,
        messages: Vec<String>,
    },
}

/// Shared state across all HTTP and WebSocket connections in `sim-server`.
pub struct SimHub {
    bulbs: RwLock<Vec<HubEntry>>,
    broadcast_tx: broadcast::Sender<HubEvent>,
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

        let (broadcast_tx, _) = broadcast::channel(512);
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
            broadcast_tx,
            next_conn_id: AtomicU64::new(1),
        })
    }

    async fn snapshots(&self) -> Vec<WsDeviceSnapshot> {
        let guard = self.bulbs.read().await;
        guard
            .iter()
            .map(|e| WsDeviceSnapshot::from_virtual_bulb(e.id.clone(), &e.bulb))
            .collect()
    }

    async fn snapshot_for(&self, selector: Option<&str>) -> Option<WsDeviceSnapshot> {
        let guard = self.bulbs.read().await;
        let idx = find_entry_index(&guard, selector)?;
        let e = &guard[idx];
        Some(WsDeviceSnapshot::from_virtual_bulb(e.id.clone(), &e.bulb))
    }

    fn broadcast_msg(&self, msg: &WsServerMessage) {
        if let Ok(json) = serde_json::to_string(msg) {
            let _ = self.broadcast_tx.send(HubEvent::Broadcast(json));
        }
    }

    fn send_direct(&self, conn_id: u64, replies: Vec<WsServerMessage>) {
        let messages: Vec<String> = replies
            .iter()
            .filter_map(|m| serde_json::to_string(m).ok())
            .collect();
        if !messages.is_empty() {
            let _ = self
                .broadcast_tx
                .send(HubEvent::Direct { conn_id, messages });
        }
    }

    fn broadcast_state_change_locked(
        &self,
        entries: &[HubEntry],
        device_id: &str,
        origin: Option<(u64, u64)>,
    ) {
        let devices: Vec<WsDeviceSnapshot> = entries
            .iter()
            .map(|e| WsDeviceSnapshot::from_virtual_bulb(e.id.clone(), &e.bulb))
            .collect();
        let target = devices.iter().find(|d| d.id == device_id);
        let _ = self.broadcast_tx.send(HubEvent::StateChange {
            origin,
            device_id: device_id.to_string(),
            state_hex: target.and_then(|d| d.state_hex.clone()),
            telemetry_hex: target.and_then(|d| d.telemetry_hex.clone()),
            devices,
        });
    }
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

fn read_char_hex(bulb: &VirtualBulb, characteristic: &str) -> Result<String, String> {
    let mut buf = [0u8; MAX_PACKET_LEN];
    let n = match characteristic {
        "state" => bulb.read_state_gatt(&mut buf),
        "telemetry" => bulb.read_telemetry_gatt(&mut buf),
        "frame" => bulb.read_frame_gatt(&mut buf),
        other => return Err(format!("unknown characteristic '{other}'")),
    }
    .map_err(|e| format!("encode error: {e}"))?;
    Ok(encode_hex(&buf[..n]))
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

            {
                let mut guard = hub.bulbs.write().await;
                let mut changed_states = Vec::new();
                for entry in guard.iter_mut() {
                    let prev_power = entry.bulb.state.power;
                    let prev_sleep = entry.bulb.is_sleeping;
                    entry.bulb.tick(250);
                    if entry.bulb.state.power != prev_power || entry.bulb.is_sleeping != prev_sleep
                    {
                        if let Ok(hex) = read_char_hex(&entry.bulb, "state") {
                            changed_states.push((entry.id.clone(), hex));
                        }
                    }
                }

                let emit_periodic = tick_count.is_multiple_of(4);
                let all_telemetry = if emit_periodic {
                    guard
                        .iter()
                        .filter_map(|e| {
                            read_char_hex(&e.bulb, "telemetry")
                                .ok()
                                .map(|hex| (e.id.clone(), hex))
                        })
                        .collect()
                } else {
                    Vec::new()
                };

                let devices_snapshot = if emit_periodic || !changed_states.is_empty() {
                    Some(
                        guard
                            .iter()
                            .map(|e| WsDeviceSnapshot::from_virtual_bulb(e.id.clone(), &e.bulb))
                            .collect::<Vec<_>>(),
                    )
                } else {
                    None
                };

                for (device_id, hex) in changed_states {
                    hub.broadcast_msg(&WsServerMessage::GattNotify {
                        device_id,
                        characteristic: "state".to_string(),
                        hex,
                        req_id: None,
                    });
                }
                for (device_id, hex) in all_telemetry {
                    hub.broadcast_msg(&WsServerMessage::GattNotify {
                        device_id,
                        characteristic: "telemetry".to_string(),
                        hex,
                        req_id: None,
                    });
                }
                if let Some(devices) = devices_snapshot {
                    hub.broadcast_msg(&WsServerMessage::Devices { devices });
                }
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
    let devices = hub.snapshots().await;
    Json(json!({ "devices": devices }))
}

async fn http_state(
    State(hub): State<Arc<SimHub>>,
    Query(q): Query<DeviceQuery>,
) -> impl IntoResponse {
    match hub.snapshot_for(q.device.as_deref()).await {
        Some(snap) => (StatusCode::OK, Json(serde_json::to_value(snap).unwrap())),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({
                "ok": false,
                "error": format!("device '{}' not found", q.device.unwrap_or_default())
            })),
        ),
    }
}

async fn http_cmd(
    State(hub): State<Arc<SimHub>>,
    Query(q): Query<DeviceQuery>,
    body: String,
) -> impl IntoResponse {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "empty command body" })),
        );
    }

    let (cmd_line, body_device) = if trimmed.starts_with('{') {
        match serde_json::from_str::<HashMap<String, serde_json::Value>>(trimmed) {
            Ok(map) => {
                let cmd = map
                    .get("cmd")
                    .or_else(|| map.get("line"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let dev = match map.get("device_id").or_else(|| map.get("device")) {
                    None => None,
                    Some(serde_json::Value::String(id)) => Some(id.clone()),
                    Some(_) => {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({
                                "ok": false, "error": "device selector must be a string"
                            })),
                        )
                    }
                };
                match cmd {
                    Some(c) => (c, dev),
                    None => {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({
                                "ok": false,
                                "error": "JSON body must contain string field 'cmd'"
                            })),
                        );
                    }
                }
            }
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": format!("invalid JSON body: {e}") })),
                );
            }
        }
    } else {
        (trimmed.to_string(), None)
    };

    let selector = body_device.as_deref().or(q.device.as_deref());
    let exec_out = {
        let mut guard = hub.bulbs.write().await;
        match find_entry_index(&guard, selector) {
            Some(idx) => {
                let id = guard[idx].id.clone();
                match execute_text_on_sim_ext(&mut guard[idx].bulb, &cmd_line) {
                    Ok(res) => {
                        hub.broadcast_state_change_locked(&guard, &id, None);
                        Ok(res)
                    }
                    Err(err) => Err((StatusCode::BAD_REQUEST, err)),
                }
            }
            None => Err((
                StatusCode::NOT_FOUND,
                format!("device '{}' not found", selector.unwrap_or("sim-1")),
            )),
        }
    };

    match exec_out {
        Ok(result) => (StatusCode::OK, Json(serde_json::to_value(result).unwrap())),
        Err((status, err)) => (status, Json(json!({ "ok": false, "error": err }))),
    }
}

async fn ws_upgrade(ws: WebSocketUpgrade, State(hub): State<Arc<SimHub>>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, hub))
}

async fn handle_ws(socket: WebSocket, hub: Arc<SimHub>) {
    let (mut sender, mut receiver) = socket.split();
    let conn_id = hub.next_conn_id.fetch_add(1, Ordering::Relaxed);
    let (mut rx, initial_devices) = {
        let guard = hub.bulbs.read().await;
        let rx = hub.broadcast_tx.subscribe();
        let devices = guard
            .iter()
            .map(|e| WsDeviceSnapshot::from_virtual_bulb(e.id.clone(), &e.bulb))
            .collect::<Vec<_>>();
        (rx, devices)
    };

    // Send initial `devices` snapshot and initial `gatt_notify` for `sim-1`.
    if let Ok(json) = serde_json::to_string(&WsServerMessage::Devices {
        devices: initial_devices.clone(),
    }) {
        if sender.send(Message::Text(json.into())).await.is_err() {
            return;
        }
    }
    if let Some(first) = initial_devices.first() {
        if let Some(hex) = &first.state_hex {
            if let Ok(json) = serde_json::to_string(&WsServerMessage::GattNotify {
                device_id: first.id.clone(),
                characteristic: "state".to_string(),
                hex: hex.clone(),
                req_id: None,
            }) {
                let _ = sender.send(Message::Text(json.into())).await;
            }
        }
        if let Some(hex) = &first.telemetry_hex {
            if let Ok(json) = serde_json::to_string(&WsServerMessage::GattNotify {
                device_id: first.id.clone(),
                characteristic: "telemetry".to_string(),
                hex: hex.clone(),
                req_id: None,
            }) {
                let _ = sender.send(Message::Text(json.into())).await;
            }
        }
    }

    loop {
        tokio::select! {
            biased;
            broadcast_res = rx.recv() => {
                match broadcast_res {
                    Ok(event) => {
                        if !deliver_hub_event(&mut sender, conn_id, event).await {
                            break;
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

async fn deliver_hub_event(
    sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    conn_id: u64,
    event: HubEvent,
) -> bool {
    match event {
        HubEvent::Broadcast(json) => sender.send(Message::Text(json.into())).await.is_ok(),
        HubEvent::Direct {
            conn_id: target,
            messages,
        } => {
            if target != conn_id {
                return true;
            }
            for json in messages {
                if sender.send(Message::Text(json.into())).await.is_err() {
                    return false;
                }
            }
            true
        }
        HubEvent::StateChange {
            origin,
            device_id,
            state_hex,
            telemetry_hex,
            devices,
        } => {
            let req_id = origin.and_then(|(c, rid)| (c == conn_id).then_some(rid));
            if let Some(hex) = state_hex {
                if let Ok(json) = serde_json::to_string(&WsServerMessage::GattNotify {
                    device_id: device_id.clone(),
                    characteristic: "state".to_string(),
                    hex,
                    req_id,
                }) {
                    if sender.send(Message::Text(json.into())).await.is_err() {
                        return false;
                    }
                }
            }
            if let Some(hex) = telemetry_hex {
                if let Ok(json) = serde_json::to_string(&WsServerMessage::GattNotify {
                    device_id,
                    characteristic: "telemetry".to_string(),
                    hex,
                    req_id: None,
                }) {
                    if sender.send(Message::Text(json.into())).await.is_err() {
                        return false;
                    }
                }
            }
            if let Ok(json) = serde_json::to_string(&WsServerMessage::Devices { devices }) {
                if sender.send(Message::Text(json.into())).await.is_err() {
                    return false;
                }
            }
            true
        }
    }
}

async fn process_ws_client_text(hub: &Arc<SimHub>, conn_id: u64, raw: &str) {
    let msg: WsClientMessage = match serde_json::from_str(raw) {
        Ok(m) => m,
        Err(e) => {
            hub.send_direct(
                conn_id,
                vec![WsServerMessage::Error {
                    device_id: None,
                    message: format!("invalid client message: {e}"),
                    req_id: None,
                }],
            );
            return;
        }
    };

    match msg {
        WsClientMessage::Ping => hub.send_direct(conn_id, vec![WsServerMessage::Pong]),
        WsClientMessage::Select { device_id, req_id } => {
            let guard = hub.bulbs.read().await;
            let Some(idx) = find_entry_index(&guard, Some(&device_id)) else {
                hub.send_direct(
                    conn_id,
                    vec![WsServerMessage::Error {
                        device_id: Some(device_id.clone()),
                        message: format!("device '{device_id}' not found"),
                        req_id,
                    }],
                );
                return;
            };
            let entry = &guard[idx];
            let mut out = Vec::new();
            if let Ok(hex) = read_char_hex(&entry.bulb, "state") {
                out.push(WsServerMessage::GattNotify {
                    device_id: entry.id.clone(),
                    characteristic: "state".to_string(),
                    hex,
                    req_id,
                });
            }
            if let Ok(hex) = read_char_hex(&entry.bulb, "telemetry") {
                out.push(WsServerMessage::GattNotify {
                    device_id: entry.id.clone(),
                    characteristic: "telemetry".to_string(),
                    hex,
                    req_id,
                });
            }
            hub.send_direct(conn_id, out);
        }
        WsClientMessage::GattRead {
            device_id,
            characteristic,
            req_id,
        } => {
            let guard = hub.bulbs.read().await;
            let Some(idx) = find_entry_index(&guard, Some(&device_id)) else {
                hub.send_direct(
                    conn_id,
                    vec![WsServerMessage::Error {
                        device_id: Some(device_id.clone()),
                        message: format!("device '{device_id}' not found"),
                        req_id,
                    }],
                );
                return;
            };
            let entry = &guard[idx];
            let replies = match read_char_hex(&entry.bulb, &characteristic) {
                Ok(hex) => vec![WsServerMessage::GattNotify {
                    device_id: entry.id.clone(),
                    characteristic,
                    hex,
                    req_id,
                }],
                Err(message) => vec![WsServerMessage::Error {
                    device_id: Some(entry.id.clone()),
                    message,
                    req_id,
                }],
            };
            hub.send_direct(conn_id, replies);
        }
        WsClientMessage::GattWrite {
            device_id,
            hex,
            req_id,
        } => {
            let payload = match decode_hex(&hex) {
                Ok(b) => b,
                Err(e) => {
                    hub.send_direct(
                        conn_id,
                        vec![WsServerMessage::Error {
                            device_id: Some(device_id),
                            message: e.to_string(),
                            req_id,
                        }],
                    );
                    return;
                }
            };

            let mut guard = hub.bulbs.write().await;
            let Some(idx) = find_entry_index(&guard, Some(&device_id)) else {
                hub.send_direct(
                    conn_id,
                    vec![WsServerMessage::Error {
                        device_id: Some(device_id.clone()),
                        message: format!("device '{device_id}' not found"),
                        req_id,
                    }],
                );
                return;
            };
            if let Err(e) = guard[idx].bulb.handle_gatt_write(&payload) {
                hub.send_direct(
                    conn_id,
                    vec![WsServerMessage::Error {
                        device_id: Some(guard[idx].id.clone()),
                        message: format!("protocol error: {e}"),
                        req_id,
                    }],
                );
                return;
            }
            let id = guard[idx].id.clone();
            hub.broadcast_state_change_locked(&guard, &id, req_id.map(|rid| (conn_id, rid)));
        }
        WsClientMessage::TextCmd { device_id, line } => {
            let mut guard = hub.bulbs.write().await;
            let Some(idx) = find_entry_index(&guard, Some(&device_id)) else {
                hub.send_direct(
                    conn_id,
                    vec![WsServerMessage::Error {
                        device_id: Some(device_id.clone()),
                        message: format!("device '{device_id}' not found"),
                        req_id: None,
                    }],
                );
                return;
            };
            let id = guard[idx].id.clone();
            match execute_text_on_sim_ext(&mut guard[idx].bulb, &line) {
                Ok(result) => {
                    hub.broadcast_state_change_locked(&guard, &id, None);
                    hub.send_direct(
                        conn_id,
                        vec![WsServerMessage::TextResult {
                            device_id: id,
                            result,
                        }],
                    );
                }
                Err(message) => {
                    hub.send_direct(
                        conn_id,
                        vec![WsServerMessage::Error {
                            device_id: Some(device_id),
                            message,
                            req_id: None,
                        }],
                    );
                }
            }
        }
    }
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
            hub.broadcast_msg(&WsServerMessage::Pong);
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
