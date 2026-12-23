//! Local multi-bulb Virtual Bulb Hub (`bulb sim-server`) serving WebSocket `/ws` + CORS HTTP APIs.

use std::collections::HashMap;
use std::net::SocketAddr;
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

/// Shared state across all HTTP and WebSocket connections in `sim-server`.
pub struct SimHub {
    bulbs: RwLock<Vec<HubEntry>>,
    broadcast_tx: broadcast::Sender<String>,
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

        let (broadcast_tx, _) = broadcast::channel(256);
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
            let _ = self.broadcast_tx.send(json);
        }
    }

    async fn broadcast_device_update(&self, device_id: &str) {
        let (state_hex, telemetry_hex, devices) = {
            let guard = self.bulbs.read().await;
            let devices: Vec<WsDeviceSnapshot> = guard
                .iter()
                .map(|e| WsDeviceSnapshot::from_virtual_bulb(e.id.clone(), &e.bulb))
                .collect();
            let target = devices.iter().find(|d| d.id == device_id);
            (
                target.and_then(|d| d.state_hex.clone()),
                target.and_then(|d| d.telemetry_hex.clone()),
                devices,
            )
        };

        if let Some(hex) = state_hex {
            self.broadcast_msg(&WsServerMessage::GattNotify {
                device_id: device_id.to_string(),
                characteristic: "state".to_string(),
                hex,
                req_id: None,
            });
        }
        if let Some(hex) = telemetry_hex {
            self.broadcast_msg(&WsServerMessage::GattNotify {
                device_id: device_id.to_string(),
                characteristic: "telemetry".to_string(),
                hex,
                req_id: None,
            });
        }
        self.broadcast_msg(&WsServerMessage::Devices { devices });
    }
}

fn find_entry_index(entries: &[HubEntry], selector: Option<&str>) -> Option<usize> {
    match selector.map(str::trim).filter(|s| !s.is_empty()) {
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

            let (changed_states, all_telemetry, devices_snapshot) = {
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

                (changed_states, all_telemetry, devices_snapshot)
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
    })
}

/// Start `bulb sim-server` bound to `{host}:{port}` until Ctrl-C.
pub async fn run_sim_server(host: &str, port: u16) -> Result<(), BulbError> {
    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .map_err(|e| BulbError::Transport(format!("invalid bind address '{host}:{port}': {e}")))?;

    let hub = SimHub::new_default();
    let ticker = spawn_ticker(Arc::clone(&hub));
    let app = build_router(hub);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;

    println!("Christmas Bulb Virtual Hub listening on http://{bound}");
    println!("  WebSocket: ws://{bound}/ws");
    println!("  HTTP API:  GET /api/devices | GET /api/state | POST /api/cmd");
    println!("  Bulbs:     sim-1 (\"Porch Left\" - Warm White), sim-2 (\"Tree Top\" - Fire)");
    println!("Press Ctrl-C to stop.");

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
                let dev = map
                    .get("device_id")
                    .or_else(|| map.get("device"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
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
                execute_text_on_sim_ext(&mut guard[idx].bulb, &cmd_line)
                    .map(|res| (id, res))
                    .map_err(|err| (StatusCode::BAD_REQUEST, err))
            }
            None => Err((
                StatusCode::NOT_FOUND,
                format!("device '{}' not found", selector.unwrap_or("sim-1")),
            )),
        }
    };

    match exec_out {
        Ok((device_id, result)) => {
            hub.broadcast_device_update(&device_id).await;
            (StatusCode::OK, Json(serde_json::to_value(result).unwrap()))
        }
        Err((status, err)) => (status, Json(json!({ "ok": false, "error": err }))),
    }
}

async fn ws_upgrade(ws: WebSocketUpgrade, State(hub): State<Arc<SimHub>>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, hub))
}

