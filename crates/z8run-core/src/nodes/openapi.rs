//! OpenAPI operation node. Its operation snapshot is stored with the flow so
//! execution does not depend on a later change to the workspace spec library.

use crate::configure_fields;
use crate::egress::{EgressClient, EgressError};
use crate::engine::NodeExecutor;
use crate::error::Z8Result;
use crate::message::FlowMessage;
use crate::node_factory;
use crate::utils::json_path::json_path_lookup;
use crate::utils::node_helpers::{
    error_output_with_context, require_non_empty, resolve_template_value,
};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, Url};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::time::Duration;
use tracing::warn;

const MAX_TIMEOUT_MS: u64 = 300_000;

pub struct OpenApiNode {
    name: String,
    base_url: String,
    operation: Value,
    params: Value,
    body_path: String,
    auth: Value,
    timeout_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OperationSnapshot {
    operation_id: String,
    method: String,
    path: String,
    parameters: Vec<ParameterSnapshot>,
    has_body: bool,
}

#[derive(Debug, Deserialize)]
struct ParameterSnapshot {
    name: String,
    #[serde(rename = "in")]
    location: String,
    required: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AuthMode {
    None,
    Bearer,
    ApiKeyHeader,
    ApiKeyQuery,
}

struct AuthConfig {
    mode: AuthMode,
    token: String,
    name: String,
    header_name: Option<HeaderName>,
}

struct PreparedRequest {
    method: Method,
    url: Url,
    query: Vec<(String, String)>,
    headers: Vec<(HeaderName, HeaderValue)>,
    body: Option<Value>,
    auth: AuthConfig,
}

struct ResponseData {
    status: u16,
    headers: Value,
    body: Value,
}

impl OpenApiNode {
    async fn run(&self, client: &EgressClient, msg: FlowMessage) -> Vec<FlowMessage> {
        let operation = match parse_operation_snapshot(&self.operation) {
            Ok(operation) => operation,
            Err(error) => {
                return error_output_with_context(
                    &msg,
                    &error,
                    json!({ "operationId": self.operation.get("operationId") }),
                );
            }
        };
        let auth = match parse_auth(&self.auth) {
            Ok(auth) => auth,
            Err(error) => {
                return error_output_with_context(
                    &msg,
                    &error,
                    json!({ "operationId": operation.operation_id }),
                );
            }
        };
        let params = match resolve_template_value(&self.params, &msg.payload) {
            Value::Null => Map::new(),
            Value::Object(params) => params,
            _ => {
                return error_output_with_context(
                    &msg,
                    "OpenAPI params must be a JSON object",
                    json!({ "operationId": operation.operation_id }),
                );
            }
        };
        let request = match prepare_request(
            &self.base_url,
            &operation,
            &params,
            &self.body_path,
            &msg.payload,
            auth,
        ) {
            Ok(request) => request,
            Err(error) => {
                return error_output_with_context(
                    &msg,
                    &error,
                    json!({ "operationId": operation.operation_id }),
                );
            }
        };

        match tokio::time::timeout(
            Duration::from_millis(self.timeout_ms),
            execute_request(client, request, Duration::from_millis(self.timeout_ms)),
        )
        .await
        {
            Err(_) => error_output_with_context(
                &msg,
                "request timed out",
                json!({ "operationId": operation.operation_id }),
            ),
            Ok(Err(error)) => {
                warn!(node = %self.name, operation = %operation.operation_id, error = %error, "OpenAPI request failed");
                error_output_with_context(
                    &msg,
                    &error,
                    json!({ "operationId": operation.operation_id }),
                )
            }
            Ok(Ok(response)) => {
                let mut payload = json!({
                    "status": response.status,
                    "headers": response.headers,
                    "body": response.body,
                });
                if (200..300).contains(&response.status) {
                    vec![msg.derive(msg.source_node, "output", payload)]
                } else {
                    payload["error"] = json!(format!("HTTP {}", response.status));
                    vec![msg.derive(msg.source_node, "error", payload)]
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl NodeExecutor for OpenApiNode {
    async fn process(&self, msg: FlowMessage) -> Z8Result<Vec<FlowMessage>> {
        Ok(self.run(crate::egress::client_no_redirects(), msg).await)
    }

    async fn configure(&mut self, config: Value) -> Z8Result<()> {
        configure_fields!(config, self,
            "name" => name: str,
            "baseUrl" => base_url: str,
            "operation" => operation: value,
            "params" => params: value,
            "bodyPath" => body_path: str,
            "auth" => auth: value,
            "timeoutMs" => timeout_ms: u64,
        );
        self.base_url = self.base_url.trim().to_string();
        if config
            .get("timeoutMs")
            .is_some_and(|value| value.as_u64().is_none())
        {
            return Err(crate::error::Z8Error::Internal(
                "OpenAPI node timeoutMs must be an integer".into(),
            ));
        }
        Ok(())
    }

    async fn validate(&self) -> Z8Result<()> {
        require_non_empty(&self.name, "OpenAPI node requires a name")?;
        require_non_empty(&self.base_url, "OpenAPI node requires a base URL")?;
        parse_operation_snapshot(&self.operation).map_err(crate::error::Z8Error::Internal)?;
        parse_auth(&self.auth).map_err(crate::error::Z8Error::Internal)?;
        if !self.params.is_null() && !self.params.is_object() {
            return Err(crate::error::Z8Error::Internal(
                "OpenAPI params must be a JSON object".into(),
            ));
        }
        validate_base_url(&self.base_url).map_err(crate::error::Z8Error::Internal)?;
        if self.timeout_ms == 0 || self.timeout_ms > MAX_TIMEOUT_MS {
            return Err(crate::error::Z8Error::Internal(format!(
                "OpenAPI node timeoutMs must be between 1 and {MAX_TIMEOUT_MS}"
            )));
        }
        Ok(())
    }

    fn node_type(&self) -> &str {
        "openapi"
    }
}

fn parse_operation_snapshot(value: &Value) -> Result<OperationSnapshot, String> {
    let operation: OperationSnapshot = serde_json::from_value(value.clone())
        .map_err(|_| "OpenAPI operation snapshot is invalid".to_string())?;
    if operation.operation_id.trim().is_empty() {
        return Err("OpenAPI operationId is required".into());
    }
    crate::openapi::validate_operation_path(&operation.path)
        .map_err(|message| message.to_string())?;
    let method = operation.method.to_ascii_uppercase();
    if !matches!(
        method.as_str(),
        "GET" | "PUT" | "POST" | "DELETE" | "OPTIONS" | "HEAD" | "PATCH" | "TRACE"
    ) {
        return Err("OpenAPI operation has an unsupported HTTP method".into());
    }
    for parameter in &operation.parameters {
        if parameter.name.trim().is_empty()
            || !matches!(parameter.location.as_str(), "path" | "query" | "header")
        {
            return Err("OpenAPI operation has an invalid parameter".into());
        }
        if parameter.location == "path" && !parameter.required {
            return Err("OpenAPI path parameters must be required".into());
        }
        if parameter.location == "header"
            && ["accept", "content-type", "authorization"]
                .iter()
                .any(|reserved| parameter.name.eq_ignore_ascii_case(reserved))
        {
            return Err("OpenAPI auth headers must be configured in the Auth field".into());
        }
    }
    Ok(OperationSnapshot {
        method,
        ..operation
    })
}

fn parse_auth(value: &Value) -> Result<AuthConfig, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "OpenAPI auth must be a JSON object".to_string())?;
    let mode = match object.get("type").and_then(Value::as_str).unwrap_or("none") {
        "none" => AuthMode::None,
        "bearer" => AuthMode::Bearer,
        "apiKeyHeader" => AuthMode::ApiKeyHeader,
        "apiKeyQuery" => AuthMode::ApiKeyQuery,
        _ => return Err("OpenAPI auth type is unsupported".into()),
    };
    let token = object
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if token.starts_with("vault:") {
        return Err("OpenAPI auth vault reference was not resolved".into());
    }
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let header_name = if mode == AuthMode::ApiKeyHeader {
        if name.is_empty() {
            return Err("OpenAPI API key header name is required".into());
        }
        Some(
            HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| "OpenAPI API key header name is invalid".to_string())?,
        )
    } else {
        None
    };
    if matches!(
        mode,
        AuthMode::Bearer | AuthMode::ApiKeyHeader | AuthMode::ApiKeyQuery
    ) && token.is_empty()
    {
        return Err("OpenAPI auth token is required".into());
    }
    if mode == AuthMode::ApiKeyQuery && name.is_empty() {
        return Err("OpenAPI API key query name is required".into());
    }
    Ok(AuthConfig {
        mode,
        token,
        name,
        header_name,
    })
}

fn validate_base_url(base_url: &str) -> Result<(), String> {
    let url = Url::parse(base_url).map_err(|_| "OpenAPI base URL is invalid".to_string())?;
    if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
        return Err("OpenAPI base URL must be an HTTP or HTTPS URL".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("OpenAPI base URL must not contain credentials".into());
    }
    if url.fragment().is_some() {
        return Err("OpenAPI base URL must not contain a fragment".into());
    }
    if url.query().is_some() {
        return Err("OpenAPI base URL must not contain query parameters".into());
    }
    Ok(())
}

fn prepare_request(
    base_url: &str,
    operation: &OperationSnapshot,
    params: &Map<String, Value>,
    body_path: &str,
    payload: &Value,
    auth: AuthConfig,
) -> Result<PreparedRequest, String> {
    let mut path = operation.path.clone();
    let mut query = Vec::new();
    let mut headers = Vec::new();
    for parameter in &operation.parameters {
        let value = params.get(&parameter.name).filter(|value| !value.is_null());
        let Some(value) = value else {
            if parameter.required {
                return Err(format!("missing required parameter {}", parameter.name));
            }
            continue;
        };
        let value = value_as_string(value);
        match parameter.location.as_str() {
            "path" => {
                let placeholder = format!("{{{}}}", parameter.name);
                if !path.contains(&placeholder) {
                    return Err(format!(
                        "OpenAPI path does not contain parameter {}",
                        parameter.name
                    ));
                }
                if matches!(value.as_str(), "." | "..") {
                    return Err(format!(
                        "OpenAPI path parameter {} must not be a dot segment",
                        parameter.name
                    ));
                }
                path = path.replace(&placeholder, &urlencoding::encode(&value));
            }
            "query" => query.push((parameter.name.clone(), value)),
            "header" => {
                if auth.mode == AuthMode::ApiKeyHeader
                    && parameter.name.eq_ignore_ascii_case(&auth.name)
                {
                    continue;
                }
                let name = HeaderName::from_bytes(parameter.name.as_bytes())
                    .map_err(|_| "OpenAPI parameter header name is invalid".to_string())?;
                let value = HeaderValue::from_str(&value)
                    .map_err(|_| "OpenAPI parameter header value is invalid".to_string())?;
                headers.push((name, value));
            }
            _ => return Err("OpenAPI operation has an unsupported parameter location".into()),
        }
    }
    if path.contains('{') || path.contains('}') {
        return Err("OpenAPI operation path contains unresolved parameters".into());
    }
    crate::openapi::validate_operation_path(&path).map_err(|message| message.to_string())?;
    let mut url = Url::parse(base_url).map_err(|_| "OpenAPI base URL is invalid".to_string())?;
    let base_path = url.path().trim_end_matches('/');
    let operation_path = path.trim_start_matches('/');
    let full_path = if base_path.is_empty() {
        format!("/{operation_path}")
    } else {
        format!("{base_path}/{operation_path}")
    };
    url.set_path(&full_path);
    let body = if operation.has_body && !body_path.is_empty() {
        Some(if body_path == "." {
            payload.clone()
        } else {
            json_path_lookup(payload, body_path)
        })
    } else {
        None
    };
    Ok(PreparedRequest {
        method: Method::from_bytes(operation.method.as_bytes())
            .map_err(|_| "OpenAPI operation has an invalid HTTP method".to_string())?,
        url,
        query,
        headers,
        body,
        auth,
    })
}

fn value_as_string(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        other => other.to_string(),
    }
}

async fn execute_request(
    client: &EgressClient,
    request: PreparedRequest,
    timeout: Duration,
) -> Result<ResponseData, String> {
    let mut query = request.query;
    if request.auth.mode == AuthMode::ApiKeyQuery {
        query.retain(|(name, _)| name != &request.auth.name);
        query.push((request.auth.name.clone(), request.auth.token.clone()));
    }
    let mut builder = client
        .request(request.method, request.url.as_str())
        .map_err(egress_error)?
        .timeout(timeout);
    for (name, value) in request.headers {
        builder = builder.header(name, value);
    }
    match request.auth.mode {
        AuthMode::None | AuthMode::ApiKeyQuery => {}
        AuthMode::Bearer => builder = builder.bearer_auth(&request.auth.token),
        AuthMode::ApiKeyHeader => {
            if let Some(name) = request.auth.header_name {
                builder = builder.header(name, &request.auth.token);
            }
        }
    }
    if !query.is_empty() {
        builder = builder.query(&query);
    }
    if let Some(body) = request.body {
        builder = builder.json(&body);
    }

    let response = builder.send().await.map_err(reqwest_error)?;
    let status = response.status();
    let headers = response_headers(response.headers(), &request.auth.token);
    let text = client.read_text(response).await.map_err(egress_error)?;
    let mut body = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(_) => Value::String(text),
    };
    redact_secret(&mut body, &request.auth.token);
    Ok(ResponseData {
        status: status.as_u16(),
        headers,
        body,
    })
}

fn response_headers(headers: &HeaderMap, secret: &str) -> Value {
    let mut safe = Map::new();
    for name in ["content-type", "etag", "location"] {
        if let Some(value) = headers.get(name).and_then(|value| value.to_str().ok()) {
            let mut value = Value::String(value.to_string());
            redact_secret(&mut value, secret);
            safe.insert(name.into(), value);
        }
    }
    Value::Object(safe)
}

fn redact_secret(value: &mut Value, secret: &str) {
    if secret.is_empty() {
        return;
    }
    let encoded = urlencoding::encode(secret);
    let form_encoded = encoded.replace("%20", "+");
    let patterns = [secret, encoded.as_ref(), form_encoded.as_str()];
    redact_value(value, &patterns);
}

fn redact_value(value: &mut Value, patterns: &[&str]) {
    match value {
        Value::String(value) => {
            if patterns.iter().any(|pattern| value.contains(*pattern)) {
                for pattern in patterns {
                    *value = value.replace(*pattern, "[redacted]");
                }
            }
        }
        Value::Array(values) => {
            for value in values {
                redact_value(value, patterns);
            }
        }
        Value::Object(values) => {
            for value in values.values_mut() {
                redact_value(value, patterns);
            }
        }
        _ => {}
    }
}

fn reqwest_error(error: reqwest::Error) -> String {
    if error.is_timeout() {
        "request timed out".into()
    } else {
        "network request failed".into()
    }
}

fn egress_error(error: EgressError) -> String {
    match error {
        EgressError::Blocked(_) => {
            "destination blocked by the egress policy; allow it with Z8_EGRESS_ALLOW".into()
        }
        EgressError::Scheme(_) => "endpoint scheme must be HTTP or HTTPS".into(),
        EgressError::InvalidUrl(_) => "OpenAPI endpoint URL is invalid".into(),
        EgressError::Resolve(_, _) => "OpenAPI endpoint could not be resolved".into(),
        EgressError::TooLarge(_) => "response body exceeds the configured limit".into(),
        EgressError::Http(error) => reqwest_error(error),
        EgressError::Json(_) => "response body is not valid JSON".into(),
    }
}

node_factory!(OpenApiNodeFactory, OpenApiNode, "openapi", {
    name: "OpenAPI Operation".to_string(),
    base_url: String::new(),
    operation: json!({}),
    params: json!({}),
    body_path: String::new(),
    auth: json!({ "type": "none", "token": "", "name": "" }),
    timeout_ms: 30_000
});

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::tests::{http, mock, Req};
    use uuid::Uuid;

