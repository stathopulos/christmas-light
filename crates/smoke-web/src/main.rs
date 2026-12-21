//! Validate a built bundle and load it in a real browser.
use axum::Router;
use std::{env, error::Error, fs, path::PathBuf, time::Duration};
use tokio::{net::TcpListener, time::timeout};
use tower_http::services::ServeDir;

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
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/", listener.local_addr()?);
    let app = Router::new().fallback_service(ServeDir::new(dist));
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
