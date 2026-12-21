//! WebSocket client transport (`WsSimTransport`) and shared JSON wire schema for `bulb sim-server`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bulb_core::text_cmd::TextResult;
use bulb_core::{
    encode_frame, encode_state, encode_telemetry, BulbState, DeviceTelemetry, Rgbw, LED_COUNT,
    MAX_PACKET_LEN,
};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};
use tokio_tungstenite::tungstenite::Message;

use crate::error::BulbError;
use crate::hex::{decode_hex, encode_hex};
use crate::transport::{BulbDeviceInfo, BulbTransport, TransportKind};

const WS_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Device summary included in `WsServerMessage::Devices` and HTTP `/api/devices` / `/api/state`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsDeviceSnapshot {
    pub id: String,
    pub name: String,
    pub state: BulbState,
    pub telemetry: DeviceTelemetry,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame: Option<[Rgbw; LED_COUNT]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_hex: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub telemetry_hex: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_hex: Option<String>,
}

impl WsDeviceSnapshot {
    /// Build a complete snapshot from a `VirtualBulb`.
    pub fn from_virtual_bulb(id: impl Into<String>, bulb: &bulb_core::VirtualBulb) -> Self {
        let mut sbuf = [0u8; MAX_PACKET_LEN];
        let mut tbuf = [0u8; MAX_PACKET_LEN];
        let mut fbuf = [0u8; MAX_PACKET_LEN];
        let state_hex = bulb
            .read_state_gatt(&mut sbuf)
            .ok()
            .map(|n| encode_hex(&sbuf[..n]));
        let telemetry_hex = bulb
            .read_telemetry_gatt(&mut tbuf)
            .ok()
            .map(|n| encode_hex(&tbuf[..n]));
        let frame_hex = bulb
            .read_frame_gatt(&mut fbuf)
            .ok()
            .map(|n| encode_hex(&fbuf[..n]));

        Self {
            id: id.into(),
            name: bulb.state.name.to_string(),
            state: bulb.state,
            telemetry: bulb.telemetry(),
            frame: Some(bulb.render_frame()),
            state_hex,
            telemetry_hex,
            frame_hex,
        }
    }

    fn state_bytes(&self) -> Option<Vec<u8>> {
        if let Some(hex) = &self.state_hex {
            if let Ok(b) = decode_hex(hex) {
                return Some(b);
            }
        }
        let mut buf = [0u8; MAX_PACKET_LEN];
        encode_state(&self.state, &mut buf)
            .ok()
            .map(|n| buf[..n].to_vec())
    }

    fn telemetry_bytes(&self) -> Option<Vec<u8>> {
        if let Some(hex) = &self.telemetry_hex {
            if let Ok(b) = decode_hex(hex) {
                return Some(b);
            }
        }
        let mut buf = [0u8; MAX_PACKET_LEN];
        encode_telemetry(&self.telemetry, &mut buf)
            .ok()
            .map(|n| buf[..n].to_vec())
    }

    fn frame_bytes(&self) -> Option<Vec<u8>> {
        if let Some(hex) = &self.frame_hex {
            if let Ok(b) = decode_hex(hex) {
                return Some(b);
            }
        }
        if let Some(frame) = &self.frame {
            let mut buf = [0u8; MAX_PACKET_LEN];
            return encode_frame(frame, &mut buf)
                .ok()
                .map(|n| buf[..n].to_vec());
        }
        None
    }
}

/// Messages sent from WebSocket clients (CLI, Web app, iOS) to `bulb sim-server`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WsClientMessage {
    GattWrite {
        device_id: String,
        hex: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        req_id: Option<u64>,
    },
    GattRead {
        device_id: String,
        #[serde(rename = "char")]
        characteristic: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        req_id: Option<u64>,
    },
    TextCmd {
        device_id: String,
        line: String,
    },
    Select {
        device_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        req_id: Option<u64>,
    },
    Ping,
}

/// Messages broadcast or sent directly by `bulb sim-server` to WebSocket clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WsServerMessage {
    Devices {
        devices: Vec<WsDeviceSnapshot>,
    },
    GattNotify {
        device_id: String,
        #[serde(rename = "char")]
        characteristic: String,
        hex: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        req_id: Option<u64>,
    },
    TextResult {
        device_id: String,
        result: TextResult,
    },
    Pong,
    Error {
        #[serde(skip_serializing_if = "Option::is_none")]
        device_id: Option<String>,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        req_id: Option<u64>,
    },
}