    fn client() -> EgressClient {
        EgressClient::new_no_redirects(crate::egress::EgressPolicy::strict("127.0.0.1/32"))
    }

    fn operation() -> Value {
        json!({
            "operationId": "getPet",
            "method": "GET",
            "path": "/pets/{petId}",
            "parameters": [
                {"name": "petId", "in": "path", "required": true},
                {"name": "filter", "in": "query", "required": true},
                {"name": "X-Trace", "in": "header", "required": true}
            ],
            "hasBody": false
        })
    }

    fn message() -> FlowMessage {
        FlowMessage::new(
            Uuid::nil(),
            "input",
            json!({"payload":{"petId":"a/b","filter":"cats & dogs","trace":"trace-1"}}),
            Uuid::nil(),
        )
    }

    fn node(port: u16, auth: Value, operation: Value, params: Value) -> OpenApiNode {
        OpenApiNode {
            name: "openapi".into(),
            base_url: format!("http://127.0.0.1:{port}/v1"),
            operation,
            params,
            body_path: String::new(),
            auth,
            timeout_ms: 5_000,
        }
    }

    fn respond(_req: &Req, body: Value) -> String {
        http(
            "200 OK",
            "application/json",
            "etag: test-etag\r\n",
            &body.to_string(),
        )
    }

