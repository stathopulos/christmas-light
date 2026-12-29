//! The `bulb` binary connected to a hub from a later version, with a pattern that it doesn't know.

use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use bulb_client::{decode_hex, encode_hex};
use bulb_core::{BulbState, VirtualBulb, MAX_PACKET_LEN};
use bulb_testkit::newer::{NewerBulb, NewerMode};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;

type Bulb = Arc<Mutex<NewerBulb>>;

/// Answer one connection as `bulb sim-server` does.
async fn serve(stream: TcpStream, newer: Bulb) {
    let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
    let listing = {
        let newer = newer.lock().unwrap();
        let mut state = json!(newer.bulb.state);
        if let Some(mode) = &newer.mode {
            state["mode"] = serde_json::from_str(&mode.json).unwrap();
        }
        let telemetry = newer.bulb.telemetry();
        let other = BulbState::default();
        json!({ "type": "devices", "devices": [
            { "id": "b1", "name": "Porch", "state": state, "telemetry": telemetry },
            { "id": "b2", "name": "Tree", "state": other, "telemetry": telemetry },
        ]})
    };
    let _ = socket.send(Message::Text(listing.to_string().into())).await;
    while let Some(Ok(Message::Text(text))) = socket.next().await {
        let request: Value = serde_json::from_str(&text).unwrap();
        let mut buf = [0u8; MAX_PACKET_LEN];
        let reply = {
            let mut newer = newer.lock().unwrap();
            if let Some(hex) = request["hex"].as_str() {
                newer.write(&decode_hex(hex).unwrap()).unwrap();
            }
            match request["char"].as_str().unwrap_or("state") {
                "state" => newer.read_state(),
                "telemetry" => {
                    let len = newer.bulb.read_telemetry_gatt(&mut buf).unwrap();
                    buf[..len].to_vec()
                }
                _ => {
                    let len = newer.bulb.read_frame_gatt(&mut buf).unwrap();
                    buf[..len].to_vec()
                }
            }
        };
        let reply = json!({
            "type": "gatt_notify", "device_id": "b1", "char": request["char"].as_str().unwrap_or("state"),
            "hex": encode_hex(&reply), "req_id": request["req_id"],
        });
        let _ = socket.send(Message::Text(reply.to_string().into())).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_newer_pattern_can_be_seen_kept_and_replaced() {
    let mode = NewerMode {
        bytes: vec![1, 200, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0],
        json: r#"{"kind":"builtin","pattern":"meteor","params":{"speed":9,"intensity":8,"primary":{"r":7,"g":6,"b":5,"w":4},"secondary":{"r":3,"g":2,"b":1,"w":0}}}"#.into(),
    };
    let newer = Arc::new(Mutex::new(NewerBulb::new(VirtualBulb::new("Porch"), mode)));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", listener.local_addr().unwrap());
    let shared = newer.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve(stream, shared.clone()));
        }
    });

    let bulb = |args: &'static [&'static str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bulb"));
        command
            .args(["--transport", "ws", "--ws-url", &url])
            .args(args);
        async move {
            let run = move || command.output().unwrap();
            let Output {
                status,
                stdout,
                stderr,
            } = tokio::task::spawn_blocking(run).await.unwrap();
            assert!(
                status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&stderr)
            );
            String::from_utf8(stdout).unwrap()
        }
    };

    // One bulb with a newer pattern doesn't hide the others.
    let devices = bulb(&["devices"]).await;
    assert!(
        devices.contains("Porch") && devices.contains("Tree"),
        "{devices}"
    );

    let status = bulb(&["status"]).await;
    assert!(
        status.starts_with("Porch [ON] bri=78% (200) mode=newer pattern"),
        "{status}"
    );
    let watch = bulb(&["watch", "--plain", "--frames", "1"]).await;
    assert!(watch.contains("Mode: newer pattern"));
    // The hub still knows the live frame. A local rendering of Unknown is all black.
    assert!(!watch.contains("#000000+w00"), "{watch}");
    assert!(
        newer.lock().unwrap().received.is_empty(),
        "looking changed something"
    );

    assert!(bulb(&["brightness", "40%"])
        .await
        .contains("mode=newer pattern"));
    bulb(&["preset", "save", "3"]).await;
    let json: Value = serde_json::from_str(&bulb(&["--json", "off"]).await).unwrap();
    assert_eq!(json["state"]["mode"], json!({ "kind": "unknown" }));
    assert_eq!(json["state"]["power"], false);
    let sent = [vec![1, 2, 102], vec![1, 0x0B, 2], vec![1, 1, 0]];
    assert_eq!(newer.lock().unwrap().received, sent);

    assert!(bulb(&["pattern", "fire"]).await.contains("mode=fire"));
    assert!(newer.lock().unwrap().mode.is_none());
}
