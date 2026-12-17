//! Workspace-scoped adapter for Resonate's v0.9.8 envelope API.

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use hmac::{Hmac, Mac};
use reqwest::Method;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;
use url::Url;
use uuid::Uuid;
use z8run_core::egress::EgressClient;
use z8run_core::resonate::{ResonateGateway, ResonateInvokeRequest, ResonateInvokeResult};
use z8run_storage::credential_vault::CredentialVault;
use z8run_storage::repository::{FlowRepository, ResonatePromiseBinding};

const PROTOCOL_VERSION: &str = "2026-04-01";
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_TIMEOUT_MS: u64 = 300_000;

#[derive(Clone)]
pub struct ApiResonateGateway {
    storage: Arc<dyn FlowRepository>,
    vault: Arc<dyn CredentialVault>,
    client: Arc<EgressClient>,
}

impl ApiResonateGateway {
    pub fn new(storage: Arc<dyn FlowRepository>, vault: Arc<dyn CredentialVault>) -> Self {
        let policy = z8run_core::egress::client_no_redirects()
            .policy()
            .clone()
            .with_max_response_bytes(MAX_RESPONSE_BYTES);
        Self::with_client(
            storage,
            vault,
            Arc::new(EgressClient::new_no_redirects(policy)),
        )
    }

    /// Supplies an already policy-configured client; useful for isolated adapter tests.
    pub fn with_client(
        storage: Arc<dyn FlowRepository>,
        vault: Arc<dyn CredentialVault>,
        client: Arc<EgressClient>,
    ) -> Self {
        Self {
            storage,
            vault,
            client,
        }
    }

    pub async fn register_child_for_flow(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        parent_promise_id: &str,
        child_promise_id: &str,
    ) -> Result<(), String> {
        let parent = self
            .storage
            .get_resonate_promise_in_workspace(workspace_id, parent_promise_id)
            .await
            .map_err(|_| "Resonate parent promise is unavailable".to_string())?
            .ok_or_else(|| "Resonate parent promise is unavailable".to_string())?;
        if parent.flow_id != flow_id {
            return Err("Resonate parent promise is unavailable".into());
        }
        self.register_child_from_parent(parent, child_promise_id)
            .await
    }

    pub async fn resolve_callback(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        promise_id: &str,
        state: &str,
        value: Value,
    ) -> Result<String, String> {
        let binding = self
            .storage
            .get_resonate_promise_in_workspace(workspace_id, promise_id)
            .await
            .map_err(|_| "Resonate approval promise is unavailable".to_string())?
            .ok_or_else(|| "Resonate approval promise is unavailable".to_string())?;
        if binding.flow_id != flow_id || binding.parent_promise_id.is_none() {
            return Err("Resonate approval promise is unavailable".into());
        }
        self.resolve_binding(binding, promise_id, state, value)
            .await
    }

    async fn register_child_from_parent(
        &self,
        parent: ResonatePromiseBinding,
        child_promise_id: &str,
    ) -> Result<(), String> {
        validate_child_id(parent.workspace_id, parent.flow_id, child_promise_id)?;
        let child = ResonatePromiseBinding {
            workspace_id: parent.workspace_id,
            promise_id: child_promise_id.to_string(),
            server_url: parent.server_url,
            vault_key: parent.vault_key,
            flow_id: parent.flow_id,
            parent_promise_id: Some(parent.promise_id),
            function: None,
            group: None,
            request_hash: None,
            settlement_state: None,
            settlement_hash: None,
        };
        self.storage
            .bind_resonate_promise(child)
            .await
            .map(|_| ())
            .map_err(|_| "Resonate approval promise conflicts with an existing binding".into())
    }

