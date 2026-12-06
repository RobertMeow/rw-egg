use std::collections::HashSet;

#[derive(Debug, Default)]
pub struct PluginState {
    pub torrent_blocker: TorrentBlockerState,
    pub pre_start: PreStartState,
    pub post_start: PostStartState,
    pub config_hash: Option<String>,
    pub blocked_ips: HashSet<String>,
}

#[derive(Debug, Default)]
pub struct TorrentBlockerState {
    pub enabled: bool,
    pub include_rule_tags: HashSet<String>,
    /// `rulePlacement`: index among the panel's routing rules where the
    /// torrent rule is injected (0 = right after the API rule).
    pub rule_position: u32,
    /// Optional extra webhook that receives every torrent report.
    pub webhook_url: Option<String>,
    pub reports: Vec<TorrentBlockerReport>,
}

/// Pre-start plugin: removes stale unix sockets before xray (re)starts.
#[derive(Debug, Default)]
pub struct PreStartState {
    pub enabled: bool,
    pub cleanup_sockets: bool,
    pub cleanup_socket_files: Vec<String>,
}

/// Post-start plugin: fires a `service.core_started` webhook after xray starts.
#[derive(Debug, Default)]
pub struct PostStartState {
    pub enabled: bool,
    pub webhook_url: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TorrentBlockerReport {
    pub ip: String,
    pub blocked_at: i64,
    pub rule_tag: Option<String>,
}

fn str_list(v: Option<&serde_json::Value>) -> Vec<String> {
    v.and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

fn bool_at(v: &serde_json::Value, key: &str) -> bool {
    v.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}

impl TorrentBlockerState {
    /// Settings that affect the generated xray config (also what gets persisted).
    pub fn xray_state(&self) -> serde_json::Value {
        let mut tags: Vec<_> = self.include_rule_tags.iter().cloned().collect();
        tags.sort();
        serde_json::json!({
            "enabled": self.enabled,
            "includeRuleTags": tags,
            "rulePosition": self.rule_position,
        })
    }
}

impl PluginState {
    pub fn sync(&mut self, config: &serde_json::Value) {
        self.reset();

        if let Some(tb) = config.get("torrentBlocker") {
            let tbs = &mut self.torrent_blocker;
            tbs.enabled = bool_at(tb, "enabled");
            tbs.include_rule_tags = str_list(tb.get("includeRuleTags")).into_iter().collect();
            tbs.rule_position = tb.get("rulePlacement").and_then(|v| v.as_f64()).unwrap_or(0.0) as u32;
            tbs.webhook_url = tb.get("webhookUrl").and_then(|v| v.as_str()).map(String::from);
        }

        if let Some(ps) = config.get("preStart").filter(|v| bool_at(v, "enabled")) {
            self.pre_start.enabled = true;
            if let Some(cs) = ps.get("cleanupSockets") {
                self.pre_start.cleanup_sockets = bool_at(cs, "enabled");
                self.pre_start.cleanup_socket_files = str_list(cs.get("files"));
            }
        }

        if let Some(ps) = config.get("postStart").filter(|v| bool_at(v, "enabled")) {
            self.post_start.enabled = true;
            self.post_start.webhook_url = ps
                .get("webhook")
                .filter(|w| bool_at(w, "enabled"))
                .and_then(|w| w.get("url"))
                .and_then(|v| v.as_str())
                .map(String::from);
        }
    }

    pub fn reset(&mut self) {
        let reports = std::mem::take(&mut self.torrent_blocker.reports);
        self.torrent_blocker = TorrentBlockerState { reports, ..Default::default() };
        self.pre_start = PreStartState::default();
        self.post_start = PostStartState::default();
    }

    pub fn collect_torrent_reports(&mut self) -> Vec<TorrentBlockerReport> {
        std::mem::take(&mut self.torrent_blocker.reports)
    }
}
