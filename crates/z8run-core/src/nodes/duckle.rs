//! Duckle pipeline runner using the documented synchronous HTTP API.

use crate::configure_fields;
use crate::egress::{EgressClient, EgressError};
use crate::engine::NodeExecutor;
use crate::error::{Z8Error, Z8Result};
use crate::message::FlowMessage;
use crate::node_factory;
use crate::utils::node_helpers::{
    error_output_with_context, require_non_empty, resolve_template_value,
};
use serde_json::{json, Value};
use std::time::Duration;
use url::Url;

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const MAX_TIMEOUT_MS: u64 = 300_000;
const RUN_PATH: &str = "/api/run";

/// Validates the flow-stored form. The API resolves this vault reference only
/// after loading the flow in its trusted workspace context.
pub fn validate_duckle_config(config: &Value) -> Result<(), String> {
    let config = config
        .as_object()
        .ok_or_else(|| "Duckle node config must be a JSON object".to_string())?;
    let server_url = config
        .get("serverUrl")
        .and_then(Value::as_str)
        .unwrap_or_default();
    validate_server_url(server_url)?;

    let bearer_token = config
        .get("bearerToken")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !bearer_token
        .strip_prefix("vault:")
        .is_some_and(|key| !key.trim().is_empty())
    {
        return Err("Duckle bearerToken must be a workspace vault reference".into());
    }

    let file = config
        .get("file")
        .and_then(Value::as_str)
        .unwrap_or_default();
    validate_pipeline_file(file)?;

    if config
        .get("params")
        .is_some_and(|params| !params.is_object())
    {
        return Err("Duckle params must be a JSON object".into());
    }
    if let Some(timeout_ms) = config.get("timeoutMs") {
        validate_timeout(
            timeout_ms
                .as_u64()
                .ok_or_else(|| "Duckle timeoutMs must be an integer".to_string())?,
        )?;
    }
    Ok(())
}

pub struct DuckleNode {
    name: String,
    server_url: String,
    bearer_token: String,
    file: String,
    params: Value,
    timeout_ms: u64,
}

#[derive(Debug)]
enum DuckleCallError {
    Timeout,
    Failure(String),
}

impl DuckleNode {
    async fn run(&self, client: &EgressClient, msg: FlowMessage) -> Vec<FlowMessage> {
        let params = match resolve_template_value(&self.params, &msg.payload) {
            Value::Object(params) => Value::Object(params),
            _ => {
                return error_output_with_context(
                    &msg,
                    "Duckle params must resolve to a JSON object",
                    json!({}),
                );
            }
        };
        let timeout = Duration::from_millis(self.timeout_ms);
        match tokio::time::timeout(timeout, self.call(client, params, timeout)).await {
            Err(_) | Ok(Err(DuckleCallError::Timeout)) => error_output_with_context(
                &msg,
                "Duckle request timed out; the remote run may still be active",
                json!({ "state": "indeterminate" }),
            ),
            Ok(Err(DuckleCallError::Failure(error))) => {
                error_output_with_context(&msg, &error, json!({}))
            }
            Ok(Ok(response)) if response["status"] == "ok" => {
                vec![msg.derive(msg.source_node, "output", response)]
            }
            Ok(Ok(response)) => {
                let status = response["status"].as_str().unwrap_or("error");
                let error = response["error"]
                    .as_str()
                    .filter(|error| !error.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| match status {
                        "cancelled" => "Duckle pipeline was cancelled".into(),
                        _ => "Duckle pipeline reported an error".into(),
                    });
                error_output_with_context(&msg, &error, response)
            }
        }
    }