    async fn resolve_binding(
        &self,
        binding: ResonatePromiseBinding,
        promise_id: &str,
        state: &str,
        value: Value,
    ) -> Result<String, String> {
        if !matches!(state, "resolved" | "rejected") {
            return Err("Resonate resolution state must be resolved or rejected".into());
        }
        let value_bytes = serde_json::to_vec(&value)
            .map_err(|_| "Resonate resolution value is invalid".to_string())?;
        if value_bytes.len() > MAX_REQUEST_BYTES {
            return Err("Resonate resolution value exceeds the size limit".into());
        }
        let settlement_hash = hex_digest(&[state.as_bytes(), b"\n", &value_bytes].concat());
        self.storage
            .reserve_resonate_settlement(binding.workspace_id, promise_id, state, &settlement_hash)
            .await
            .map_err(|_| {
                "Resonate promise is unavailable or has a conflicting settlement".to_string()
            })?;

        let token = self
            .vault
            .retrieve_in_workspace(binding.workspace_id, &binding.vault_key)
            .await
            .map_err(|_| "Resonate credential is unavailable".to_string())?;
        let data = json!({
            "id": promise_id,
            "state": state,
            "value": { "data": BASE64.encode(&value_bytes) },
        });
        let timeout = Duration::from_secs(10);
        let settle = self
            .send_envelope(
                &binding.server_url,
                &token,
                "promise.settle",
                &data,
                timeout,
            )
            .await;
        let record = match settle {
            Ok(response) if response.status == 200 && response.http_status.is_success() => {
                response.promise()
            }
            Ok(response) if is_ambiguous_status(response.status, response.http_status) => {
                self.get_promise(&binding, &token, promise_id, timeout)
                    .await
            }
            Err(_) => {
                self.get_promise(&binding, &token, promise_id, timeout)
                    .await
            }
            _ => return Err("Resonate promise settlement failed".into()),
        }?;
        if !promise_matches_settlement(&record, promise_id, state, &value) {
            return Err("Resonate promise is not settled with the requested value".into());
        }
        Ok(state.to_string())
    }

    async fn get_promise(
        &self,
        binding: &ResonatePromiseBinding,
        token: &str,
        promise_id: &str,
        timeout: Duration,
    ) -> Result<Value, String> {
        let data = json!({ "id": promise_id });
        let response = self
            .send_envelope(&binding.server_url, token, "promise.get", &data, timeout)
            .await?;
        if response.status != 200 || !response.http_status.is_success() {
            return Err("Resonate promise reconciliation failed".into());
        }
        response.promise()
    }

