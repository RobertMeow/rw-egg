//! Fire-and-forget JSON webhooks (upstream `send-webhook.ts`).

use std::time::Duration;

const WEBHOOK_TIMEOUT: Duration = Duration::from_secs(5);

pub fn send(url: String, body: serde_json::Value, log_prefix: &'static str) {
    tokio::spawn(async move {
        let result = reqwest::Client::new()
            .post(&url)
            .timeout(WEBHOOK_TIMEOUT)
            .json(&body)
            .send()
            .await;
        match result {
            Ok(resp) if !resp.status().is_success() => {
                tracing::warn!("{log_prefix} Webhook failed: HTTP {}", resp.status())
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("{log_prefix} Webhook failed: {e}"),
        }
    });
}
