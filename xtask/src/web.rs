use crate::{cargo, run, Result};
use axum::Router;
use std::{env, fs, path::Path, process::Command, time::Duration};
use tokio::{net::TcpListener, time::timeout};
use tower_http::services::ServeDir;

const WEB: &str = "crates/bulb-web";
const DIST: &str = "crates/bulb-web/dist";

pub fn build() -> Result {
    run(&mut cargo(&[
        "clippy",
        "--locked",
        "-p",
        "bulb-web",
        "--target",
        "wasm32-unknown-unknown",
        "--",
        "-D",
        "warnings",
    ]))?;
    run(Command::new("trunk")
        .current_dir(WEB)
        .args(["build", "--release", "--locked"]))?;
    run(Command::new("node")
        .current_dir(DIST)
        .args(["--check", "ble_bridge.js"]))?;
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(Path::new(DIST).join("manifest.json"))?)?;
    if manifest["name"].as_str().is_none_or(str::is_empty) {
        return Err("manifest.json needs a nonempty name".into());
    }
    if fs::metadata(Path::new(DIST).join("icon.svg"))?.len() == 0 {
        return Err("empty icon.svg".into());
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
pub async fn smoke() -> Result {
    if !Path::new(DIST).join("index.html").is_file() {
        return Err("missing release bundle, run cargo xtask web first".into());
    }
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/", listener.local_addr()?);
    let app = Router::new().fallback_service(ServeDir::new(DIST));
    tokio::spawn(async move { axum::serve(listener, app).await });

    let profile = tempfile::tempdir()?;
    let chrome = env::var_os("CHROME").unwrap_or_else(|| "google-chrome".into());
    let mut cmd = tokio::process::Command::new(chrome);
    cmd.kill_on_drop(true)
        .arg(format!("--user-data-dir={}", profile.path().display()))
        .args([
            "--headless",
            "--virtual-time-budget=5000",
            "--dump-dom",
            &url,
        ]);
    let output = timeout(Duration::from_secs(60), cmd.output()).await??;
    if !output.status.success()
        || !String::from_utf8_lossy(&output.stdout).contains(r#"<canvas id="bulb-canvas""#)
    {
        return Err(format!(
            "Chrome failed to mount the bulb canvas ({})\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(())
}