    async fn send_envelope(
        &self,
        server_url: &str,
        token: &str,
        kind: &str,
        data: &Value,
        timeout: Duration,
    ) -> Result<EnvelopeResponse, String> {
        let url = resonate_endpoint(server_url)?;
        let corr_id = Uuid::now_v7().to_string();
        let envelope = json!({
            "kind": kind,
            "head": { "corrId": corr_id, "version": PROTOCOL_VERSION },
            "data": data,
        });
        let request_body = serde_json::to_vec(&envelope)
            .map_err(|_| "Resonate request could not be encoded".to_string())?;
        if request_body.len() > MAX_REQUEST_BYTES {
            return Err("Resonate request exceeds the size limit".into());
        }
        let response = self
            .client
            .request(Method::POST, url)
            .map_err(|_| "Resonate endpoint is blocked by outbound network policy".to_string())?
            .bearer_auth(token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .timeout(timeout)
            .body(request_body)
            .send()
            .await
            .map_err(|_| "Resonate request failed".to_string())?;
        let http_status = response.status();
        if response
            .content_length()
            .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
        {
            return Err("Resonate response exceeds the size limit".into());
        }
        let bytes = self.client.read_bytes(response).await.map_err(|_| {
            "Resonate response exceeds the size limit or could not be read".to_string()
        })?;
        if bytes.len() > MAX_RESPONSE_BYTES {
            return Err("Resonate response exceeds the size limit".into());
        }
        let body: Value = serde_json::from_slice(&bytes)
            .map_err(|_| "Resonate response is not valid protocol JSON".to_string())?;
        if body["kind"].as_str() != Some(kind)
            || body["head"]["corrId"].as_str() != Some(corr_id.as_str())
        {
            return Err("Resonate response envelope does not match the request".into());
        }
        let status = body["head"]["status"]
            .as_u64()
            .and_then(|value| u16::try_from(value).ok())
            .ok_or_else(|| "Resonate response status is invalid".to_string())?;
        Ok(EnvelopeResponse {
            status,
            http_status,
            body,
        })
    }
}

#[async_trait::async_trait]
impl ResonateGateway for ApiResonateGateway {
    async fn invoke(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        trace_id: Uuid,
        node_id: Uuid,
        request: ResonateInvokeRequest,
    ) -> Result<ResonateInvokeResult, String> {
        if self
            .storage
            .get_flow_workspace(flow_id)
            .await
            .map_err(|_| "Resonate flow is unavailable".to_string())?
            != workspace_id
        {
            return Err("Resonate flow is unavailable".into());
        }
        if request.timeout_ms == 0 || request.timeout_ms > MAX_TIMEOUT_MS {
            return Err("Resonate timeoutMs is outside the supported range".into());
        }
        let server_url = normalize_server_url(&request.server_url)?;
        let vault_key = request
            .bearer_token_ref
            .strip_prefix("vault:")
            .filter(|key| {
                !key.is_empty() && !key.starts_with(crate::integrations::INTEGRATION_VAULT_PREFIX)
            })
            .ok_or_else(|| {
                "Resonate bearerToken must be a workspace vault reference".to_string()
            })?;
        if request.function.trim().is_empty()
            || request.function.len() > 255
            || !valid_group(&request.group)
        {
            return Err("Resonate function or group is invalid".into());
        }
        let param = json!({ "func": request.function, "args": request.args });
        let param_bytes = serde_json::to_vec(&param)
            .map_err(|_| "Resonate parameters could not be encoded".to_string())?;
        if param_bytes.len() > MAX_REQUEST_BYTES {
            return Err("Resonate parameters exceed the size limit".into());
        }
        let timeout_hash = json!({
            "func": param["func"],
            "args": param["args"],
            "group": request.group,
            "timeoutMs": request.timeout_ms,
        });
        let request_hash = hex_digest(
            &serde_json::to_vec(&timeout_hash)
                .map_err(|_| "Resonate parameters could not be encoded".to_string())?,
        );
        let promise_id = format!("z8/{workspace_id}/{flow_id}/{trace_id}/{node_id}");
        let binding = ResonatePromiseBinding {
            workspace_id,
            promise_id: promise_id.clone(),
            server_url,
            vault_key: vault_key.to_string(),
            flow_id,
            parent_promise_id: None,
            function: Some(request.function),
            group: Some(request.group.clone()),
            request_hash: Some(request_hash),
            settlement_state: None,
            settlement_hash: None,
        };
        self.storage
            .bind_resonate_promise(binding.clone())
            .await
            .map_err(|_| "Resonate promise conflicts with an existing binding".to_string())?;

        let token = self
            .vault
            .retrieve_in_workspace(workspace_id, &binding.vault_key)
            .await
            .map_err(|_| "Resonate credential is unavailable".to_string())?;
        let target = format!("poll://any@{}", request.group);
        let timeout_at = chrono::Utc::now()
            .timestamp_millis()
            .saturating_add(request.timeout_ms as i64);
        let create_data = json!({
            "id": promise_id,
            "timeoutAt": timeout_at,
            "param": { "data": BASE64.encode(&param_bytes) },
            "tags": { "resonate:target": target },
        });
        let timeout = Duration::from_millis(request.timeout_ms);
        let response = self
            .send_envelope(
                &binding.server_url,
                &token,
                "promise.create",
                &create_data,
                timeout,
            )
            .await;
        let record = match response {
            Ok(response) if response.status == 200 && response.http_status.is_success() => {
                response.promise()
            }
            Ok(response) if is_ambiguous_status(response.status, response.http_status) => {
                self.get_promise(&binding, &token, &promise_id, timeout)
                    .await
            }
            Err(_) => {
                self.get_promise(&binding, &token, &promise_id, timeout)
                    .await
            }
            _ => return Err("Resonate promise creation failed".into()),
        }?;
        if !promise_matches_request(&record, &promise_id, &param, &target) {
            return Err("Resonate promise ID is already bound to different parameters".into());
        }
        let state = record["state"]
            .as_str()
            .filter(|state| {
                matches!(
                    *state,
                    "pending" | "resolved" | "rejected" | "rejected_canceled" | "rejected_timedout"
                )
            })
            .ok_or_else(|| "Resonate response promise state is invalid".to_string())?;
        Ok(ResonateInvokeResult {
            promise_id,
            state: state.to_string(),
        })
    }