    async fn call(
        &self,
        client: &EgressClient,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, DuckleCallError> {
        let url = run_url(&self.server_url).map_err(DuckleCallError::Failure)?;
        let request = json!({ "file": self.file, "params": params });
        let response = client
            .post(url.as_str())
            .map_err(|error| DuckleCallError::Failure(error.to_string()))?
            .bearer_auth(&self.bearer_token)
            .json(&request)
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| {
                if error.is_timeout() {
                    DuckleCallError::Timeout
                } else {
                    DuckleCallError::Failure(error.to_string())
                }
            })?;
        let status = response.status();
        if !status.is_success() {
            return Err(DuckleCallError::Failure(format!(
                "Duckle API returned HTTP {}",
                status.as_u16()
            )));
        }
        let response = client
            .read_json::<Value>(response)
            .await
            .map_err(|error| match error {
                EgressError::Http(error) if error.is_timeout() => DuckleCallError::Timeout,
                EgressError::TooLarge(limit) => DuckleCallError::Failure(format!(
                    "Duckle response exceeds the {limit} byte limit"
                )),
                EgressError::Json(_) => {
                    DuckleCallError::Failure("Duckle API returned invalid JSON".into())
                }
                _ => DuckleCallError::Failure("Duckle response could not be read".into()),
            })?;
        validate_run_response(&response).map_err(DuckleCallError::Failure)?;
        Ok(response)
    }
}

#[async_trait::async_trait]
impl NodeExecutor for DuckleNode {
    async fn process(&self, msg: FlowMessage) -> Z8Result<Vec<FlowMessage>> {
        Ok(self.run(crate::egress::client_no_redirects(), msg).await)
    }

    async fn configure(&mut self, config: Value) -> Z8Result<()> {
        configure_fields!(config, self,
            "name" => name: str,
            "serverUrl" => server_url: str,
            "bearerToken" => bearer_token: str,
            "file" => file: str,
            "params" => params: value,
            "timeoutMs" => timeout_ms: u64,
        );
        self.server_url = self.server_url.trim().to_string();
        self.file = self.file.trim().to_string();
        if config
            .get("timeoutMs")
            .is_some_and(|value| value.as_u64().is_none())
        {
            return Err(Z8Error::Internal(
                "Duckle node timeoutMs must be an integer".into(),
            ));
        }
        Ok(())
    }

    async fn validate(&self) -> Z8Result<()> {
        require_non_empty(&self.name, "Duckle node requires a name")?;
        validate_server_url(&self.server_url).map_err(Z8Error::Internal)?;
        if self.bearer_token.is_empty() || self.bearer_token.starts_with("vault:") {
            return Err(Z8Error::Internal(
                "Duckle bearerToken vault reference was not resolved".into(),
            ));
        }
        validate_pipeline_file(&self.file).map_err(Z8Error::Internal)?;
        if !self.params.is_object() {
            return Err(Z8Error::Internal(
                "Duckle params must be a JSON object".into(),
            ));
        }
        validate_timeout(self.timeout_ms).map_err(Z8Error::Internal)?;
        Ok(())
    }

    fn node_type(&self) -> &str {
        "duckle"
    }
}

fn validate_timeout(timeout_ms: u64) -> Result<(), String> {
    if timeout_ms == 0 || timeout_ms > MAX_TIMEOUT_MS {
        return Err(format!(
            "Duckle timeoutMs must be between 1 and {MAX_TIMEOUT_MS}"
        ));
    }
    Ok(())
}

fn validate_server_url(server_url: &str) -> Result<(), String> {
    let url = Url::parse(server_url.trim())
        .map_err(|_| "Duckle serverUrl must be an HTTP or HTTPS origin".to_string())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "Duckle serverUrl must be an HTTP or HTTPS origin without credentials, path, query, or fragment"
                .into(),
        );
    }
    Ok(())
}

fn run_url(server_url: &str) -> Result<Url, String> {
    validate_server_url(server_url)?;
    let mut url =
        Url::parse(server_url.trim()).map_err(|_| "Duckle serverUrl is invalid".to_string())?;
    url.set_path(RUN_PATH);
    Ok(url)
}

fn validate_pipeline_file(file: &str) -> Result<(), String> {
    let Some(filename) = file.trim().strip_prefix("pipelines/") else {
        return Err("Duckle file must be a path under pipelines/".into());
    };
    let Some(id) = filename.strip_suffix(".json") else {
        return Err("Duckle file must name a .json pipeline".into());
    };
    if id.is_empty()
        || id == "."
        || id == ".."
        || id.chars().any(|character| matches!(character, '/' | '\\'))
        || id.chars().any(char::is_control)
    {
        return Err("Duckle file must be a single pipeline filename without traversal".into());
    }
    Ok(())
}