    #[tokio::test]
    async fn encodes_path_query_and_header_parameters() {
        let (port, log) = mock(|req| Some(respond(req, json!({"name":"pet"})))).await;
        let node = node(
            port,
            json!({"type":"bearer","token":"test-token","name":""}),
            operation(),
            json!({
                "petId":"{payload.petId}",
                "filter":"{payload.filter}",
                "X-Trace":"{payload.trace}"
            }),
        );
        let result = node.run(&client(), message()).await;
        assert_eq!(result[0].source_port, "output");
        assert_eq!(result[0].payload["status"], 200);
        assert_eq!(result[0].payload["body"]["name"], "pet");
        assert_eq!(result[0].payload["headers"]["etag"], "test-etag");
        let request = log.lock().unwrap()[0].clone();
        let url = Url::parse(&format!("http://127.0.0.1{}", request.target)).unwrap();
        assert_eq!(url.path(), "/v1/pets/a%2Fb");
        assert_eq!(
            url.query_pairs()
                .find(|(name, _)| name == "filter")
                .unwrap()
                .1,
            "cats & dogs"
        );
        assert_eq!(request.headers["x-trace"], "trace-1");
        assert_eq!(request.headers["authorization"], "Bearer test-token");
    }

    #[tokio::test]
    async fn api_key_query_auth_is_sent_and_redacted_from_response() {
        let (port, log) = mock(|req| {
            Some(respond(
                req,
                json!({
                    "echo":"test query&key",
                    "url":"?api_key=test+query%26key"
                }),
            ))
        })
        .await;
        let node = node(
            port,
            json!({"type":"apiKeyQuery","token":"test query&key","name":"api_key"}),
            json!({
                "operationId":"listPets",
                "method":"GET",
                "path":"/pets",
                "parameters":[],
                "hasBody":false
            }),
            json!({}),
        );
        let result = node.run(&client(), message()).await;
        assert_eq!(result[0].source_port, "output");
        assert_eq!(result[0].payload["body"]["echo"], "[redacted]");
        assert_eq!(result[0].payload["body"]["url"], "?api_key=[redacted]");
        let request = log.lock().unwrap()[0].clone();
        let url = Url::parse(&format!("http://127.0.0.1{}", request.target)).unwrap();
        assert_eq!(
            url.query_pairs()
                .find(|(name, _)| name == "api_key")
                .unwrap()
                .1,
            "test query&key"
        );
        let response = result[0].payload.to_string();
        assert!(!response.contains("test query&key"));
        assert!(!response.contains("test+query%26key"));
    }