    async fn register_child(
        &self,
        workspace_id: Uuid,
        parent_promise_id: &str,
        child_promise_id: &str,
    ) -> Result<(), String> {
        let parent = self
            .storage
            .get_resonate_promise_in_workspace(workspace_id, parent_promise_id)
            .await
            .map_err(|_| "Resonate parent promise is unavailable".to_string())?
            .ok_or_else(|| "Resonate parent promise is unavailable".to_string())?;
        self.register_child_from_parent(parent, child_promise_id)
            .await
    }

    async fn resolve(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        promise_id: &str,
        state: &str,
        value: Value,
    ) -> Result<String, String> {
        let binding = self
            .storage
            .get_resonate_promise_in_workspace(workspace_id, promise_id)
            .await
            .map_err(|_| "Resonate promise is unavailable".to_string())?
            .ok_or_else(|| "Resonate promise is unavailable".to_string())?;
        if binding.flow_id != flow_id || binding.parent_promise_id.is_none() {
            return Err("Resonate promise is unavailable".into());
        }
        self.resolve_binding(binding, promise_id, state, value)
            .await
    }
}

struct EnvelopeResponse {
    status: u16,
    http_status: reqwest::StatusCode,
    body: Value,
}

impl EnvelopeResponse {
    fn promise(&self) -> Result<Value, String> {
        self.body["data"]["promise"]
            .as_object()
            .map(|_| self.body["data"]["promise"].clone())
            .ok_or_else(|| "Resonate response is missing the promise record".into())
    }
}

fn is_ambiguous_status(status: u16, http_status: reqwest::StatusCode) -> bool {
    status == 409 || http_status == reqwest::StatusCode::CONFLICT || http_status.is_server_error()
}

fn promise_matches_request(record: &Value, id: &str, param: &Value, target: &str) -> bool {
    if record["id"].as_str() != Some(id)
        || record["tags"]["resonate:target"].as_str() != Some(target)
    {
        return false;
    }
    let Some(encoded) = record["param"]["data"].as_str() else {
        return false;
    };
    BASE64
        .decode(encoded)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|existing| existing == *param)
}

fn promise_matches_settlement(record: &Value, id: &str, state: &str, value: &Value) -> bool {
    if record["id"].as_str() != Some(id) || record["state"].as_str() != Some(state) {
        return false;
    }
    let Some(encoded) = record["value"]["data"].as_str() else {
        return value.is_null();
    };
    BASE64
        .decode(encoded)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|existing| existing == *value)
}

fn normalize_server_url(raw: &str) -> Result<String, String> {
    let mut url = Url::parse(raw)
        .map_err(|_| "Resonate serverUrl must be an absolute HTTP(S) origin".to_string())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
    {
        return Err("Resonate serverUrl must be an absolute HTTP(S) origin".into());
    }
    url.set_path("/");
    Ok(url.to_string())
}

fn resonate_endpoint(server_url: &str) -> Result<String, String> {
    let mut url =
        Url::parse(server_url).map_err(|_| "Resonate serverUrl is invalid".to_string())?;
    if !matches!(url.scheme(), "http" | "https") || !matches!(url.path(), "" | "/") {
        return Err("Resonate serverUrl is invalid".into());
    }
    url.set_path("/");
    Ok(url.to_string())
}