/// Normalize user-supplied HTTP or WebSocket URLs into a `/ws` WebSocket endpoint URL.
pub fn normalize_ws_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let converted = if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if trimmed.starts_with("ws://") || trimmed.starts_with("wss://") {
        trimmed.to_string()
    } else {
        format!("ws://{trimmed}")
    };

    // Append `/ws` if no path was specified beyond host:port.
    if let Some(scheme_end) = converted.find("://") {
        let after_scheme = &converted[scheme_end + 3..];
        if !after_scheme.contains('/') {
            return format!("{converted}/ws");
        }
        if converted.ends_with('/') {
            return format!("{converted}ws");
        }
    }
    converted
}

/// Query all virtual bulbs currently hosted by a running `bulb sim-server`.
pub async fn list_ws_devices(ws_url: &str) -> Result<Vec<BulbDeviceInfo>, BulbError> {
    let url = normalize_ws_url(ws_url);
    let (mut ws_stream, _) =
        tokio::time::timeout(WS_REQUEST_TIMEOUT, tokio_tungstenite::connect_async(&url))
            .await
            .map_err(|_| BulbError::WebSocket(format!("timed out connecting to {url}")))?
            .map_err(|e| BulbError::WebSocket(format!("failed to connect to {url}: {e}")))?;

    let devices = tokio::time::timeout(WS_REQUEST_TIMEOUT, async {
        while let Some(msg) = ws_stream.next().await {
            let msg = msg.map_err(|e| BulbError::WebSocket(format!("ws read error: {e}")))?;
            if let Message::Text(text) = msg {
                if let Ok(WsServerMessage::Devices { devices }) =
                    serde_json::from_str::<WsServerMessage>(text.as_str())
                {
                    return Ok(devices);
                }
            }
        }
        Err(BulbError::WebSocket(
            "connection closed before receiving device list".into(),
        ))
    })
    .await
    .map_err(|_| BulbError::WebSocket("timed out waiting for device list".into()))??;

    let _ = ws_stream.close(None).await;

    Ok(devices
        .into_iter()
        .map(|d| BulbDeviceInfo {
            id: d.id,
            name: d.name,
            rssi: None,
            kind: TransportKind::WsSim,
        })
        .collect())
}

type PendingRpc = (u64, String, oneshot::Sender<Result<Vec<u8>, String>>);

// Text replies have no request ID. A late reply must be consumed before another text command.
#[derive(Default)]
enum TextRequest {
    #[default]
    Idle,
    Waiting(oneshot::Sender<Result<TextResult, String>>),
    TimedOut,
}

struct WsSharedState {
    name: String,
    state_bytes: Option<Vec<u8>>,
    telemetry_bytes: Option<Vec<u8>>,
    frame_bytes: Option<Vec<u8>>,
    pending_rpc: Option<PendingRpc>,
    pending_text: TextRequest,
    closed: bool,
}

/// WebSocket transport connected to a running `bulb sim-server` virtual bulb hub.
pub struct WsSimTransport {
    device_id: String,
    shared: Arc<Mutex<WsSharedState>>,
    outbound_tx: mpsc::UnboundedSender<String>,
    op_lock: AsyncMutex<()>,
    next_req_id: AtomicU64,
}

