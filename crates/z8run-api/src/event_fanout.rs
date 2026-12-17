use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{broadcast, broadcast::Receiver};
use tracing::{debug, warn};
use uuid::Uuid;
use z8run_core::engine::EngineEvent;

use crate::cluster::{ClusterPayload, PgClusterCoordinator};
use crate::presence::PresenceUpdate;

const MAX_EVENT_BYTES: usize = 7_000;
const MAX_STRING_BYTES: usize = 1_024;

static URL_USERINFO: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)\b([a-z][a-z0-9+.-]*://[^\s/:@]+):[^\s/@]+@").unwrap()
});
static SECRET_QUERY_PARAM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)([?&](?:token|access_token|api_key|apikey|key|secret|password|signature|sig|auth)=)[^&\s#]*",
    )
    .unwrap()
});
static BEARER_TOKEN: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)\b(bearer\s+)[a-z0-9._~+/=-]+").unwrap());

pub(crate) fn spawn(
    mut engine_events: Receiver<EngineEvent>,
    events: broadcast::Sender<Value>,
    presence: broadcast::Sender<PresenceUpdate>,
    cluster: Option<Arc<PgClusterCoordinator>>,
    instance_id: Uuid,
) {
    let local_events = events.clone();
    let publisher = cluster.clone();
    tokio::spawn(async move {
        loop {
            match engine_events.recv().await {
                Ok(event) => {
                    let payload = crate::ws::event_to_json(&event);
                    let _ = local_events.send(payload.clone());
                    if let Some(cluster) = &publisher {
                        if let Err(error) = cluster
                            .publish_engine_event(bound_cluster_event(payload))
                            .await
                        {
                            warn!(%error, flow_id = %event.flow_id(), "Could not publish engine event to PostgreSQL");
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    warn!(
                        missed,
                        "Cluster event relay lagged; some events were not forwarded"
                    );
                }
                Err(broadcast::error::RecvError::Closed) => {
                    debug!("Engine event stream closed; cluster event relay stopping");
                    break;
                }
            }
        }
    });

    let Some(cluster) = cluster else {
        return;
    };

    let mut notifications = cluster.subscribe();
    let remote_events = events;
    let remote_presence = presence.clone();
    let listener_cluster = Arc::clone(&cluster);
    tokio::spawn(async move {
        loop {
            match notifications.recv().await {
                Ok(notification) if notification.origin == instance_id => {}
                Ok(notification) => match notification.payload {
                    ClusterPayload::EngineEvent { event } => {
                        let _ = remote_events.send(event);
                    }
                    ClusterPayload::PresenceChanged {
                        workspace_id,
                        flow_id,
                    } => match listener_cluster.list_presence(workspace_id, flow_id).await {
                        Ok(update) => {
                            let _ = remote_presence.send(update);
                        }
                        Err(error) => warn!(%error, %flow_id, "Could not refresh shared presence"),
                    },
                    ClusterPayload::PresenceResync => {
                        match listener_cluster.list_live_presence().await {
                            Ok(updates) => {
                                for update in updates {
                                    let _ = remote_presence.send(update);
                                }
                            }
                            Err(error) => warn!(%error, "Could not resynchronize shared presence"),
                        }
                    }
                },
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    warn!(missed, "PostgreSQL notification listener lagged; clients may miss transient events");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        interval.tick().await;
        loop {
            interval.tick().await;
            match cluster.prune_stale_presence().await {
                Ok(updates) => {
                    for update in updates {
                        let _ = presence.send(update.clone());
                        if let Err(error) = cluster
                            .publish_presence_changed(update.workspace_id, update.flow_id)
                            .await
                        {
                            warn!(%error, flow_id = %update.flow_id, "Could not publish expired presence cleanup");
                        }
                    }
                }
                Err(error) => warn!(%error, "Could not prune stale workspace presence"),
            }
        }
    });
}

fn bound_cluster_event(mut event: Value) -> Value {
    sanitize_value(&mut event, None);
    if serde_json::to_vec(&event).map_or(true, |json| json.len() > MAX_EVENT_BYTES) {
        let mut compact = json!({
            "type": event.get("type").cloned().unwrap_or(Value::Null),
            "flow_id": event.get("flow_id").cloned().unwrap_or(Value::Null),
            "truncated": true,
        });
        for key in ["trace_id", "node_id"] {
            if let Some(value) = event.get(key) {
                compact[key] = value.clone();
            }
        }
        compact
    } else {
        event
    }
}

fn sanitize_value(value: &mut Value, key: Option<&str>) {
    if key.is_some_and(is_sensitive_key) {
        *value = Value::String("[REDACTED]".to_string());
        return;
    }
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                sanitize_value(value, Some(key));
            }
        }
        Value::Array(values) => {
            for value in values {
                sanitize_value(value, None);
            }
        }
        Value::String(text) => {
            let redacted = URL_USERINFO.replace_all(text, "$1:***@");
            let redacted = SECRET_QUERY_PARAM.replace_all(&redacted, "$1***");
            let mut redacted = BEARER_TOKEN
                .replace_all(&redacted, "$1[REDACTED]")
                .into_owned();
            if redacted.len() > MAX_STRING_BYTES {
                let mut end = MAX_STRING_BYTES;
                while !redacted.is_char_boundary(end) {
                    end -= 1;
                }
                redacted.truncate(end);
                redacted.push('…');
            }
            *text = redacted;
        }
        _ => {}
    }
}

fn is_sensitive_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase().replace('-', "_");
    [
        "authorization",
        "cookie",
        "password",
        "secret",
        "token",
        "api_key",
        "apikey",
        "private_key",
        "signature",
        "credential",
    ]
    .iter()
    .any(|sensitive| key.contains(sensitive))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_event_redacts_credentials_and_caps_large_payloads() {
        let event = json!({
            "type": "stream_chunk",
            "flow_id": Uuid::now_v7().to_string(),
            "node_id": Uuid::now_v7().to_string(),
            "chunk": "x".repeat(12_000),
            "stream": "https://user:pass@example.test/?api_key=query-secret Bearer bearer-secret",
            "output": {"Authorization": "Bearer never-forward-this"}
        });
        let bounded = bound_cluster_event(event);
        let encoded = serde_json::to_vec(&bounded).unwrap();
        let text = String::from_utf8(encoded.clone()).unwrap();
        assert!(!text.contains("never-forward-this"));
        assert!(!text.contains("user:pass"));
        assert!(!text.contains("query-secret"));
        assert!(!text.contains("bearer-secret"));
        assert!(bounded["chunk"].as_str().unwrap().len() <= MAX_STRING_BYTES + '…'.len_utf8());
        assert!(encoded.len() <= MAX_EVENT_BYTES);
    }
}
