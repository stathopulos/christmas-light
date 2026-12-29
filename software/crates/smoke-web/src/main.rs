//! Validate a built bundle and load it in a real browser.
use axum::{
    body::Bytes,
    extract::{self, State},
    http::StatusCode,
    response::Html,
    routing::{get, post},
    Router,
};
use bulb_core::{
    diagnostics::CHAR_DIAGNOSTICS_UUID, text_cmd::execute_text_on_sim, VirtualBulb,
    CHAR_COMMAND_UUID, CHAR_FRAME_UUID, CHAR_STATE_UUID, CHAR_TELEMETRY_UUID, MAX_PACKET_LEN,
    SERVICE_UUID,
};
use std::{
    env,
    error::Error,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, process::Command, sync::mpsc, time::timeout};
use tower_http::services::ServeDir;

mod updater;

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

/// Download limits in bytes, 5 to 7% above the sizes when they were set. Raise one when a feature
/// is worth the download.
const MAX_CONTROLLER_BYTES: u64 = 600_000;
const MAX_INSTALLER_BYTES: u64 = 370_000;
const MAX_UPDATER_BYTES: u64 = 385_000;

/// First app slot in the USB image. Bluetooth writes the app to the inactive slot.
const APP: usize = 0x10000;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result {
    let mut args = env::args_os().skip(1);
    let dist = PathBuf::from(
        args.next()
            .ok_or("usage: smoke-web <bundle> [<esp-qemu>]")?,
    );
    let installer = dist.join("flash");
    check_size(&dist, &["flash", "update"], MAX_CONTROLLER_BYTES)?;
    let update = dist.join("update");
    if update.is_dir() || installer.is_dir() {
        check_size(&update, &[], MAX_UPDATER_BYTES)?;
        updater::check(&update).await?;
    }
    if installer.is_dir() {
        // The firmware benchmarks limit the size of the image.
        check_size(
            &installer,
            &["firmware.bin", "app.bin"],
            MAX_INSTALLER_BYTES,
        )?;
        let app = fs::read(installer.join("app.bin"))?;
        let image = fs::read(installer.join("firmware.bin"))?;
        if image.get(APP..) != Some(app.as_slice()) {
            return Err("the Bluetooth download differs from the USB application".into());
        }
        bulb_update::FirmwareImage::parse(app)?;
        // Corrupt the bootloader alone. The embedded application digest still matches.
        let mut damaged = image;
        damaged[0] ^= 1;
        let routes = Router::new().route("/firmware.bin", get(move || async move { damaged }));
        let script = r#"
          Object.defineProperty(navigator, "serial", { value: {} });
          const timer = setInterval(() => {
            const button = document.getElementById("install");
            const log = document.getElementById("log").textContent;
            if (button.disabled && !log) return;
            clearInterval(timer);
            const rejected = button.disabled && log.includes("does not match this installer");
            fetch("/result", {method: "POST", body: rejected ? "rejected" : "unexpected: " + log});
          }, 20);
        "#;
        let result = run_page(&installer, script, routes, Duration::from_secs(20)).await?;
        if result.as_deref() != Some("rejected") {
            return Err(format!("installer failed the damaged image check: {result:?}").into());
        }
    }
    controls(&dist).await?;
    bluetooth(&dist).await?;
    if let Some(qemu) = args.next() {
        install(&installer, &qemu).await?;
    }
    Ok(())
}

/// Limit the total size of the files in `dist`, leaving out the entries in `skip`.
fn check_size(dist: &Path, skip: &[&str], max: u64) -> Result {
    let mut total = 0;
    let mut paths = vec![dist.to_path_buf()];
    while let Some(path) = paths.pop() {
        if skip.iter().any(|name| path == dist.join(name)) {
            continue;
        }
        if path.is_dir() {
            for entry in fs::read_dir(path)? {
                paths.push(entry?.path());
            }
            continue;
        }
        let bytes = fs::metadata(&path)?.len();
        println!("{bytes:>8} {}", path.strip_prefix(dist)?.display());
        total += bytes;
    }
    println!("{total:>8} total without {skip:?}, {max} allowed");
    if total > max {
        return Err(format!("{} is over its size limit", dist.display()).into());
    }
    Ok(())
}