fn validate_run_response(response: &Value) -> Result<&str, String> {
    let object = response
        .as_object()
        .ok_or_else(|| "Duckle API returned an invalid run response".to_string())?;
    let status = object
        .get("status")
        .and_then(Value::as_str)
        .filter(|status| matches!(*status, "ok" | "error" | "cancelled"))
        .ok_or_else(|| "Duckle API returned an invalid run status".to_string())?;
    if !object
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty())
        || !object
            .get("durationMs")
            .and_then(Value::as_f64)
            .is_some_and(|duration| duration >= 0.0)
        || !object
            .get("error")
            .is_some_and(|error| error.is_null() || error.is_string())
        || !object.get("nodes").is_some_and(Value::is_object)
        || (status == "ok" && !object["error"].is_null())
    {
        return Err("Duckle API returned an invalid run response".into());
    }
    Ok(status)
}

node_factory!(DuckleNodeFactory, DuckleNode, "duckle", {
    name: "Duckle Run".to_string(),
    server_url: String::new(),
    bearer_token: String::new(),
    file: String::new(),
    params: json!({}),
    timeout_ms: DEFAULT_TIMEOUT_MS
});

#[cfg(test)]
mod tests {
    use super::*;
    use crate::egress::EgressPolicy;
    use crate::mcp::tests::{http, mock};
    use uuid::Uuid;

    fn node(port: u16, timeout_ms: u64) -> DuckleNode {
        DuckleNode {
            name: "Duckle Run".into(),
            server_url: format!("http://127.0.0.1:{port}"),
            bearer_token: "duckle-test-token".into(),
            file: "pipelines/orders_etl.json".into(),
            params: json!({ "month": "{payload.month}", "limit": "{payload.limit}" }),
            timeout_ms,
        }
    }

    fn msg() -> FlowMessage {
        FlowMessage::new(
            Uuid::nil(),
            "input",
            json!({ "payload": { "month": "2026-01", "limit": 25 } }),
            Uuid::nil(),
        )
    }

    fn client(max_response_bytes: usize) -> EgressClient {
        EgressClient::new_no_redirects(
            EgressPolicy::strict("127.0.0.1/32").with_max_response_bytes(max_response_bytes),
        )
    }

    fn json_response(status: &str, body: Value) -> String {
        let body = body.to_string();
        http(status, "application/json", "", &body)
    }

    fn valid_response(status: &str, error: Value) -> Value {
        json!({
            "id": "orders_etl",
            "status": status,
            "durationMs": 41,
            "error": error,
            "nodes": {}
        })
    }

