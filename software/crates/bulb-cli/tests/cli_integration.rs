//! End-to-end integration tests for the compiled `bulb` CLI binary, `bulb-client`, and `bulb sim-server`.

use std::io::Write;
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use bulb_client::{
    BulbController, BulbDeviceInfo, TransportKind, WsClientMessage, WsServerMessage, WsSimTransport,
};
use bulb_core::text_cmd::TextResult;
use bulb_core::{BuiltinPattern, LightMode, Rgbw};
use futures::{SinkExt, StreamExt};
use serde_json::Value;
use sha2::Digest;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;

const BULB_BIN: &str = env!("CARGO_BIN_EXE_bulb");

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run_bulb(args: &[&str]) -> std::process::Output {
    Command::new(BULB_BIN)
        .args(args)
        .output()
        .expect("failed to execute bulb binary")
}

#[cfg(not(feature = "ble"))]
#[test]
fn headless_cli_rejects_bluetooth_only_options() {
    for args in [
        ["--transport", "ble", "devices"],
        ["devices", "--timeout", "1"],
        ["--ble-timeout", "1", "devices"],
    ] {
        assert_eq!(run_bulb(&args).status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn updates_need_a_real_bulb_a_firmware_image_and_a_key() {
    let dir = tempdir().unwrap();
    let firmware = dir.path().join("app.bin");
    let key = dir.path().join("owner.key");
    let (firmware, key) = (firmware.to_str().unwrap(), key.to_str().unwrap());
    let fails_with = |args: &[&str], reason: &str| {
        let output = run_bulb(args);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && error.contains(reason),
            "{error}"
        );
    };
    fails_with(&["update", firmware], "only a real bulb");
    fails_with(
        &["update", firmware, "--usb", "--device", "Porch"],
        "choose the USB bulb",
    );
    fails_with(
        &["--transport", "ws", "owner", "status", "--port", "unused"],
        "choose the USB bulb",
    );
    fails_with(
        &["--transport", "sim", "owner", "release", "--port", "unused"],
        "choose the USB bulb",
    );
    fails_with(
        &[
            "update",
            firmware,
            "--usb",
            "--transport",
            "sim",
            "--port",
            "unused",
        ],
        "choose the USB bulb",
    );
    fails_with(&["update", firmware, "--usb"], "can't read");
    std::fs::File::create(firmware)
        .unwrap()
        .set_len(8 * 1024 * 1024 + 1)
        .unwrap();
    fails_with(&["update", firmware, "--usb"], "8 MiB");
    std::fs::write(firmware, vec![0xE9; 100_000]).unwrap();
    fails_with(&["update", firmware, "--usb"], "isn't a firmware image");

    // The smallest image that passes: headers, the app descriptor and a SHA-256.
    let mut image = vec![0; 256];
    image[0] = 0xE9;
    image[12] = 5;
    image[80..95].copy_from_slice(b"bulb-fw-esp32c3");
    let args = ["update", firmware, "--usb", "--key", key];
    for (version, error) in [
        ("v0.9.0", "invalid firmware version"),
        ("1.2.3-", "invalid firmware version"),
        ("9.9.9", "Claim the bulb"),
    ] {
        image[48..80].fill(0);
        image[48..48 + version.len()].copy_from_slice(version.as_bytes());
        let hash = sha2::Sha256::digest(&image);
        std::fs::write(firmware, [&image[..], &hash[..]].concat()).unwrap();
        fails_with(&args, error);
    }
}

fn free_local_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().unwrap().port()
}

/// Minimal HTTP/1.1 helper over raw `TcpStream` so tests have zero extra HTTP client dependencies.
async fn http_request(
    port: u16,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    body: &str,
) -> Result<(u16, String, String), std::io::Error> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://localhost:5173\r\nConnection: close\r\n"
    );
    if let Some(ct) = content_type {
        req.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    if !body.is_empty() {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    req.push_str(body);

    stream.write_all(req.as_bytes()).await?;
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).await?;
    let text = String::from_utf8_lossy(&resp).to_string();
    let (headers, resp_body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status: u16 = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    Ok((status, headers.to_string(), resp_body.to_string()))
}

#[test]
fn single_shot_json_commands_and_state_file_persistence() {
    let dir = tempdir().unwrap();
    let sf = dir.path().join("sim-state.json");
    let sf_str = sf.to_str().unwrap();

    // List default virtual bulbs
    let out = run_bulb(&["--state-file", sf_str, "devices", "--json"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let devices: Vec<BulbDeviceInfo> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(devices.len(), 2);
    assert_eq!(devices[0].name, "Porch Left");
    assert_eq!(devices[1].name, "Tree Top");
    assert_eq!(devices[0].kind, TransportKind::Sim);

    // Set solid color on default bulb ("Porch Left")
    let out = run_bulb(&["--state-file", sf_str, "color", "#ff6600", "--json"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let res: TextResult = serde_json::from_slice(&out.stdout).unwrap();
    assert!(res.ok);
    assert!(res.gatt_hex.is_some());
    assert_eq!(
        res.state.mode,
        LightMode::Solid {
            color: Rgbw::new(0xff, 0x66, 0x00, 0x00)
        }
    );

    // Separate CLI invocation: change brightness and confirm previous color persisted!
    let out = run_bulb(&["--state-file", sf_str, "brightness", "50%", "--json"]);
    assert!(out.status.success());
    let res: TextResult = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(res.state.brightness, 128);
    assert_eq!(
        res.state.mode,
        LightMode::Solid {
            color: Rgbw::new(0xff, 0x66, 0x00, 0x00)
        }
    );

    // Set pattern & sleep timer on "Porch Left"
    let out = run_bulb(&[
        "--state-file",
        sf_str,
        "pattern",
        "fire",
        "speed=160",
        "intensity=220",
        "--json",
    ]);
    assert!(out.status.success());
    let res: TextResult = serde_json::from_slice(&out.stdout).unwrap();
    assert!(matches!(
        res.state.mode,
        LightMode::Builtin {
            pattern: BuiltinPattern::Fire,
            params,
        } if params.speed == 160 && params.intensity == 220
    ));

    let out = run_bulb(&[
        "--state-file",
        sf_str,
        "sleep",
        "timer",
        "30m",
        "fade=20",
        "--json",
    ]);
    assert!(out.status.success());
    let res: TextResult = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(res.state.sleep.timer_mins, 30);
    assert_eq!(res.state.sleep.fade_out_secs, 20);

    // Mutate second bulb independently in the same JSON file
    let out = run_bulb(&[
        "--state-file",
        sf_str,
        "--device",
        "Tree Top",
        "color",
        "#00aaff",
        "--json",
    ]);
    assert!(out.status.success());
    let tree_res: TextResult = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(tree_res.state.name.as_str(), "Tree Top");
    assert_eq!(
        tree_res.state.mode,
        LightMode::Solid {
            color: Rgbw::new(0x00, 0xaa, 0xff, 0x00)
        }
    );

    // Confirm "Porch Left" was untouched
    let out = run_bulb(&["--state-file", sf_str, "status", "--json"]);
    assert!(out.status.success());
    let porch_res: TextResult = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(porch_res.state.name.as_str(), "Porch Left");
    assert_eq!(porch_res.state.sleep.timer_mins, 30);
    assert!(matches!(
        porch_res.state.mode,
        LightMode::Builtin {
            pattern: BuiltinPattern::Fire,
            ..
        }
    ));

    // Explicit `clock` survives subsequent single-shot CLI invocations (not overwritten by host clock)
    let out = run_bulb(&["--state-file", sf_str, "clock", "22:59", "--json"]);
    assert!(out.status.success());
    let out = run_bulb(&[
        "--state-file",
        sf_str,
        "sleep",
        "schedule",
        "18:00",
        "23:00",
        "--json",
    ]);
    assert!(out.status.success());
    let out = run_bulb(&["--state-file", sf_str, "sim", "tick", "2m", "--json"]);
    assert!(out.status.success());
    let tick_res: TextResult = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        tick_res.telemetry.is_sleeping || tick_res.telemetry.sleep_remaining_secs <= 20,
        "expected 23:00 schedule off trigger to start fade/sleep after crossing from 22:59"
    );

    // Renaming default bulb `sim-1` does not create a phantom "Porch Left" on next default CLI call
    let out = run_bulb(&["--state-file", sf_str, "name", "Front Window", "--json"]);
    assert!(out.status.success());
    let out = run_bulb(&["--state-file", sf_str, "status", "--json"]);
    assert!(out.status.success());
    let renamed: TextResult = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(renamed.state.name.as_str(), "Front Window");

    let out = run_bulb(&["--state-file", sf_str, "devices", "--json"]);
    assert!(out.status.success());
    let devices_after: Vec<BulbDeviceInfo> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(devices_after.len(), 2);
    assert_eq!(devices_after[0].name, "Front Window");

    // Verify `cmd` subcommand works with custom sequence
    let out = run_bulb(&[
        "--state-file",
        sf_str,
        "cmd",
        "custom",
        "sequence",
        "ripple",
        "800",
        "#ff0000",
        "#00ff00",
        "gold",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let seq_res: TextResult = serde_json::from_slice(&out.stdout).unwrap();
    assert!(matches!(
        seq_res.state.mode,
        LightMode::Custom {
            custom: bulb_core::CustomPattern::Sequence { len: 3, .. }
        }
    ));
}

#[test]
fn piped_repl_ndjson_handles_scripted_session() {
    let dir = tempdir().unwrap();
    let sf = dir.path().join("repl.json");
    let sf_str = sf.to_str().unwrap();

    let script = "\
# Scripted AI dev-loop test
status
color warm
brightness 80%
pattern aurora speed=140
sleep timer 1m fade=10
sim tick 75s
sim button
sim battery 3400
sim charge on
custom paint static 1,1:#ff0000
frame
not_a_real_command
presets
quit
";

    let mut child = Command::new(BULB_BIN)
        .args(["--state-file", sf_str, "repl", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn bulb repl");

    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "repl failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        !stdout.contains("bulb["),
        "piped repl must suppress interactive prompt"
    );
    assert!(
        !stdout.contains("Christmas Bulb REPL"),
        "piped repl must suppress interactive banner"
    );

    let lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    // 13 commands before `quit` (including 1 intentional invalid command)
    assert_eq!(lines.len(), 13, "expected 13 NDJSON lines, got:\n{stdout}");

    // Parse each line as JSON
    let parsed: Vec<Value> = lines
        .iter()
        .map(|l| serde_json::from_str(l).expect("each NDJSON line must be valid JSON"))
        .collect();

    // Line 5 (index 5): `sim tick 75s` -> deep sleep
    let tick_res: TextResult = serde_json::from_value(parsed[5].clone()).unwrap();
    assert!(tick_res.telemetry.is_sleeping);
    assert!(!tick_res.state.power);

    // Line 6 (index 6): `sim button` -> wakes up
    let btn_res: TextResult = serde_json::from_value(parsed[6].clone()).unwrap();
    assert!(!btn_res.telemetry.is_sleeping);
    assert!(btn_res.state.power);

    // Line 7 (index 7): `sim battery 3400`
    let batt_res: TextResult = serde_json::from_value(parsed[7].clone()).unwrap();
    assert_eq!(batt_res.telemetry.battery_mv, 3400);

    // Line 8 (index 8): `sim charge on`
    let chg_res: TextResult = serde_json::from_value(parsed[8].clone()).unwrap();
    assert!(chg_res.telemetry.charging);

    // Line 9 (index 9): `custom paint static 1,1:#ff0000` -> center LED5 (idx 4) red
    let paint_res: TextResult = serde_json::from_value(parsed[9].clone()).unwrap();
    assert!(paint_res.frame[4].r > 0);
    assert_eq!(paint_res.frame[0], Rgbw::BLACK);

    // Line 11 (index 11): invalid command produces ok=false JSON without aborting REPL
    assert_eq!(parsed[11]["ok"], Value::Bool(false));
    assert!(parsed[11]["error"]
        .as_str()
        .unwrap()
        .contains("unknown command"));

    // Line 12 (index 12): `presets` still ran after the error!
    let presets_res: TextResult = serde_json::from_value(parsed[12].clone()).unwrap();
    assert!(presets_res.ok);
    assert!(presets_res.message.contains("presets:"));
}

#[test]
fn allocating_an_id_does_not_redirect_an_existing_name() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("bulbs.json");
    let path = path.to_str().unwrap();
    for (name, value) in [("Sim-4", "75"), ("NewBulb", "150")] {
        assert!(
            run_bulb(&["--state-file", path, "--device", name, "brightness", value])
                .status
                .success()
        );
    }
    let out = run_bulb(&[
        "--state-file",
        path,
        "--device",
        "sim-4",
        "--json",
        "status",
    ]);
    let status: TextResult = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status.state.name.as_str(), "Sim-4");
    assert_eq!(status.state.brightness, 75);
}

#[test]
fn watch_plain_and_ansi_render_deterministically() {
    let dir = tempdir().unwrap();
    let sf = dir.path().join("watch.json");
    let sf_str = sf.to_str().unwrap();

    // Activate fire pattern first
    let prep = run_bulb(&["--state-file", sf_str, "pattern", "fire", "speed=160"]);
    assert!(prep.status.success());

    let out = run_bulb(&["--state-file", sf_str, "--json", "watch", "--frames", "2"]);
    assert!(out.status.success());
    let lines = std::str::from_utf8(&out.stdout).unwrap();
    assert_eq!(lines.lines().count(), 2);
    for line in lines.lines() {
        let snapshot: Value = serde_json::from_str(line).unwrap();
        assert_eq!(snapshot["ok"], true);
        assert!(snapshot["state"].is_object() && snapshot["telemetry"].is_object());
        assert_eq!(snapshot["frame"].as_array().unwrap().len(), 9);
    }

    // Plain ASCII mode: 3 deterministic frames, ZERO ANSI escapes
    let out = run_bulb(&[
        "--state-file",
        sf_str,
        "watch",
        "--plain",
        "--frames",
        "3",
        "--step-ms",
        "250",
    ]);
    assert!(
        out.status.success(),
        "watch --plain failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let plain_text = String::from_utf8(out.stdout).unwrap();
    assert!(
        !plain_text.contains('\x1b'),
        "watch --plain must emit zero ANSI escape sequences"
    );
    assert!(plain_text.contains("[frame 1/3]"));
    assert!(plain_text.contains("[frame 2/3]"));
    assert!(plain_text.contains("[frame 3/3]"));
    for n in 1..=9 {
        assert!(
            plain_text.contains(&format!("LED{n}")),
            "watch output missing LED{n}"
        );
    }
    assert!(plain_text.contains("Batt:"));
    assert!(plain_text.contains("mA"));
    assert!(plain_text.contains("Sleep:"));
    assert!(plain_text.contains("fire("));

    // ANSI 24-bit truecolor mode: 2 deterministic frames with `\x1b[48;2;`
    let out_ansi = run_bulb(&[
        "--state-file",
        sf_str,
        "watch",
        "--frames",
        "2",
        "--step-ms",
        "100",
    ]);
    assert!(out_ansi.status.success());
    let ansi_text = String::from_utf8(out_ansi.stdout).unwrap();
    assert!(
        ansi_text.contains("\x1b[48;2;"),
        "watch ANSI mode must emit 24-bit truecolor escapes"
    );
    assert!(ansi_text.contains("[frame 1/2]"));
    assert!(ansi_text.contains("[frame 2/2]"));
}

#[test]
fn ble_inspect_dumps_exact_gatt_hex_without_mutating_state() {
    let dir = tempdir().unwrap();
    let sf = dir.path().join("ble-inspect.json");
    let sf_str = sf.to_str().unwrap();

    // Set known color
    let out = run_bulb(&["--state-file", sf_str, "color", "#112233", "--json"]);
    assert!(out.status.success());

    // Inspect BLE packet for `color warm` (ver=0x01, op=0x03, r=24=0x18, g=8=0x08, b=0x00, w=255=0xff)
    let out = run_bulb(&["--state-file", sf_str, "ble", "color", "warm", "--json"]);
    assert!(out.status.success());
    let res: TextResult = serde_json::from_slice(&out.stdout).unwrap();
    assert!(res.message.contains("gatt (6 bytes): 0103180800ff"));
    assert_eq!(res.gatt_hex.as_deref(), Some("0103180800ff"));

    // Confirm bulb state was NOT changed by `ble` inspect
    let out = run_bulb(&["--state-file", sf_str, "status", "--json"]);
    assert!(out.status.success());
    let st: TextResult = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        st.state.mode,
        LightMode::Solid {
            color: Rgbw::new(0x11, 0x22, 0x33, 0x00)
        }
    );
}

#[tokio::test]
async fn sim_server_http_ws_and_cli_ws_transport_end_to_end() {
    let port = free_local_port();
    let child = Command::new(BULB_BIN)
        .args([
            "sim-server",
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn bulb sim-server");
    let mut hub = ChildGuard(child);

    // Wait for HTTP /health to become ready
    let mut ready = false;
    for _ in 0..40 {
        if let Ok((200, _, _)) = http_request(port, "GET", "/health", None, "").await {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ready, "sim-server did not become ready on port {port}");

    // 1. Test CORS + GET /api/devices
    let (status, headers, body) = http_request(port, "GET", "/api/devices", None, "")
        .await
        .unwrap();
    assert_eq!(status, 200);
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("access-control-allow-origin: *"),
        "expected permissive CORS header, got:\n{headers}"
    );
    let dev_json: Value = serde_json::from_str(&body).unwrap();
    let devs = dev_json["devices"].as_array().unwrap();
    assert_eq!(devs.len(), 2);
    assert!(devs
        .iter()
        .all(|dev| dev["telemetry"]["clock_synced"] == true));
    assert_eq!(devs[0]["id"], "sim-1");
    assert_eq!(devs[0]["name"], "Porch Left");
    assert_eq!(devs[1]["id"], "sim-2");
    assert_eq!(devs[1]["name"], "Tree Top");

    // 2. Test GET /api/state?device=sim-2
    let (status, _, body) = http_request(port, "GET", "/api/state?device=sim-2", None, "")
        .await
        .unwrap();
    assert_eq!(status, 200);
    let st_json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(st_json["name"], "Tree Top");
    assert_eq!(st_json["state"]["mode"]["pattern"], "fire");

    // 3. Test POST /api/cmd with plain text body
    let (status, _, body) = http_request(
        port,
        "POST",
        "/api/cmd?device=sim-1",
        Some("text/plain"),
        "color #123456",
    )
    .await
    .unwrap();
    assert_eq!(status, 200, "body: {body}");
    let cmd_res: TextResult = serde_json::from_str(&body).unwrap();
    assert_eq!(
        cmd_res.state.mode,
        LightMode::Solid {
            color: Rgbw::new(0x12, 0x34, 0x56, 0x00)
        }
    );

    // 4. Test POST /api/cmd with JSON `{ "cmd": "..." }`
    let (status, _, body) = http_request(
        port,
        "POST",
        "/api/cmd",
        Some("application/json"),
        r#"{"cmd":"brightness 150","device_id":"sim-1"}"#,
    )
    .await
    .unwrap();
    assert_eq!(status, 200, "body: {body}");
    let cmd_res2: TextResult = serde_json::from_str(&body).unwrap();
    assert_eq!(cmd_res2.state.brightness, 150);

    // 5. Test `WsSimTransport` + `BulbController` against the live hub
    let ws_url = format!("ws://127.0.0.1:{port}/ws");
    assert!(WsSimTransport::connect(&ws_url, Some(" ")).await.is_err());
    let ws_transport = WsSimTransport::connect(&ws_url, Some("Porch Left"))
        .await
        .unwrap();
    let controller = BulbController::connect(Box::new(ws_transport))
        .await
        .unwrap();
    assert_eq!(controller.info().kind, TransportKind::WsSim);
    assert_eq!(controller.read_state().await.unwrap().brightness, 150);

    let r = controller
        .exec_text("pattern rainbow speed=190")
        .await
        .unwrap();
    assert!(matches!(
        r.state.mode,
        LightMode::Builtin {
            pattern: BuiltinPattern::Rainbow,
            params,
        } if params.speed == 190
    ));
    // The hub ticks every 250 ms, including while the CLI starts. A full battery on
    // charge has the same exact voltage no matter how many ticks elapse.
    controller.exec_text("sim charge on").await.unwrap();
    let r_batt = controller.exec_text("sim battery 4200").await.unwrap();
    assert_eq!(r_batt.telemetry.battery_mv, 4200);
    controller.exec_text("sim tick 1s").await.unwrap();

    // 6. Test raw WebSocket JSON protocol (`devices`, `ping` -> `pong`, `select`)
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let first_msg = ws_stream.next().await.unwrap().unwrap();
    let Message::Text(first_txt) = first_msg else {
        panic!("expected JSON text frame on connect");
    };
    let parsed_first: WsServerMessage = serde_json::from_str(first_txt.as_str()).unwrap();
    assert!(matches!(parsed_first, WsServerMessage::Devices { devices } if devices.len() == 2));

    let ping_json = serde_json::to_string(&WsClientMessage::Ping).unwrap();
    ws_stream
        .send(Message::Text(ping_json.into()))
        .await
        .unwrap();

    let mut saw_pong = false;
    for _ in 0..8 {
        if let Some(Ok(Message::Text(txt))) = ws_stream.next().await {
            if matches!(
                serde_json::from_str::<WsServerMessage>(txt.as_str()),
                Ok(WsServerMessage::Pong)
            ) {
                saw_pong = true;
                break;
            }
        }
    }
    assert!(saw_pong, "expected Pong response from sim-server");
    let _ = ws_stream.close(None).await;

    // 7. Test `bulb --transport ws` CLI commands (both `ws://.../ws` and `http://...`)
    let http_url = format!("http://127.0.0.1:{port}");
    let out_devs = tokio::task::spawn_blocking(move || {
        run_bulb(&[
            "--transport",
            "ws",
            "--ws-url",
            &ws_url,
            "devices",
            "--json",
        ])
    })
    .await
    .unwrap();
    assert!(
        out_devs.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_devs.stderr)
    );
    let ws_devs: Vec<BulbDeviceInfo> = serde_json::from_slice(&out_devs.stdout).unwrap();
    assert_eq!(ws_devs.len(), 2);
    assert_eq!(ws_devs[0].kind, TransportKind::WsSim);

    let out_status = tokio::task::spawn_blocking(move || {
        run_bulb(&[
            "--transport",
            "ws",
            "--ws-url",
            &http_url,
            "--device",
            "Porch Left",
            "status",
            "--json",
        ])
    })
    .await
    .unwrap();
    assert!(
        out_status.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_status.stderr)
    );
    let ws_status: TextResult = serde_json::from_slice(&out_status.stdout).unwrap();
    assert!(ws_status.telemetry.charging);
    assert_eq!(ws_status.telemetry.battery_mv, 4200);
    assert!(matches!(
        ws_status.state.mode,
        LightMode::Builtin {
            pattern: BuiltinPattern::Rainbow,
            ..
        }
    ));

    for (body, expected) in [
        (r#"{"device_id":"  ","cmd":"off"}"#, 404),
        (r#"{"device":false,"cmd":"off"}"#, 400),
    ] {
        let (status, _, _) = http_request(port, "POST", "/api/cmd", Some("application/json"), body)
            .await
            .unwrap();
        assert_eq!(status, expected);
    }
    controller.exec_text("name sim-2").await.unwrap();
    controller.disconnect().await.unwrap();
    assert!(controller.read_state().await.is_err());
    controller.disconnect().await.unwrap();
    let tree = WsSimTransport::connect(&format!("ws://127.0.0.1:{port}/ws"), Some("sim-2"))
        .await
        .unwrap();
    assert_eq!(
        BulbController::from_transport(Box::new(tree)).info().name,
        "Tree Top"
    );

    // 8. Test HTTP 404 on unknown device + extended sleep command over HTTP & CLI WS
    let (status, _, _) = http_request(
        port,
        "POST",
        "/api/cmd?device=no-such-bulb",
        Some("text/plain"),
        "status",
    )
    .await
    .unwrap();
    assert_eq!(status, 404);

    let (status, _, body) = http_request(
        port,
        "POST",
        "/api/cmd?device=sim-1",
        Some("text/plain"),
        "sleep button off",
    )
    .await
    .unwrap();
    assert_eq!(status, 200, "body: {body}");
    let btn_res: TextResult = serde_json::from_str(&body).unwrap();
    assert!(!btn_res.state.sleep.wake_on_button);

    let ws_url2 = format!("ws://127.0.0.1:{port}/ws");
    let out_blewake = tokio::task::spawn_blocking(move || {
        run_bulb(&[
            "--transport",
            "ws",
            "--ws-url",
            &ws_url2,
            "--device",
            "sim-1",
            "sleep",
            "blewake",
            "20s",
            "--json",
        ])
    })
    .await
    .unwrap();
    assert!(
        out_blewake.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_blewake.stderr)
    );
    let blewake_res: TextResult = serde_json::from_slice(&out_blewake.stdout).unwrap();
    assert_eq!(blewake_res.state.sleep.ble_wake_interval_secs, 20);

    // 9. Ctrl-C stops the hub while clients are connected. A killed hub writes no coverage data.
    #[cfg(unix)]
    {
        let interrupt = format!("kill -INT {}", hub.0.id());
        let sent = Command::new("sh").args(["-c", &interrupt]).status();
        assert!(sent.unwrap().success());
        let mut stopped = None;
        for _ in 0..200 {
            stopped = hub.0.try_wait().unwrap();
            if stopped.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(stopped.expect("sim-server ignored Ctrl-C").success());
    }
}

#[test]
fn cli_clock_sync_sleep_extensions_blank_device_and_watch_edge_cases() {
    let dir = tempdir().unwrap();
    let sf = dir.path().join("audit.json");
    let out = run_bulb(&[
        "--state-file",
        sf.to_str().unwrap(),
        "--device",
        "more than twenty four bytes",
        "--json",
        "off",
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["ok"],
        false
    );
    assert!(!sf.exists());
    let sf_str = sf.to_str().unwrap();

    // Blank `--device ""` falls back to default bulb and never persists a nameless phantom bulb.
    let out = run_bulb(&["--state-file", sf_str, "--device", "", "status", "--json"]);
    assert!(out.status.success());
    let res: TextResult = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(res.state.name.as_str(), "Porch Left");

    let out = run_bulb(&["--state-file", sf_str, "devices", "--json"]);
    assert!(out.status.success());
    let devs: Vec<BulbDeviceInfo> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(devs.len(), 2);

    // `clock sync` syncs wall clock; `sleep fade/button/blewake` work cleanly.
    let out = run_bulb(&["--state-file", sf_str, "clock", "sync", "--json"]);
    assert!(out.status.success());
    let res: TextResult = serde_json::from_slice(&out.stdout).unwrap();
    assert!(res.telemetry.clock_synced);

    let out = run_bulb(&["--state-file", sf_str, "sleep", "timer", "30m", "--json"]);
    assert!(out.status.success());
    let out = run_bulb(&["--state-file", sf_str, "sleep", "fade", "45s", "--json"]);
    assert!(out.status.success());
    let res: TextResult = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(res.state.sleep.timer_mins, 30);
    assert_eq!(res.state.sleep.fade_out_secs, 45);

    let out = run_bulb(&["--state-file", sf_str, "sleep", "button", "off", "--json"]);
    assert!(out.status.success());
    let res: TextResult = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!res.state.sleep.wake_on_button);

    let out = run_bulb(&["--state-file", sf_str, "sleep", "blewake", "off", "--json"]);
    assert!(out.status.success());
    let res: TextResult = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(res.state.sleep.ble_wake_interval_secs, 0);

    // Invalid fade range fails with non-zero exit code and structured JSON error.
    let out = run_bulb(&["--state-file", sf_str, "sleep", "fade", "700", "--json"]);
    assert!(!out.status.success());
    let err_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(err_json["ok"], Value::Bool(false));

    // `watch --frames 0` outputs nothing and exits cleanly (no `[frame 1/0]`).
    let out = run_bulb(&["--state-file", sf_str, "watch", "--plain", "--frames", "0"]);
    assert!(out.status.success());
    assert!(out.stdout.is_empty());

    // `watch` separates battery draw from 5V LED rail cap and displays clock, preset, and FW.
    assert!(run_bulb(&["--state-file", sf_str, "preset", "load", "2"])
        .status
        .success());
    assert!(run_bulb(&["--state-file", sf_str, "clock", "18:30"])
        .status
        .success());
    let out = run_bulb(&["--state-file", sf_str, "watch", "--plain", "--frames", "1"]);
    assert!(out.status.success());
    let watch_out = String::from_utf8(out.stdout).unwrap();
    assert!(watch_out.contains("(LED "));
    assert!(watch_out.contains("/370mA)"));
    assert!(watch_out.contains("Clock: 18:30"));
    assert!(watch_out.contains("Preset: #2"));
    assert!(watch_out.contains("FW: v0.1.0"));
}

#[test]
fn cli_accepts_calibrated_hue_and_individually_timed_pastels() {
    let run = |args: &[&str]| {
        let mut flags = vec!["--state-file", "none", "--json"];
        flags.extend(args);
        let out = run_bulb(&flags);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<TextResult>(&out.stdout)
            .unwrap()
            .state
            .mode
    };
    assert_eq!(
        run(&["color", "hsv", "30", "255", "255", "40"]),
        LightMode::Solid {
            color: Rgbw::new(255, 30, 0, 40)
        }
    );
    let mode = run(&[
        "custom",
        "sequence",
        "snap",
        "1200",
        "red@400",
        "blush",
        "lavender@2500",
        "speed=116",
    ]);
    let LightMode::Custom {
        custom: bulb_core::CustomPattern::Sequence {
            stops, len, speed, ..
        },
    } = mode
    else {
        panic!("expected a sequence");
    };
    assert_eq!((len, speed), (3, 116));
    for (stop, (index, duration)) in stops.iter().zip([(3, 4), (12, 12), (17, 25)]) {
        assert_eq!(stop.color, bulb_core::PALETTE_SWATCHES[index]);
        assert_eq!(stop.duration_ds, duration);
    }
}