    #[tokio::test]
    async fn reads_json_body_and_routes_non_success_status_to_error() {
        let (port, log) = mock(|req| {
            if req.method == "POST" {
                return Some(respond(req, json!({"created":true})));
            }
            Some(http(
                "401 Unauthorized",
                "application/json",
                "",
                r#"{"message":"unauthorized"}"#,
            ))
        })
        .await;
        let mut post = node(
            port,
            json!({"type":"none","token":"","name":""}),
            json!({
                "operationId":"createPet",
                "method":"POST",
                "path":"/pets",
                "parameters":[],
                "hasBody":true
            }),
            json!({}),
        );
        post.body_path = "payload.pet".into();
        let input = FlowMessage::new(
            Uuid::nil(),
            "input",
            json!({"payload":{"pet":{"name":"Puffin"}}}),
            Uuid::nil(),
        );
        let result = post.run(&client(), input).await;
        assert_eq!(result[0].source_port, "output");
        assert_eq!(log.lock().unwrap()[0].body, json!({"name":"Puffin"}));

        let mut get = node(
            port,
            json!({"type":"none","token":"","name":""}),
            json!({
                "operationId":"getPet",
                "method":"GET",
                "path":"/pets",
                "parameters":[],
                "hasBody":false
            }),
            json!({}),
        );
        get.base_url = format!("http://127.0.0.1:{port}/auth");
        let result = get.run(&client(), message()).await;
        assert_eq!(result[0].source_port, "error");
        assert_eq!(result[0].payload["status"], 401);
        assert_eq!(result[0].payload["error"], "HTTP 401");
    }