    #[tokio::test]
    async fn ok_response_uses_fixed_endpoint_bearer_and_templated_params() {
        let response = json_response("200 OK", valid_response("ok", Value::Null));
        let (port, log) = mock(move |_| Some(response.clone())).await;
        let output = node(port, 5000).run(&client(1024), msg()).await;

        assert_eq!(output[0].source_port, "output");
        assert_eq!(output[0].payload["status"], "ok");
        let requests = log.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].target, "/api/run");
        assert_eq!(
            requests[0].headers.get("authorization").map(String::as_str),
            Some("Bearer duckle-test-token")
        );
        assert_eq!(
            requests[0].body,
            json!({
                "file": "pipelines/orders_etl.json",
                "params": { "month": "2026-01", "limit": 25 }
            })
        );
    }

    #[tokio::test]
    async fn error_and_cancelled_statuses_use_error_port_even_on_http_200() {
        for (status, message) in [("error", "bad SQL"), ("cancelled", "stopped")] {
            let response = json_response("200 OK", valid_response(status, json!(message)));
            let (port, _) = mock(move |_| Some(response.clone())).await;
            let output = node(port, 5000).run(&client(1024), msg()).await;
            assert_eq!(output[0].source_port, "error");
            assert_eq!(output[0].payload["error"], message);
            assert_eq!(output[0].payload["status"], status);
        }
    }

    #[tokio::test]
    async fn non_success_http_status_uses_error_port() {
        let (port, log) = mock(|_| {
            Some(http(
                "401 Unauthorized",
                "application/json",
                "",
                r#"{"error":"unauthorized"}"#,
            ))
        })
        .await;
        let output = node(port, 5000).run(&client(1024), msg()).await;

        assert_eq!(output[0].source_port, "error");
        assert!(output[0].payload["error"].as_str().unwrap().contains("401"));
        assert_eq!(
            log.lock().unwrap()[0]
                .headers
                .get("authorization")
                .map(String::as_str),
            Some("Bearer duckle-test-token")
        );
    }

    #[tokio::test]
    async fn oversized_response_is_rejected_by_egress_cap() {
        let large_body = format!("{{\"padding\":\"{}\"}}", "x".repeat(128));
        let (port, _) =
            mock(move |_| Some(http("200 OK", "application/json", "", &large_body))).await;
        let output = node(port, 5000).run(&client(32), msg()).await;

        assert_eq!(output[0].source_port, "error");
        assert!(output[0].payload["error"]
            .as_str()
            .unwrap()
            .contains("32 byte limit"));
    }

    #[tokio::test]
    async fn invalid_response_body_goes_to_error_port() {
        let (port, _) =
            mock(|_| Some(http("200 OK", "application/json", "", r#"{"status":"ok"}"#))).await;
        let output = node(port, 5000).run(&client(1024), msg()).await;

        assert_eq!(output[0].source_port, "error");
        assert_eq!(
            output[0].payload["error"],
            "Duckle API returned an invalid run response"
        );
    }

    #[tokio::test]
    async fn request_timeout_is_marked_indeterminate() {
        let (port, _) = mock(|_| None).await;
        let output = node(port, 25).run(&client(1024), msg()).await;

        assert_eq!(output[0].source_port, "error");
        assert_eq!(output[0].payload["state"], "indeterminate");
    }

    #[tokio::test]
    async fn redirects_are_not_followed() {
        let (port, log) = mock(|_| {
            Some(http(
                "302 Found",
                "text/plain",
                "location: /redirected\r\n",
                "",
            ))
        })
        .await;
        let output = node(port, 5000).run(&client(1024), msg()).await;

        assert_eq!(output[0].source_port, "error");
        assert!(output[0].payload["error"].as_str().unwrap().contains("302"));
        assert_eq!(log.lock().unwrap().len(), 1);
    }

    #[test]
    fn saved_config_requires_vault_auth_and_safe_pipeline_path() {
        let valid = json!({
            "serverUrl": "https://duckle.internal",
            "bearerToken": "vault:duckle-operator",
            "file": "pipelines/orders_etl.json",
            "params": { "month": "{payload.month}" },
            "timeoutMs": 30_000
        });
        assert!(validate_duckle_config(&valid).is_ok());

        for file in [
            "/pipelines/orders.json",
            "pipelines/../orders.json",
            "pipelines\\orders.json",
            "pipelines/orders.txt",
        ] {
            let mut config = valid.clone();
            config["file"] = json!(file);
            assert!(validate_duckle_config(&config).is_err(), "accepted {file}");
        }

        for server_url in [
            "https://user:password@duckle.internal",
            "https://duckle.internal/prefix",
            "https://duckle.internal?token=secret",
            "file:///tmp/duckle",
        ] {
            let mut config = valid.clone();
            config["serverUrl"] = json!(server_url);
            assert!(
                validate_duckle_config(&config).is_err(),
                "accepted {server_url}"
            );
        }

        let mut config = valid.clone();
        config["bearerToken"] = json!("plain-token");
        assert!(validate_duckle_config(&config).is_err());
        config = valid.clone();
        config["params"] = json!([]);
        assert!(validate_duckle_config(&config).is_err());
        config = valid.clone();
        config["timeoutMs"] = json!(MAX_TIMEOUT_MS + 1);
        assert!(validate_duckle_config(&config).is_err());
    }

    #[tokio::test]
    async fn executor_rejects_unresolved_vault_reference() {
        let mut duckle = node(1, DEFAULT_TIMEOUT_MS);
        duckle.bearer_token = "vault:missing".into();
        assert!(duckle.validate().await.is_err());
    }
}
