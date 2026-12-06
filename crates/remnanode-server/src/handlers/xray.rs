use axum::{extract::State, response::Json, body::Bytes};
use crate::state::AppState;

/// Normalize an xray version string to a plain semver like "26.3.27",
/// matching upstream's `semver.valid(semver.coerce(...))` behaviour.
fn normalize_xray_version(raw: &str) -> Option<String> {
    // Strip optional leading 'v'/'V' and take the first dotted numeric sequence.
    let stripped = raw.trim_start_matches(['v', 'V']);
    let mut result = String::new();
    let mut prev_was_digit = false;
    for ch in stripped.chars() {
        if ch.is_ascii_digit() {
            result.push(ch);
            prev_was_digit = true;
        } else if ch == '.' && prev_was_digit {
            result.push(ch);
            prev_was_digit = false;
        } else if !result.is_empty() {
            break;
        }
    }

    if result.is_empty() || result.ends_with('.') {
        None
    } else {
        Some(result)
    }
}

fn xray_version(env: &remnanode_config::EnvConfig) -> Option<String> {
    normalize_xray_version(&env.xray_core_version)
}

/// If `panel_config` has a Hysteria inbound, make sure a Let's Encrypt cert
/// is on disk for it before xray starts. A failure here is logged and
/// swallowed rather than aborting the start — xray will simply fail to bind
/// the Hysteria inbound and the panel/logs will surface that, same as any
/// other misconfiguration.
async fn ensure_hysteria_cert(env: &remnanode_config::EnvConfig, panel_config: &serde_json::Value) {
    let Some(domain) = remnanode_config::acme::find_hysteria_domain(panel_config) else {
        return;
    };

    let Some(cf_token) = env.cf_token.as_deref() else {
        tracing::warn!(
            "Panel config has a Hysteria inbound for {domain} but CF_TOKEN is not set; \
             its TLS certificate cannot be issued"
        );
        return;
    };

    if let Err(e) = remnanode_config::acme::ensure_cert(&domain, cf_token).await {
        tracing::error!("Failed to ensure Hysteria certificate for {domain}: {e}");
    }
}

fn parse_body(body: &Bytes) -> serde_json::Value {
    if body.is_empty() {
        return serde_json::json!({});
    }

    // Try raw JSON first
    if let Ok(v) = serde_json::from_slice(body) {
        return v;
    }

    // Try zstd decompression (panel sends compressed bodies)
    if body.len() >= 4 && body[0..4] == [0x28, 0xb5, 0x2f, 0xfd] {
        if let Ok(decompressed) = zstd::decode_all(&body[..]) {
            if let Ok(v) = serde_json::from_slice(&decompressed) {
                return v;
            }
        }
    }

    // Fallback: look for JSON in raw bytes
    let s = String::from_utf8_lossy(body);
    if let Some(pos) = s.find('{') {
        if let Ok(v) = serde_json::from_str(&s[pos..]) {
            return v;
        }
    }
    serde_json::json!({})
}

/// `(enabled, includeRuleTags, rulePosition)` from a torrent-blocker state
/// object as produced by `TorrentBlockerState::xray_state`.
fn torrent_args(v: &serde_json::Value) -> (bool, std::collections::HashSet<String>, u32) {
    let enabled = v.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
    let tags = v
        .get("includeRuleTags")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let position = v.get("rulePosition").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    (enabled, tags, position)
}

