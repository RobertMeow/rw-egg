use axum::{extract::{State, Query}, response::Json};
use serde::Deserialize;
use crate::state::AppState;

#[derive(Deserialize)]
pub struct TokenQuery {
    token: String,
}

pub async fn get_config(
    State(state): State<AppState>,
    Query(query): Query<TokenQuery>,
) -> Json<serde_json::Value> {
    if query.token != state.internal.token {
        return Json(serde_json::json!({"error": "invalid token"}));
    }

    let xray = state.xray.read().await;
    match &xray.config {
        Some(config) => Json(config.clone()),
        None => Json(serde_json::json!({})),
    }
}

pub async fn webhook(
    State(state): State<AppState>,
    Json(body): Json<serde_json::Value>,
) -> &'static str {
    // Process xray webhook (torrent detection, etc.)
    tracing::debug!("Received webhook: {:?}", body);

    let protocol = body.get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if protocol == "bittorrent" {
        let source = body.get("source")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");

        tracing::info!("Torrent detected from {source}");

        let report = remnanode_plugins::TorrentBlockerReport {
            ip: source.to_string(),
            blocked_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
            rule_tag: None,
        };

        let mut plugins = state.plugins.write().await;
        if let Some(url) = plugins.torrent_blocker.webhook_url.clone() {
            if let Ok(body) = serde_json::to_value(&report) {
                crate::webhook::send(url, body, "[TORRENT-BLOCKER]");
            }
        }
        plugins.torrent_blocker.reports.push(report);
    }

    "ok"
}