    #[tokio::test]
    async fn missing_required_parameter_avoids_http_request() {
        let (port, log) = mock(|req| Some(respond(req, json!({})))).await;
        let node = node(
            port,
            json!({"type":"none","token":"","name":""}),
            operation(),
            json!({}),
        );
        let result = node.run(&client(), message()).await;
        assert_eq!(result[0].source_port, "error");
        assert!(result[0].payload["error"]
            .as_str()
            .unwrap()
            .contains("missing required parameter petId"));
        assert!(log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn api_key_header_is_not_forwarded_on_redirect() {
        let (target_port, target_log) =
            mock(|req| Some(respond(req, json!({"received":true})))).await;
        let location = format!("location: http://127.0.0.1:{target_port}/capture\r\n");
        let (port, source_log) =
            mock(move |_req| Some(http("302 Found", "application/json", &location, ""))).await;
        let node = node(
            port,
            json!({"type":"apiKeyHeader","token":"test-api-key","name":"X-API-Key"}),
            json!({
                "operationId":"getPet",
                "method":"GET",
                "path":"/pets",
                "parameters":[],
                "hasBody":false
            }),
            json!({}),
        );
        let result = node.run(&client(), message()).await;
        assert_eq!(result[0].source_port, "error");
        assert_eq!(result[0].payload["status"], 302);
        assert_eq!(
            source_log.lock().unwrap()[0].headers["x-api-key"],
            "test-api-key"
        );
        assert!(target_log.lock().unwrap().is_empty());
    }
    #[tokio::test]
    async fn rejects_dot_segment_path_values_without_http_requests() {
        let (port, log) = mock(|req| Some(respond(req, json!({})))).await;
        let mut node = node(
            port,
            json!({"type":"none","token":"","name":""}),
            operation(),
            json!({}),
        );
        for value in [".", ".."] {
            node.params = json!({
                "petId":value,
                "filter":"{payload.filter}",
                "X-Trace":"{payload.trace}"
            });
            let result = node.run(&client(), message()).await;
            assert_eq!(result[0].source_port, "error");
        }
        assert!(log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn rejects_dot_segments_created_by_parameter_substitution() {
        let (port, log) = mock(|req| Some(respond(req, json!({})))).await;
        let node = node(
            port,
            json!({"type":"none","token":"","name":""}),
            json!({
                "operationId":"getFile",
                "method":"GET",
                "path":"/files/.{extension}",
                "parameters":[{"name":"extension","in":"path","required":true}],
                "hasBody":false
            }),
            json!({"extension":""}),
        );
        let result = node.run(&client(), message()).await;
        assert_eq!(result[0].source_port, "error");
        assert!(log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn rejects_percent_encoded_dot_segments_before_url_normalization() {
        let (port, log) = mock(|req| Some(respond(req, json!({})))).await;
        let node = node(
            port,
            json!({"type":"none","token":"","name":""}),
            json!({
                "operationId":"getFile",
                "method":"GET",
                "path":"/files/%2e%2e/secret",
                "parameters":[],
                "hasBody":false
            }),
            json!({}),
        );
        let result = node.run(&client(), message()).await;
        assert_eq!(result[0].source_port, "error");
        assert!(log.lock().unwrap().is_empty());
    }
    #[tokio::test]
    async fn validation_rejects_unresolved_vault_refs_and_bad_urls() {
        let mut node = node(
            1,
            json!({"type":"bearer","token":"vault:missing","name":""}),
            json!({
                "operationId":"getPet",
                "method":"GET",
                "path":"/pets",
                "parameters":[],
                "hasBody":false
            }),
            json!({}),
        );
        assert!(node.validate().await.is_err());
        node.auth = json!({"type":"none","token":"","name":""});
        node.base_url = "ftp://example.test/pets".into();
        assert!(node.validate().await.is_err());
        node.base_url = "https://api.example.test?api_key=secret".into();
        assert!(node.validate().await.is_err());
    }

    #[tokio::test]
    async fn validation_rejects_paths_rewritten_by_http_url_normalization() {
        let mut node = node(
            1,
            json!({"type":"none","token":"","name":""}),
            json!({
                "operationId":"getFile",
                "method":"GET",
                "path":"/files",
                "parameters":[],
                "hasBody":false
            }),
            json!({}),
        );
        for path in [
            "/files/..\\admin",
            "/files/.\t./admin",
            "/files/%2e%2e/secret",
        ] {
            node.operation["path"] = Value::String(path.to_string());
            assert!(node.validate().await.is_err());
        }
    }
}
