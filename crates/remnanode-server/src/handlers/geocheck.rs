//! `POST /node/stats/get-geocheck` (upstream `geocheck.service.ts`, node >= 3.x).
//!
//! Upstream bakes `/usr/local/bin/geocheck` into its Docker image. Here the
//! binary is downloaded on first use into `runtime/bin/`, verified against the
//! release `checksums.txt`, then run the same way upstream does.

use axum::{
    body::Bytes,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Json, Response},
};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::state::AppState;

const GEOCHECK_VERSION: &str = "0.3.0";
const GEOCHECK_RELEASE_URL: &str = "https://github.com/remnawave/geocheck/releases/download";
const GEOCHECK_BIN: &str = "/home/container/runtime/bin/geocheck";
const GEOCHECK_TIMEOUT: Duration = Duration::from_secs(45);
const ERROR_CODE: &str = "A018";

static IS_RUNNING: AtomicBool = AtomicBool::new(false);

fn fail(path: &str, message: String) -> Response {
    tracing::error!("{message}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({
            "timestamp": chrono::Utc::now().to_rfc3339(),
            "path": path,
            "message": message,
            "errorCode": ERROR_CODE,
        })),
    )
        .into_response()
}

pub async fn get_geocheck(State(_state): State<AppState>, body: Bytes) -> Response {
    const PATH: &str = "/node/stats/get-geocheck";

    let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    let ip = body.get("ip").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
    let iface = body
        .get("interface")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let bind_to = match (ip, iface) {
        (Some(ip), _) => {
            if ip.parse::<std::net::IpAddr>().is_err() {
                return fail(PATH, format!("Geocheck: \"{ip}\" is not a valid IP address."));
            }
            Some(ip.to_string())
        }
        (None, Some(iface)) => Some(iface.to_string()),
        (None, None) => None,
    };

    if IS_RUNNING.swap(true, Ordering::SeqCst) {
        return fail(PATH, "Geocheck: a run is already in progress.".to_string());
    }
    let result = run(bind_to.as_deref()).await;
    IS_RUNNING.store(false, Ordering::SeqCst);

    let target = bind_to.as_deref().unwrap_or("default route");
    match result {
        Ok(report) => Json(serde_json::json!({ "response": report })).into_response(),
        Err(e) => fail(PATH, format!("Geocheck via {target} failed: {e}")),
    }
}

async fn run(bind_to: Option<&str>) -> Result<serde_json::Value, String> {
    ensure_binary().await?;

    let mut cmd = tokio::process::Command::new(GEOCHECK_BIN);
    if let Some(b) = bind_to {
        cmd.args(["--interface", b]);
    }
    cmd.args(["--json", "--svg-base64", "--quiet"]).kill_on_drop(true);

    let started = std::time::Instant::now();
    let output = tokio::time::timeout(GEOCHECK_TIMEOUT, cmd.output())
        .await
        .map_err(|_| format!("exceeded {}ms and was killed", GEOCHECK_TIMEOUT.as_millis()))?
        .map_err(|e| e.to_string())?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("exit {}: {}", output.status, stderr.trim()));
    }

    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|e| format!("invalid JSON: {e}"))?;
    if report.pointer("/image/data").and_then(|v| v.as_str()).is_none() {
        return Err("geocheck report carries no image".to_string());
    }

    tracing::info!("Geocheck took {:?}", started.elapsed());
    Ok(report)
}

async fn ensure_binary() -> Result<(), String> {
    if tokio::fs::metadata(GEOCHECK_BIN).await.is_ok() {
        return Ok(());
    }

    let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" };
    let archive = format!("geocheck_linux_{arch}.tar.gz");
    let base = format!("{GEOCHECK_RELEASE_URL}/v{GEOCHECK_VERSION}");
    tracing::info!("Downloading geocheck v{GEOCHECK_VERSION} ({archive})");

    let client = reqwest::Client::new();
    let fetch = |url: String| {
        let client = client.clone();
        async move {
            let resp = client.get(&url).send().await.map_err(|e| format!("{url}: {e}"))?;
            if !resp.status().is_success() {
                return Err(format!("{url}: HTTP {}", resp.status()));
            }
            resp.bytes().await.map_err(|e| format!("{url}: {e}"))
        }
    };

    let tarball = fetch(format!("{base}/{archive}")).await?;
    let checksums = fetch(format!("{base}/checksums.txt")).await?;

    let expected = String::from_utf8_lossy(&checksums)
        .lines()
        .find_map(|l| l.strip_suffix(&format!("  {archive}")).map(str::to_string))
        .ok_or_else(|| format!("{archive} not listed in checksums.txt"))?;
    let actual = hex::encode(Sha256::digest(&tarball));
    if !actual.eq_ignore_ascii_case(expected.trim()) {
        return Err(format!("sha256 mismatch for {archive}"));
    }

    let bin_dir = std::path::Path::new(GEOCHECK_BIN).parent().unwrap();
    tokio::fs::create_dir_all(bin_dir).await.map_err(|e| e.to_string())?;
    let tmp = bin_dir.join(&archive);
    tokio::fs::write(&tmp, &tarball).await.map_err(|e| e.to_string())?;

    let status = tokio::process::Command::new("tar")
        .arg("-xzf")
        .arg(&tmp)
        .arg("-C")
        .arg(bin_dir)
        .arg("geocheck")
        .status()
        .await
        .map_err(|e| format!("tar: {e}"))?;
    let _ = tokio::fs::remove_file(&tmp).await;
    if !status.success() {
        return Err(format!("tar exited with {status}"));
    }

    use std::os::unix::fs::PermissionsExt;
    tokio::fs::set_permissions(GEOCHECK_BIN, std::fs::Permissions::from_mode(0o755))
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}