impl WsSimTransport {
    /// Connect to a `bulb sim-server` WebSocket endpoint and select a bulb by id or name.
    pub async fn connect(ws_url: &str, device_selector: Option<&str>) -> Result<Self, BulbError> {
        let url = normalize_ws_url(ws_url);
        let (ws_stream, _) =
            tokio::time::timeout(WS_REQUEST_TIMEOUT, tokio_tungstenite::connect_async(&url))
                .await
                .map_err(|_| BulbError::WebSocket(format!("timed out connecting to {url}")))?
                .map_err(|e| BulbError::WebSocket(format!("failed to connect to {url}: {e}")))?;

        let (mut write, mut read) = ws_stream.split();

        // Wait for the server's initial `devices` snapshot.
        let devices = tokio::time::timeout(WS_REQUEST_TIMEOUT, async {
            while let Some(msg) = read.next().await {
                let msg = msg.map_err(|e| BulbError::WebSocket(format!("ws read error: {e}")))?;
                if let Message::Text(text) = msg {
                    if let Ok(WsServerMessage::Devices { devices }) =
                        serde_json::from_str::<WsServerMessage>(text.as_str())
                    {
                        return Ok(devices);
                    }
                }
            }
            Err(BulbError::WebSocket(
                "websocket closed before receiving initial devices list".into(),
            ))
        })
        .await
        .map_err(|_| BulbError::WebSocket("timed out waiting for hub handshake".into()))??;

        let selected = match device_selector.map(str::trim).filter(|s| !s.is_empty()) {
            Some(needle) => devices
                .iter()
                .find(|d| d.id.eq_ignore_ascii_case(needle))
                .or_else(|| devices.iter().find(|d| d.name.eq_ignore_ascii_case(needle)))
                .or_else(|| {
                    let lower = needle.to_ascii_lowercase();
                    devices
                        .iter()
                        .find(|d| d.name.to_ascii_lowercase().contains(&lower))
                })
                .cloned()
                .ok_or_else(|| {
                    BulbError::DeviceNotFound(format!("WS hub bulb '{needle}' not found"))
                })?,
            None => devices
                .iter()
                .find(|d| d.name.eq_ignore_ascii_case("Porch Left") || d.id == "sim-1")
                .or_else(|| devices.first())
                .cloned()
                .ok_or_else(|| BulbError::DeviceNotFound("WS hub has no simulated bulbs".into()))?,
        };

        let device_id = selected.id.clone();

        // Inform the hub which device this socket selected and wait for its correlated reply
        // so unsolicited initial broadcasts never race with subsequent GATT RPCs.
        let select_req_id = 1u64;
        let select_json = serde_json::to_string(&WsClientMessage::Select {
            device_id: device_id.clone(),
            req_id: Some(select_req_id),
        })?;
        write
            .send(Message::Text(select_json.into()))
            .await
            .map_err(|e| BulbError::WebSocket(format!("ws send failed: {e}")))?;

        let shared = Arc::new(Mutex::new(WsSharedState {
            name: selected.name.clone(),
            state_bytes: selected.state_bytes(),
            telemetry_bytes: selected.telemetry_bytes(),
            frame_bytes: selected.frame_bytes(),
            pending_rpc: None,
            pending_text: TextRequest::Idle,
            closed: false,
        }));

        let (select_tx, select_rx) = oneshot::channel();
        if let Ok(mut st) = shared.lock() {
            st.pending_rpc = Some((select_req_id, "state".to_string(), select_tx));
        }

        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();

        let shared_bg = Arc::clone(&shared);
        let target_id = device_id.clone();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    maybe_out = outbound_rx.recv() => {
                        match maybe_out {
                            Some(json) => {
                                if write.send(Message::Text(json.into())).await.is_err() {
                                    break;
                                }
                            }
                            None => {
                                let _ = write.close().await;
                                break;
                            }
                        }
                    }
                    maybe_in = read.next() => {
                        match maybe_in {
                            Some(Ok(Message::Text(text))) => {
                                if let Ok(server_msg) = serde_json::from_str::<WsServerMessage>(text.as_str()) {
                                    handle_server_msg(&shared_bg, &target_id, server_msg);
                                }
                            }
                            Some(Ok(Message::Ping(data))) => {
                                let _ = write.send(Message::Pong(data)).await;
                            }
                            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                                break;
                            }
                            Some(Ok(_)) => {}
                        }
                    }
                }
            }

            if let Ok(mut guard) = shared_bg.lock() {
                guard.closed = true;
                if let Some((_, _, tx)) = guard.pending_rpc.take() {
                    let _ = tx.send(Err("websocket connection closed".into()));
                }
                guard.pending_text = TextRequest::Idle;
            }
        });

        let _ = tokio::time::timeout(WS_REQUEST_TIMEOUT, select_rx)
            .await
            .map_err(|_| BulbError::WebSocket("timed out waiting for select ack".into()))?
            .map_err(|_| BulbError::WebSocket("websocket closed during select".into()))?
            .map_err(BulbError::WebSocket)?;

        Ok(Self {
            device_id,
            shared,
            outbound_tx,
            op_lock: AsyncMutex::new(()),
            next_req_id: AtomicU64::new(select_req_id + 1),
        })
    }

    fn send_msg(&self, msg: &WsClientMessage) -> Result<(), BulbError> {
        let json = serde_json::to_string(msg)?;
        self.outbound_tx
            .send(json)
            .map_err(|_| BulbError::WebSocket("websocket background task closed".into()))
    }

    async fn call_rpc(
        &self,
        expected_char: &str,
        build_msg: impl FnOnce(u64) -> WsClientMessage,
        timeout_msg: &str,
    ) -> Result<Vec<u8>, BulbError> {
        let _guard = self.op_lock.lock().await;
        let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut st = self
                .shared
                .lock()
                .map_err(|_| BulbError::WebSocket("ws state mutex poisoned".into()))?;
            if st.closed {
                return Err(BulbError::WebSocket("websocket disconnected".into()));
            }
            st.pending_rpc = Some((req_id, expected_char.to_string(), tx));
        }

        if let Err(e) = self.send_msg(&build_msg(req_id)) {
            if let Ok(mut st) = self.shared.lock() {
                st.pending_rpc = None;
            }
            return Err(e);
        }

        match tokio::time::timeout(WS_REQUEST_TIMEOUT, rx).await {
            Ok(Ok(Ok(bytes))) => Ok(bytes),
            Ok(Ok(Err(err))) => Err(BulbError::WebSocket(err)),
            Ok(Err(_)) => Err(BulbError::WebSocket("websocket disconnected".into())),
            Err(_) => {
                if let Ok(mut st) = self.shared.lock() {
                    if matches!(st.pending_rpc, Some((id, _, _)) if id == req_id) {
                        st.pending_rpc = None;
                    }
                }
                Err(BulbError::WebSocket(timeout_msg.to_string()))
            }
        }
    }

    async fn read_char(&self, characteristic: &str) -> Result<Vec<u8>, BulbError> {
        let ch = characteristic.to_string();
        let dev = self.device_id.clone();
        self.call_rpc(
            characteristic,
            move |req_id| WsClientMessage::GattRead {
                device_id: dev,
                characteristic: ch,
                req_id: Some(req_id),
            },
            &format!("timed out reading '{characteristic}' from WS hub"),
        )
        .await
    }
}