/// Pre-start plugin: remove stale unix sockets listed in the plugin config.
/// Patterns support a trailing-segment `*` / `?` wildcard (e.g. `/tmp/*.sock`).
async fn run_pre_start(state: &AppState) {
    let files = {
        let plugins = state.plugins.read().await;
        let ps = &plugins.pre_start;
        if !ps.enabled || !ps.cleanup_sockets || ps.cleanup_socket_files.is_empty() {
            return;
        }
        ps.cleanup_socket_files.clone()
    };

    let mut removed = 0usize;
    for pattern in &files {
        for path in expand_socket_pattern(pattern) {
            use std::os::unix::fs::FileTypeExt;
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_type().is_socket() => match std::fs::remove_file(&path) {
                    Ok(()) => {
                        tracing::info!("[PRE-START] Cleanup Sockets: removed stale socket \"{}\"", path.display());
                        removed += 1;
                    }
                    Err(e) => tracing::warn!("[PRE-START] Cleanup Sockets: failed to remove \"{}\": {e}", path.display()),
                },
                _ => {}
            }
        }
    }
    tracing::info!("[PRE-START] Cleanup Sockets: {removed} stale socket(s) removed.");
}

fn expand_socket_pattern(pattern: &str) -> Vec<std::path::PathBuf> {
    let path = std::path::Path::new(pattern);
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return vec![path.to_path_buf()];
    };
    if !name.contains(['*', '?']) {
        return vec![path.to_path_buf()];
    }
    let dir = path.parent().unwrap_or(std::path::Path::new("."));
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_str().is_some_and(|n| wildcard_match(name, n)))
        .map(|e| e.path())
        .take(256)
        .collect()
}