async fn handle_ws(socket: WebSocket, hub: Arc<SimHub>) {
    let (mut sender, mut receiver) = socket.split();
    let mut rx = hub.broadcast_tx.subscribe();

    // Send initial `devices` snapshot and initial `gatt_notify` for `sim-1`.
    let initial_devices = hub.snapshots().await;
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
            broadcast_res = rx.recv() => {
                match broadcast_res {
                    Ok(json) => {
                        if sender.send(Message::Text(json.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            maybe_msg = receiver.next() => {
                match maybe_msg {
                    Some(Ok(Message::Text(text))) => {
                        let replies = process_ws_client_text(&hub, text.as_str()).await;
                        for reply in replies {
                            if let Ok(json) = serde_json::to_string(&reply) {
                                if sender.send(Message::Text(json.into())).await.is_err() {
                                    return;
                                }
                            }
                        }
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

async fn process_ws_client_text(hub: &Arc<SimHub>, raw: &str) -> Vec<WsServerMessage> {
    let msg: WsClientMessage = match serde_json::from_str(raw) {
        Ok(m) => m,
        Err(e) => {
            return vec![WsServerMessage::Error {
                device_id: None,
                message: format!("invalid client message: {e}"),
                req_id: None,
            }];
        }
    };

    match msg {
        WsClientMessage::Ping => vec![WsServerMessage::Pong],
        WsClientMessage::Select { device_id, req_id } => {
            let guard = hub.bulbs.read().await;
            let Some(idx) = find_entry_index(&guard, Some(&device_id)) else {
                return vec![WsServerMessage::Error {
                    device_id: Some(device_id.clone()),
                    message: format!("device '{device_id}' not found"),
                    req_id,
                }];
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
            out
        }
        WsClientMessage::GattRead {
            device_id,
            characteristic,
            req_id,
        } => {
            let guard = hub.bulbs.read().await;
            let Some(idx) = find_entry_index(&guard, Some(&device_id)) else {
                return vec![WsServerMessage::Error {
                    device_id: Some(device_id.clone()),
                    message: format!("device '{device_id}' not found"),
                    req_id,
                }];
            };
            let entry = &guard[idx];
            match read_char_hex(&entry.bulb, &characteristic) {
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
            }
        }
        WsClientMessage::GattWrite {
            device_id,
            hex,
            req_id,
        } => {
            let payload = match decode_hex(&hex) {
                Ok(b) => b,
                Err(e) => {
                    return vec![WsServerMessage::Error {
                        device_id: Some(device_id),
                        message: e.to_string(),
                        req_id,
                    }];
                }
            };

            let (resolved_id, state_hex) = {
                let mut guard = hub.bulbs.write().await;
                let Some(idx) = find_entry_index(&guard, Some(&device_id)) else {
                    return vec![WsServerMessage::Error {
                        device_id: Some(device_id.clone()),
                        message: format!("device '{device_id}' not found"),
                        req_id,
                    }];
                };
                if let Err(e) = guard[idx].bulb.handle_gatt_write(&payload) {
                    return vec![WsServerMessage::Error {
                        device_id: Some(guard[idx].id.clone()),
                        message: format!("protocol error: {e}"),
                        req_id,
                    }];
                }
                let id = guard[idx].id.clone();
                let s_hex = read_char_hex(&guard[idx].bulb, "state").ok();
                (id, s_hex)
            };

            hub.broadcast_device_update(&resolved_id).await;
            if let (Some(rid), Some(hex)) = (req_id, state_hex) {
                vec![WsServerMessage::GattNotify {
                    device_id: resolved_id,
                    characteristic: "state".to_string(),
                    hex,
                    req_id: Some(rid),
                }]
            } else {
                Vec::new()
            }
        }
        WsClientMessage::TextCmd { device_id, line } => {
            let exec_res = {
                let mut guard = hub.bulbs.write().await;
                let Some(idx) = find_entry_index(&guard, Some(&device_id)) else {
                    return vec![WsServerMessage::Error {
                        device_id: Some(device_id.clone()),
                        message: format!("device '{device_id}' not found"),
                        req_id: None,
                    }];
                };
                let id = guard[idx].id.clone();
                execute_text_on_sim_ext(&mut guard[idx].bulb, &line).map(|res| (id, res))
            };

            match exec_res {
                Ok((id, result)) => {
                    hub.broadcast_device_update(&id).await;
                    vec![WsServerMessage::TextResult {
                        device_id: id,
                        result,
                    }]
                }
                Err(message) => vec![WsServerMessage::Error {
                    device_id: Some(device_id),
                    message,
                    req_id: None,
                }],
            }
        }
    }
}