fn valid_group(group: &str) -> bool {
    !group.is_empty()
        && group.len() <= 128
        && group
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn validate_child_id(workspace_id: Uuid, flow_id: Uuid, child: &str) -> Result<(), String> {
    let prefix = format!("z8/{workspace_id}/{flow_id}/");
    let suffix = child.strip_prefix(&prefix).unwrap_or("");
    if suffix.is_empty()
        || suffix.len() > 256
        || !suffix
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err("Resonate approval promise ID is outside the parent flow namespace".into());
    }
    Ok(())
}

fn hex_digest(bytes: &[u8]) -> String {
    use std::fmt::Write;
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut output, byte| {
            let _ = write!(output, "{byte:02x}");
            output
        })
}

/// Replay-protected HMAC verifier for Resonate callback webhooks.
pub fn verify_replay_hmac(
    secret: &str,
    timestamp: &str,
    nonce: &str,
    signature: &str,
    body: &[u8],
    now: chrono::DateTime<chrono::Utc>,
) -> Result<chrono::DateTime<chrono::Utc>, ReplayAuthError> {
    if secret.is_empty() {
        return Err(ReplayAuthError::Misconfigured);
    }
    let timestamp_seconds = timestamp
        .parse::<i64>()
        .ok()
        .filter(|seconds| seconds.to_string() == timestamp)
        .ok_or(ReplayAuthError::Unauthorized)?;
    if now.timestamp().abs_diff(timestamp_seconds) > 300 {
        return Err(ReplayAuthError::Unauthorized);
    }
    if !(16..=128).contains(&nonce.len())
        || !nonce
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(ReplayAuthError::Unauthorized);
    }
    let provided = hex::decode(signature).map_err(|_| ReplayAuthError::Unauthorized)?;
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
        .map_err(|_| ReplayAuthError::Misconfigured)?;
    mac.update(timestamp.as_bytes());
    mac.update(b"\n");
    mac.update(nonce.as_bytes());
    mac.update(b"\n");
    mac.update(body);
    mac.verify_slice(&provided)
        .map_err(|_| ReplayAuthError::Unauthorized)?;
    Ok(now + chrono::Duration::seconds(300))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayAuthError {
    Unauthorized,
    Misconfigured,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signature(secret: &str, timestamp: &str, nonce: &str, body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(timestamp.as_bytes());
        mac.update(b"\n");
        mac.update(nonce.as_bytes());
        mac.update(b"\n");
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }

    #[test]
    fn replay_hmac_requires_fresh_timestamp_and_exact_raw_body() {
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let timestamp = now.timestamp().to_string();
        let nonce = "nonce-1234567890ab";
        let body = br#"{"action":"register"}"#;
        let valid_signature = signature("callback-secret", &timestamp, nonce, body);

        assert!(verify_replay_hmac(
            "callback-secret",
            &timestamp,
            nonce,
            &valid_signature,
            body,
            now
        )
        .is_ok());
        assert_eq!(
            verify_replay_hmac(
                "callback-secret",
                &timestamp,
                nonce,
                &valid_signature,
                br#"{"action":"resolve"}"#,
                now,
            ),
            Err(ReplayAuthError::Unauthorized)
        );
        assert_eq!(
            verify_replay_hmac(
                "callback-secret",
                &(now.timestamp() - 301).to_string(),
                nonce,
                &signature(
                    "callback-secret",
                    &(now.timestamp() - 301).to_string(),
                    nonce,
                    body,
                ),
                body,
                now,
            ),
            Err(ReplayAuthError::Unauthorized)
        );
        assert_eq!(
            verify_replay_hmac(
                "callback-secret",
                &i64::MIN.to_string(),
                nonce,
                "00",
                body,
                now,
            ),
            Err(ReplayAuthError::Unauthorized)
        );
    }
}