fn wildcard_match(pattern: &str, name: &str) -> bool {
    let (p, n): (Vec<char>, Vec<char>) = (pattern.chars().collect(), name.chars().collect());
    let (mut pi, mut ni, mut star, mut mark) = (0, 0, None, 0);
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if let Some(sp) = star {
            pi = sp + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

/// Post-start plugin: fire-and-forget `service.core_started` webhook.
async fn run_post_start(state: &AppState, metadata: Option<serde_json::Value>) {
    let url = {
        let plugins = state.plugins.read().await;
        if !plugins.post_start.enabled {
            return;
        }
        match plugins.post_start.webhook_url.clone() {
            Some(u) => u,
            None => return,
        }
    };
    let payload = serde_json::json!({
        "scope": "service",
        "event": "service.core_started",
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "metadata": metadata.unwrap_or_else(|| serde_json::json!({})),
    });
    crate::webhook::send(url, payload, "[POST-START]");
}

fn start_response(state: &AppState, is_started: bool, error: Option<String>) -> Json<serde_json::Value> {
    let system = crate::system_stats::collect_system_snapshot();
    Json(serde_json::json!({
        "response": {
            "isStarted": is_started,
            "version": if is_started { xray_version(&state.env) } else { None },
            "error": error,
            "nodeInformation": {
                "version": env!("CARGO_PKG_VERSION")
            },
            "system": system
        }
    }))
}

pub async fn start(
    State(state): State<AppState>,
    body: Bytes,
) -> Json<serde_json::Value> {
    tracing::info!("POST /node/xray/start body_len={}", body.len());
    let body = parse_body(&body);

    let xray_config = body.get("xrayConfig")
        .cloned()
        .unwrap_or(serde_json::json!({}));

    // Upstream takes torrent-blocker settings from the synced plugin state,
    // not from the start request body.
    let torrent_state = state.plugins.read().await.torrent_blocker.xray_state();
    let (is_torrent_blocker_enabled, torrent_include_tags, torrent_rule_position) =
        torrent_args(&torrent_state);

    let metadata = body.pointer("/internals/metadata").cloned();

    let force_restart = body.get("internals")
        .and_then(|v| v.get("forceRestart"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    tracing::info!("Xray start: torrent_blocker={is_torrent_blocker_enabled}, force_restart={force_restart}");

    ensure_hysteria_cert(&state.env, &xray_config).await;

    let mtls = state.mtls_certs.clone();
    let full_config = remnanode_config::xray_config::generate_api_config(
        &xray_config,
        state.env.xtls_api_port,
        state.env.xray_proxy_port,
        state.env.node_port,
        &mtls,
        is_torrent_blocker_enabled,
        &torrent_include_tags,
        torrent_rule_position,
        &state.internal.socket_path,
        &state.internal.token,
    );

    tracing::info!("Panel xrayConfig: {}", serde_json::to_string(&xray_config).unwrap_or_default());

    let hashes = body.get("internals")
        .and_then(|v| v.get("hashes"))
        .cloned()
        .unwrap_or(serde_json::json!({}));

    // Decide whether a full restart is required. If xray is already online and
    // the configuration hashes have not changed, we can skip the restart to avoid
    // dropping active connections.
    let should_restart = {
        let mut xray = state.xray.write().await;

        if force_restart {
            tracing::warn!("Force restart requested");
            true
        } else if state.env.disable_hashed_set_check {
            true
        } else if xray.process.is_none() || xray.stats_client.is_none() {
            tracing::info!("Xray is not online - restart required");
            true
        } else {
            // Check gRPC health and compare hashes.
            let grpc_healthy = match xray.stats_client.as_mut() {
                Some(client) => client.get_sys_stats().await.is_ok(),
                None => false,
            };

            if !grpc_healthy {
                tracing::warn!("Xray Core health check failed, restarting...");
                true
            } else {
                xray.is_need_restart_core(&hashes)
            }
        }
    };

    if !should_restart {
        tracing::info!("Xray Core configuration is up-to-date - no restart required");
        return start_response(&state, true, None);
    }

    // Persist panel state so we can recover after a Pterodactyl restart.
    let persisted = remnanode_config::persistence::PersistedNodeState {
        panel_config: xray_config.clone(),
        torrent_blocker_state: torrent_state.clone(),
        hashes: hashes.clone(),
        saved_at: chrono::Utc::now().to_rfc3339(),
    };
    if let Err(e) = persisted.save().await {
        tracing::error!("Failed to persist node state: {e}");
    }

    {
        let mut xray = state.xray.write().await;
        xray.extract_users_from_config(&hashes, &full_config);
        xray.config = Some(full_config);
    }

    run_pre_start(&state).await;

    if let Err(e) = remnanode_xray::XrayState::start_and_connect(
        state.xray.clone(),
        &state.internal.socket_path,
        &state.internal.token,
        state.env.xtls_api_port,
        state.mtls_certs.clone(),
    ).await {
        tracing::error!("Xray failed to start: {e}");
        return start_response(&state, false, Some(e));
    }

    tracing::info!("Xray started successfully");

    run_post_start(&state, metadata).await;

    start_response(&state, true, None)
}

pub async fn stop(State(state): State<AppState>) -> Json<serde_json::Value> {
    tracing::info!("GET /node/xray/stop");

    // Clear persisted state to match upstream behaviour: a manual stop means
    // the node should not auto-start xray on next boot.
    if let Err(e) = remnanode_config::persistence::PersistedNodeState::clear().await {
        tracing::warn!("Failed to clear persisted state: {e}");
    }

    let mut xray = state.xray.write().await;
    xray.stop_xray().await;
    xray.config = None;
    xray.xtls_config_inbounds.clear();
    xray.inbound_users.clear();
    xray.empty_config_hash = None;
    xray.inbound_hashes.clear();

    Json(serde_json::json!({"response": {"isStopped": true}}))
}

/// Attempt to start xray from a previously persisted panel config.
/// Called once at startup so the node is self-healing across Pterodactyl restarts.
pub async fn auto_start_from_persistence(state: AppState) -> Result<(), String> {
    let persisted = match remnanode_config::persistence::PersistedNodeState::load().await {
        Ok(Some(s)) => s,
        Ok(None) => {
            tracing::info!("No persisted node state found; waiting for panel to start xray");
            return Ok(());
        }
        Err(e) => {
            tracing::warn!("Failed to load persisted state: {e}");
            return Err(e);
        }
    };

    tracing::info!("Auto-starting xray from persisted state (saved at {})", persisted.saved_at);

    ensure_hysteria_cert(&state.env, &persisted.panel_config).await;

    // Before the panel's first plugin sync (i.e. right after boot) fall back to
    // the persisted torrent-blocker settings; afterwards the live plugin state wins.
    let torrent_state = {
        let plugins = state.plugins.read().await;
        if plugins.config_hash.is_some() {
            plugins.torrent_blocker.xray_state()
        } else {
            persisted.torrent_blocker_state.clone()
        }
    };
    let (is_torrent_blocker_enabled, torrent_include_tags, torrent_rule_position) =
        torrent_args(&torrent_state);

    let full_config = remnanode_config::xray_config::generate_api_config(
        &persisted.panel_config,
        state.env.xtls_api_port,
        state.env.xray_proxy_port,
        state.env.node_port,
        &state.mtls_certs,
        is_torrent_blocker_enabled,
        &torrent_include_tags,
        torrent_rule_position,
        &state.internal.socket_path,
        &state.internal.token,
    );

    if torrent_state != persisted.torrent_blocker_state {
        let updated = remnanode_config::persistence::PersistedNodeState {
            torrent_blocker_state: torrent_state,
            saved_at: chrono::Utc::now().to_rfc3339(),
            ..persisted.clone()
        };
        if let Err(e) = updated.save().await {
            tracing::warn!("Failed to persist node state: {e}");
        }
    }

    {
        let mut xray = state.xray.write().await;
        xray.extract_users_from_config(&persisted.hashes, &full_config);
        xray.config = Some(full_config);
    }

    run_pre_start(&state).await;

    remnanode_xray::XrayState::start_and_connect(
        state.xray.clone(),
        &state.internal.socket_path,
        &state.internal.token,
        state.env.xtls_api_port,
        state.mtls_certs.clone(),
    ).await?;

    run_post_start(&state, None).await;
    Ok(())
}

/// Daily background check for Hysteria certificate renewal. acme.sh itself
/// decides whether a given cert is actually due (~30 days before the
/// ~90-day Let's Encrypt expiry) — this just calls it once a day and, if the
/// certificate file was actually rewritten, restarts xray so it picks up the
/// new file (xray does not hot-reload TLS certificates from disk).
pub fn spawn_hysteria_cert_renewal(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(24 * 3600));
        interval.tick().await; // first tick fires immediately; skip it

        loop {
            interval.tick().await;

            let Some(cf_token) = state.env.cf_token.clone() else {
                continue;
            };

            let persisted = match remnanode_config::persistence::PersistedNodeState::load().await {
                Ok(Some(s)) => s,
                Ok(None) => continue,
                Err(e) => {
                    tracing::warn!("Cert renewal: failed to load persisted state: {e}");
                    continue;
                }
            };

            if remnanode_config::acme::find_hysteria_domain(&persisted.panel_config).is_none() {
                continue;
            }

            match remnanode_config::acme::renew_if_due(&cf_token).await {
                Ok(true) => {
                    tracing::info!("Hysteria certificate renewed; restarting xray to pick it up");
                    if let Err(e) = auto_start_from_persistence(state.clone()).await {
                        tracing::error!("Failed to restart xray after cert renewal: {e}");
                    }
                }
                Ok(false) => {}
                Err(e) => tracing::warn!("Hysteria certificate renewal check failed: {e}"),
            }
        }
    })
}

pub async fn healthcheck(State(state): State<AppState>) -> Json<serde_json::Value> {
    let xray = state.xray.read().await;

    let xray_running = xray.process.as_ref()
        .and_then(|c| c.id())
        .is_some();

    let grpc_ok = xray.stats_client.is_some();

    tracing::debug!("Healthcheck: xray_running={xray_running}, grpc_ok={grpc_ok}");

    Json(serde_json::json!({
        "response": {
            "isAlive": true,
            "xrayInternalStatusCached": grpc_ok,
            "xrayVersion": xray_version(&state.env),
            "nodeVersion": env!("CARGO_PKG_VERSION")
        }
    }))
}