async fn controls(dist: &Path) -> Result {
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(dist.join("manifest.json"))?)?;
    if manifest["name"].as_str().is_none_or(str::is_empty) {
        return Err("manifest.json needs a nonempty name".into());
    }
    if fs::metadata(dist.join("icon.svg"))?.len() == 0 {
        return Err("empty icon.svg".into());
    }
    // This runs after the listener in controls.js. An error in there is in the browser log.
    let script = concat!(
        include_str!("controls.js"),
        r#"window.addEventListener("TrunkApplicationStarted", () =>
            fetch("/result", { method: "POST", body: document.body.dataset.smoke ?? "failed" }));"#
    );
    let result = run_page(dist, script, Router::new(), Duration::from_secs(60)).await;
    match result?.as_deref() {
        Some("passed") => Ok(()),
        other => Err(format!("the bulb controls: {}", other.unwrap_or_default()).into()),
    }
}

struct FakeBulb {
    bulb: VirtualBulb,
    diagnostics: Option<Vec<u8>>,
}

type Bulb = State<Arc<Mutex<FakeBulb>>>;

/// Control a bulb over Web Bluetooth. The page gets a fake radio that passes every read and
/// write to a simulated bulb here, which answers with the code the firmware uses.
async fn bluetooth(dist: &Path) -> Result {
    async fn read(
        State(bulb): Bulb,
        extract::Path(name): extract::Path<String>,
    ) -> std::result::Result<Vec<u8>, StatusCode> {
        let state = bulb.lock().unwrap();
        if name == "diagnostics" {
            return state.diagnostics.clone().ok_or(StatusCode::NOT_FOUND);
        }
        let mut packet = vec![0; MAX_PACKET_LEN];
        let len = match name.as_str() {
            "state" => state.bulb.read_state_gatt(&mut packet),
            "telemetry" => state.bulb.read_telemetry_gatt(&mut packet),
            "frame" => state.bulb.read_frame_gatt(&mut packet),
            _ => return Err(StatusCode::NOT_FOUND),
        };
        packet.truncate(len.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?);
        Ok(packet)
    }
    async fn write(State(bulb): Bulb, packet: Bytes) -> StatusCode {
        match bulb.lock().unwrap().bulb.handle_gatt_write(&packet) {
            Ok(_) => StatusCode::OK,
            Err(_) => StatusCode::BAD_REQUEST,
        }
    }
    async fn console(State(bulb): Bulb, line: String) -> std::result::Result<String, String> {
        let reply = execute_text_on_sim(&mut bulb.lock().unwrap().bulb, &line)?;
        serde_json::to_string(&reply).map_err(|err| err.to_string())
    }
    async fn lose_clock(State(bulb): Bulb) {
        bulb.lock().unwrap().bulb.clock_synced = false;
    }
    async fn set_diagnostics(State(bulb): Bulb, packet: Bytes) {
        bulb.lock().unwrap().diagnostics = if packet.is_empty() {
            None
        } else {
            Some(packet.to_vec())
        };
    }
    let routes = Router::new()
        .route("/lose-clock", post(lose_clock))
        .route("/diagnostics", post(set_diagnostics))
        .route("/gatt/command", post(write))
        .route("/gatt/{name}", get(read))
        .route("/console", post(console))
        .with_state(Arc::new(Mutex::new(FakeBulb {
            bulb: VirtualBulb::new("Mantel"),
            diagnostics: None,
        })));
    let uuids = serde_json::json!({
        "service": SERVICE_UUID,
        "command": CHAR_COMMAND_UUID,
        "state": CHAR_STATE_UUID,
        "telemetry": CHAR_TELEMETRY_UUID,
        "frame": CHAR_FRAME_UUID,
        "diagnostics": CHAR_DIAGNOSTICS_UUID,
    });
    let script = format!("const GATT = {uuids};{}", include_str!("bluetooth.js"));
    let result = run_page(dist, &script, routes, Duration::from_secs(60)).await;
    match result?.as_deref() {
        Some("passed") => Ok(()),
        other => Err(format!("Web Bluetooth: {}", other.unwrap_or_default()).into()),
    }
}