fn handle_server_msg(shared: &Arc<Mutex<WsSharedState>>, target_id: &str, msg: WsServerMessage) {
    let Ok(mut st) = shared.lock() else {
        return;
    };
    match msg {
        WsServerMessage::Devices { devices } => {
            if let Some(dev) = devices.into_iter().find(|d| d.id == target_id) {
                st.name = dev.name.clone();
                if let Some(b) = dev.state_bytes() {
                    st.state_bytes = Some(b);
                }
                if let Some(b) = dev.telemetry_bytes() {
                    st.telemetry_bytes = Some(b);
                }
                if let Some(b) = dev.frame_bytes() {
                    st.frame_bytes = Some(b);
                }
            }
        }
        WsServerMessage::GattNotify {
            device_id,
            characteristic,
            hex,
            req_id,
        } if device_id == target_id => {
            if let Ok(bytes) = decode_hex(&hex) {
                match characteristic.as_str() {
                    "state" => {
                        if let Ok(decoded) = bulb_core::decode_state(&bytes) {
                            st.name = decoded.name.to_string();
                        }
                        st.state_bytes = Some(bytes.clone());
                    }
                    "telemetry" => {
                        st.telemetry_bytes = Some(bytes.clone());
                    }
                    "frame" => {
                        st.frame_bytes = Some(bytes.clone());
                    }
                    _ => {}
                }
                if let Some(rid) = req_id {
                    let matches_pending = matches!(
                        &st.pending_rpc,
                        Some((pending_id, pending_char, _))
                            if *pending_id == rid && *pending_char == characteristic
                    );
                    if matches_pending {
                        if let Some((_, _, tx)) = st.pending_rpc.take() {
                            let _ = tx.send(Ok(bytes));
                        }
                    }
                }
            }
        }
        WsServerMessage::TextResult { device_id, result } if device_id == target_id => {
            if let TextRequest::Waiting(tx) = std::mem::take(&mut st.pending_text) {
                st.name = result.state.name.to_string();
                let _ = tx.send(Ok(result));
            }
        }
        WsServerMessage::Error {
            device_id,
            message,
            req_id,
        } => {
            if let Some(rid) = req_id {
                if matches!(&st.pending_rpc, Some((pending_id, _, _)) if *pending_id == rid) {
                    if let Some((_, _, tx)) = st.pending_rpc.take() {
                        let _ = tx.send(Err(message));
                    }
                }
                return;
            }
            if device_id.is_none() || device_id.as_deref() == Some(target_id) {
                match std::mem::take(&mut st.pending_text) {
                    TextRequest::Waiting(tx) => {
                        let _ = tx.send(Err(message));
                    }
                    TextRequest::TimedOut => {}
                    TextRequest::Idle => {
                        if let Some((_, _, tx)) = st.pending_rpc.take() {
                            let _ = tx.send(Err(message));
                        }
                    }
                }
            }
        }
        WsServerMessage::GattNotify { .. }
        | WsServerMessage::TextResult { .. }
        | WsServerMessage::Pong => {}
    }
}

