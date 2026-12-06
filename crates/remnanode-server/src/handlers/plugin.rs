use axum::{extract::State, response::Json, body::Bytes};
use crate::state::AppState;

fn parse_body(body: &Bytes) -> serde_json::Value {
    if body.is_empty() {
        return serde_json::json!({});
    }
    if let Ok(v) = serde_json::from_slice(body) {
        return v;
    }
    // Try zstd decompression
    if body.len() >= 4 && body[0..4] == [0x28, 0xb5, 0x2f, 0xfd] {
        if let Ok(decompressed) = zstd::decode_all(&body[..]) {
            if let Ok(v) = serde_json::from_slice(&decompressed) {
                return v;
            }
        }
    }
    // Fallback
    let s = String::from_utf8_lossy(body);
    if let Some(pos) = s.find(['{', '[']) {
        if let Ok(v) = serde_json::from_str(&s[pos..]) {
            return v;
        }
    }
    serde_json::json!({})
}

pub async fn sync(
    State(state): State<AppState>,
    body: Bytes,
) -> Json<serde_json::Value> {
    let parsed = parse_body(&body);
    tracing::info!("POST /node/plugin/sync plugin={:?}", parsed.get("plugin"));

    let plugin = parsed.get("plugin");

    let (before, after) = {
        let mut plugins = state.plugins.write().await;
        let before = plugins.torrent_blocker.xray_state();

        match plugin.filter(|p| !p.is_null()) {
            None => {
                tracing::info!("Plugin sync: clearing all plugins");
                plugins.reset();
            }
            Some(plugin_obj) => {
                let config = plugin_obj.get("config").cloned().unwrap_or(serde_json::json!({}));
                let uuid = plugin_obj.get("uuid").and_then(|v| v.as_str()).unwrap_or("");
                let name = plugin_obj.get("name").and_then(|v| v.as_str()).unwrap_or("unknown");
                tracing::info!("Plugin sync: name={name}");
                plugins.sync(&config);
                tracing::info!(
                    "Plugin sync done: torrent_blocker.enabled={}, rule_position={}, pre_start={}, post_start={}",
                    plugins.torrent_blocker.enabled,
                    plugins.torrent_blocker.rule_position,
                    plugins.pre_start.enabled,
                    plugins.post_start.enabled,
                );
                plugins.config_hash = Some(uuid.to_string());
            }
        }
        (before, plugins.torrent_blocker.xray_state())
    };

    // Torrent-blocker settings are baked into the xray config; upstream stops
    // xray so the panel restarts it. We rebuild from the persisted panel config
    // directly so the change applies even without a panel round-trip.
    let xray_running = state.xray.read().await.process.is_some();
    if before != after && xray_running {
        tracing::info!("Torrent blocker settings changed; restarting xray");
        let state = state.clone();
        tokio::spawn(async move {
            if let Err(e) = crate::handlers::xray::auto_start_from_persistence(state).await {
                tracing::error!("Failed to restart xray after plugin sync: {e}");
            }
        });
    }

    Json(serde_json::json!({"response": {"accepted": true}}))
}

pub async fn torrent_blocker_collect(
    State(state): State<AppState>,
) -> Json<serde_json::Value> {
    tracing::info!("POST /node/plugin/torrent-blocker/collect");
    let mut plugins = state.plugins.write().await;
    let reports = plugins.collect_torrent_reports();
    Json(serde_json::json!({"response": {"reports": reports}}))
}

pub async fn nftables_block_ips(
    State(_state): State<AppState>,
    _body: Bytes,
) -> Json<serde_json::Value> {
    Json(serde_json::json!({"response": {"accepted": true}}))
}

pub async fn nftables_unblock_ips(
    State(_state): State<AppState>,
    _body: Bytes,
) -> Json<serde_json::Value> {
    Json(serde_json::json!({"response": {"accepted": true}}))
}

pub async fn nftables_recreate_tables(
    State(_state): State<AppState>,
) -> Json<serde_json::Value> {
    Json(serde_json::json!({"response": {"accepted": true}}))
}