/// Install the bundled firmware through the page onto an emulated ESP32-C3 running its real ROM.
async fn install(dist: &Path, qemu: &OsStr) -> Result {
    // Offsets from partitions.csv.
    const NVS: usize = 0x9000;
    const BUILD_ID: usize = APP + 0xb0;
    const BOOT_SELECTION: std::ops::Range<usize> = 0x3d0000..0x3d2000;
    const FLASH_SIZE: usize = 4 << 20;
    const OLD: u8 = 0x5a;

    let dir = tempfile::tempdir()?;
    let flash = dir.path().join("flash.bin");
    fs::write(&flash, vec![OLD; FLASH_SIZE])?;
    // Reserve a port for the emulated chip's serial connection.
    let serial = TcpListener::bind("127.0.0.1:0").await?.local_addr()?;
    let mut chip = Command::new(qemu)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .args(["-nographic", "-monitor", "none", "-M", "esp32c3"])
        .args([
            "-global",
            "driver=esp32c3.gpio,property=strap_mode,value=0x02",
        ])
        .arg("-drive")
        .arg(format!("file={},if=mtd,format=raw", flash.display()))
        .arg("-chardev")
        .arg(format!(
            "socket,id=usb,host=127.0.0.1,port={},server=on,wait=off,websocket=on",
            serial.port()
        ))
        .args(["-serial", "chardev:usb"])
        .spawn()?;
    timeout(Duration::from_secs(10), async {
        while tokio::net::TcpStream::connect(serial).await.is_err() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;

    let script = format!(
        "const SERIAL_URL = \"ws://{serial}\";{}",
        include_str!("install.js")
    );
    let result = run_page(dist, &script, Router::new(), Duration::from_secs(180)).await;
    chip.kill().await?;
    let result = result?.unwrap_or_default();
    let Some(shown) = result.strip_prefix("installed ") else {
        return Err(format!("the installer failed: {result}").into());
    };

    let image = fs::read(dist.join("firmware.bin"))?;
    let build: String = image[BUILD_ID..BUILD_ID + 6]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if !shown.starts_with(&format!("Build {build}.")) {
        return Err(format!("the page offers build {build} but shows {shown:?}").into());
    }
    let written = fs::read(&flash)?;
    if written[..NVS] != image[..NVS] || written[APP..image.len()] != image[APP..] {
        return Err("the flash does not match firmware.bin".into());
    }
    if written[BOOT_SELECTION].iter().any(|&byte| byte != 0xff) {
        return Err("the bulb would still start an earlier Bluetooth update".into());
    }
    // The settings and the owner come after the boot selection.
    if [&written[NVS..APP], &written[BOOT_SELECTION.end..]]
        .concat()
        .iter()
        .any(|&byte| byte != OLD)
    {
        return Err("the installer overwrote saved data".into());
    }
    Ok(())
}

/// Load a bundle with a test script and wait for the script to post its result.
async fn run_page(
    dist: &Path,
    script: &str,
    routes: Router,
    limit: Duration,
) -> Result<Option<String>> {
    let (send, mut result) = mpsc::unbounded_channel::<String>();
    let results = post(move |body: String| async move { drop(send.send(body)) });
    let url = serve(dist, script, routes.route("/result", results)).await?;
    let profile = tempfile::tempdir()?;
    let mut browser = Command::new(env::var_os("CHROME").unwrap_or_else(|| "google-chrome".into()))
        .kill_on_drop(true)
        .stdout(Stdio::null())
        .arg(format!("--user-data-dir={}", profile.path().display()))
        .args([
            "--headless",
            "--enable-logging=stderr",
            "--use-mock-keychain",
            "--window-size=1280,860",
            "--remote-debugging-port=0",
            &url,
        ])
        .spawn()?;
    let outcome: std::result::Result<Result<Option<String>>, _> = timeout(limit, async {
        tokio::select! {
            msg = result.recv() => Ok(msg),
            status = browser.wait() => Err(format!(
                "browser exited before reporting a result: {}",
                status?
            ).into()),
        }
    })
    .await;
    let _ = browser.kill().await;
    outcome?
}

/// Serve a bundle with a test script added to its page. Leave the bundle itself untouched.
async fn serve(dist: &Path, script: &str, routes: Router) -> Result<String> {
    let index = dist.join("index.html");
    // The script registers before Trunk's deferred module runs.
    let mut page =
        fs::read_to_string(&index).map_err(|err| format!("{}: {err}", index.display()))?;
    // The updater allows only same-origin external scripts.
    page.push_str(r#"<script src="/smoke.js"></script>"#);
    let script = script.to_owned();
    let routes = routes.route(
        "/smoke.js",
        get(move || async move {
            (
                [(axum::http::header::CONTENT_TYPE, "text/javascript")],
                script,
            )
        }),
    );
    let app = routes
        .route("/", get(move || async move { Html(page) }))
        .fallback_service(ServeDir::new(dist));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok(url)
}
