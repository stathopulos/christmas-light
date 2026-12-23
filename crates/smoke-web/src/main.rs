//! Validate a built bundle and load it in a real browser.
use axum::{response::Html, routing::get, Router};
use std::{
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{net::TcpListener, time::timeout};
use tower_http::services::ServeDir;

/// The bundle was 560 kB when this limit was set. Raise it when a feature is worth the download.
const MAX_BUNDLE_BYTES: u64 = 620_000;

fn check_size(dist: &Path) -> Result<(), Box<dyn Error>> {
    let mut total = 0;
    for entry in fs::read_dir(dist)? {
        let entry = entry?;
        let bytes = entry.metadata()?.len();
        println!("{bytes:>8} {}", entry.file_name().display());
        total += bytes;
    }
    println!("{total:>8} total, {MAX_BUNDLE_BYTES} allowed");
    if total > MAX_BUNDLE_BYTES {
        return Err("the bundle is over its size limit".into());
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let dist = PathBuf::from(env::args_os().nth(1).ok_or("usage: smoke-web <bundle>")?);
    if !dist.join("index.html").is_file() {
        return Err(format!("no index.html in {}", dist.display()).into());
    }
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(dist.join("manifest.json"))?)?;
    if manifest["name"].as_str().is_none_or(str::is_empty) {
        return Err("manifest.json needs a nonempty name".into());
    }
    if fs::metadata(dist.join("icon.svg"))?.len() == 0 {
        return Err("empty icon.svg".into());
    }
    check_size(&dist)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/", listener.local_addr()?);
    let mut page = fs::read_to_string(dist.join("index.html"))?;
    // Register before Trunk's deferred module runs. Leave the release bundle untouched.
    page.push_str(concat!(
        "<script>",
        include_str!("controls.js"),
        "</script>"
    ));
    let app = Router::new()
        .route("/", get(move || async move { Html(page) }))
        .fallback_service(ServeDir::new(dist));
    tokio::spawn(async move { axum::serve(listener, app).await });

    let profile = tempfile::tempdir()?;
    let chrome = env::var_os("CHROME").unwrap_or_else(|| "google-chrome".into());
    let mut cmd = tokio::process::Command::new(chrome);
    cmd.kill_on_drop(true)
        .arg(format!("--user-data-dir={}", profile.path().display()))
        .args([
            "--headless",
            "--enable-logging=stderr",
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
