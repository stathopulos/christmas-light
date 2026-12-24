//! Validate a built bundle and load it in a real browser.
use axum::{
    response::Html,
    routing::{get, post},
    Router,
};
use std::{
    env,
    error::Error,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{net::TcpListener, process::Command, sync::mpsc, time::timeout};
use tower_http::services::ServeDir;

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

/// Download limits in bytes, 5 to 7% above the sizes when they were set. Raise one when a feature
/// is worth the download.
const MAX_CONTROLLER_BYTES: u64 = 600_000;
const MAX_INSTALLER_BYTES: u64 = 370_000;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result {
    let mut args = env::args_os().skip(1);
    let dist = PathBuf::from(
        args.next()
            .ok_or("usage: smoke-web <bundle> [<esp-qemu>]")?,
    );
    let installer = dist.join("flash");
    check_size(&dist, "flash", MAX_CONTROLLER_BYTES)?;
    if installer.is_dir() {
        // The firmware benchmarks limit the size of the image.
        check_size(&installer, "firmware.bin", MAX_INSTALLER_BYTES)?;
    }
    controls(&dist).await?;
    if let Some(qemu) = args.next() {
        install(&installer, &qemu).await?;
    }
    Ok(())
}

/// Limit the total size of the files in `dist`, leaving out the entry named `skip`.
fn check_size(dist: &Path, skip: &str, max: u64) -> Result {
    let mut total = 0;
    let mut paths = vec![dist.to_path_buf()];
    while let Some(path) = paths.pop() {
        if path == dist.join(skip) {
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
    println!("{total:>8} total without {skip}, {max} allowed");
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
    // Register before Trunk's deferred module runs.
    let url = serve(dist, include_str!("controls.js"), Router::new()).await?;
    let profile = tempfile::tempdir()?;
    let mut cmd = chrome(profile.path());
    cmd.args([
        "--window-size=1280,860",
        "--virtual-time-budget=5000",
        "--dump-dom",
        &url,
    ]);
    let output = timeout(Duration::from_secs(60), cmd.output()).await??;
    let dom = String::from_utf8_lossy(&output.stdout);
    if !output.status.success()
        || !dom.contains(r#"<canvas id="bulb-canvas""#)
        || !dom.contains(r#"data-smoke="passed""#)
    {
        return Err(format!(
            "Chrome failed to exercise the bulb controls ({})\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(())
}

/// Install the bundled firmware through the page onto an emulated ESP32-C3 running its real ROM.
async fn install(dist: &Path, qemu: &OsStr) -> Result {
    // Offsets from partitions.csv.
    const NVS: usize = 0x9000;
    const APP: usize = 0x10000;
    const BUILD_ID: usize = APP + 0xb0;
    const SETTINGS: usize = 0x3f0000;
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

    let (send, mut result) = mpsc::unbounded_channel::<String>();
    let results = post(move |body: String| async move { drop(send.send(body)) });
    let script = format!(
        "const SERIAL_URL = \"ws://{serial}\";{}",
        include_str!("install.js")
    );
    let url = serve(dist, &script, Router::new().route("/result", results)).await?;
    let mut browser = chrome(dir.path())
        .args(["--remote-debugging-port=0", &url])
        .stdout(Stdio::null())
        .spawn()?;
    let result = timeout(Duration::from_secs(180), result.recv()).await;
    browser.kill().await?;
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
    if [&written[NVS..APP], &written[SETTINGS..]]
        .concat()
        .iter()
        .any(|&byte| byte != OLD)
    {
        return Err("the installer overwrote saved data".into());
    }
    Ok(())
}

/// Serve a bundle with a test script added to its page. Leave the bundle itself untouched.
async fn serve(dist: &Path, script: &str, routes: Router) -> Result<String> {
    let index = dist.join("index.html");
    let mut page =
        fs::read_to_string(&index).map_err(|err| format!("{}: {err}", index.display()))?;
    page.push_str(&format!("<script>{script}</script>"));
    let app = routes
        .route("/", get(move || async move { Html(page) }))
        .fallback_service(ServeDir::new(dist));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok(url)
}

fn chrome(profile: &Path) -> Command {
    let mut cmd = Command::new(env::var_os("CHROME").unwrap_or_else(|| "google-chrome".into()));
    cmd.kill_on_drop(true)
        .arg(format!("--user-data-dir={}", profile.display()))
        .args([
            "--headless",
            "--enable-logging=stderr",
            "--use-mock-keychain",
        ]);
    cmd
}