#[async_trait]
impl BulbTransport for WsSimTransport {
    fn info(&self) -> BulbDeviceInfo {
        let name = self
            .shared
            .lock()
            .map(|s| s.name.clone())
            .unwrap_or_else(|_| self.device_id.clone());
        BulbDeviceInfo {
            id: self.device_id.clone(),
            name,
            rssi: None,
            kind: TransportKind::WsSim,
        }
    }

    async fn write_gatt_command(&self, payload: &[u8]) -> Result<(), BulbError> {
        let dev = self.device_id.clone();
        let hex = encode_hex(payload);
        self.call_rpc(
            "state",
            move |req_id| WsClientMessage::GattWrite {
                device_id: dev,
                hex,
                req_id: Some(req_id),
            },
            "timed out waiting for gatt_write ack",
        )
        .await
        .map(|_| ())
    }

    async fn read_gatt_state(&self) -> Result<Vec<u8>, BulbError> {
        self.read_char("state").await
    }

    async fn read_gatt_telemetry(&self) -> Result<Vec<u8>, BulbError> {
        self.read_char("telemetry").await
    }

    async fn read_gatt_frame(&self) -> Result<Vec<u8>, BulbError> {
        self.read_char("frame").await
    }

    async fn exec_sim_text(&self, line: &str) -> Result<Option<TextResult>, BulbError> {
        let _guard = self.op_lock.lock().await;
        let (tx, rx) = oneshot::channel();
        {
            let mut st = self
                .shared
                .lock()
                .map_err(|_| BulbError::WebSocket("ws state mutex poisoned".into()))?;
            if st.closed {
                return Err(BulbError::WebSocket("websocket disconnected".into()));
            }
            if !matches!(st.pending_text, TextRequest::Idle) {
                return Err(BulbError::WebSocket(
                    "wait for the previous text reply or reconnect".into(),
                ));
            }
            st.pending_text = TextRequest::Waiting(tx);
        }

        if let Err(e) = self.send_msg(&WsClientMessage::TextCmd {
            device_id: self.device_id.clone(),
            line: line.to_string(),
        }) {
            if let Ok(mut st) = self.shared.lock() {
                st.pending_text = TextRequest::Idle;
            }
            return Err(e);
        }

        match tokio::time::timeout(WS_REQUEST_TIMEOUT, rx).await {
            Ok(Ok(result)) => result.map(Some).map_err(BulbError::Command),
            Ok(Err(_)) => Err(BulbError::WebSocket(
                "websocket closed while awaiting text_cmd".into(),
            )),
            Err(_) => {
                if let Ok(mut st) = self.shared.lock() {
                    if matches!(st.pending_text, TextRequest::Waiting(_)) {
                        st.pending_text = TextRequest::TimedOut;
                    }
                }
                Err(BulbError::WebSocket(
                    "timed out waiting for text_cmd result".into(),
                ))
            }
        }
    }
}
