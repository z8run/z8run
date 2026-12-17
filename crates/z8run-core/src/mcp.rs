//! Minimal MCP (Model Context Protocol) client over Streamable HTTP.
//!
//! Spec: <https://modelcontextprotocol.io/specification/2025-11-25/basic/transports>.
//! Every call opens a short-lived session (`initialize`, `notifications/initialized`,
//! the operation, best-effort `DELETE`) through the supplied [`EgressClient`], so
//! the egress policy always applies. Errors never carry the bearer token or the
//! request URL.

use crate::egress::{EgressClient, EgressError};
use reqwest::{Method, Response};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::time::{timeout_at, Instant};

/// Latest protocol version this client requests.
const REQUESTED_VERSION: &str = "2025-11-25";
/// Versions accepted from the server.
const SUPPORTED_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];
/// `tools/list` pages followed before giving up (never truncate silently).
const MAX_PAGES: usize = 10;
const MAX_TOOL_LIST_BYTES: usize = 1024 * 1024;
const MAX_TOOL_COUNT: usize = 1000;
const MAX_INIT_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_RPC_MESSAGE_CHARS: usize = 512;
const CLEANUP_CAP: Duration = Duration::from_secs(5);

/// An MCP server endpoint plus per-operation limits.
pub struct McpTarget {
    pub url: String,
    pub bearer_token: Option<String>,
    /// Bounds the whole operation and every HTTP request in it.
    pub timeout: Duration,
}

#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("request failed: {0}")]
    Egress(String),
    #[error("MCP server returned HTTP {0}")]
    Http(u16),
    #[error("MCP protocol error: {0}")]
    Protocol(String),
    #[error("MCP server error {code}: {message}")]
    Rpc { code: i64, message: String },
    #[error("MCP session expired")]
    SessionExpired,
    #[error("MCP request timed out")]
    Timeout,
}

fn egress_err(e: EgressError) -> McpError {
    match e {
        EgressError::Http(e) => reqwest_err(e),
        EgressError::Blocked(_) => McpError::Egress(
            "destination blocked by the egress policy; allow it with Z8_EGRESS_ALLOW".into(),
        ),
        EgressError::Scheme(_) => McpError::Egress("URL scheme is not allowed".into()),
        EgressError::InvalidUrl(_) => McpError::Egress("invalid MCP endpoint URL".into()),
        EgressError::Resolve(_, _) => McpError::Egress("MCP endpoint could not be resolved".into()),
        EgressError::TooLarge(limit) => {
            McpError::Egress(format!("response body exceeds {limit} byte limit"))
        }
        EgressError::Json(_) => McpError::Protocol("MCP response is not valid JSON".into()),
    }
}

fn reqwest_err(e: reqwest::Error) -> McpError {
    if e.is_timeout() {
        McpError::Timeout
    } else {
        // Resolver errors can contain internal hostnames and IPs.
        McpError::Egress("network request failed".into())
    }
}

/// Lists tools over at most 10 pages, capped at 1000 tools and 1 MiB of response data.
pub async fn list_tools(client: &EgressClient, target: &McpTarget) -> Result<Vec<Value>, McpError> {
    match run(client, target, &Op::List).await? {
        Value::Array(tools) => Ok(tools),
        _ => unreachable!("Op::List yields an array"),
    }
}

/// Calls a tool and returns the raw `CallToolResult`.
pub async fn call_tool(
    client: &EgressClient,
    target: &McpTarget,
    name: &str,
    arguments: Value,
) -> Result<Value, McpError> {
    run(client, target, &Op::Call { name, arguments }).await
}

enum Op<'a> {
    List,
    Call { name: &'a str, arguments: Value },
}

#[derive(Default)]
struct Session {
    id: Option<String>,
    version: Option<&'static str>,
    next_id: u64,
}

/// Removes the configured bearer token from remote tool data before it leaves the client.
fn redact_secret(value: &mut Value, secret: &str) {
    if secret.is_empty() {
        return;
    }
    match value {
        Value::String(text) if text.contains(secret) => {
            *text = text.replace(secret, "[redacted]");
        }
        Value::Array(values) => {
            for value in values {
                redact_secret(value, secret);
            }
        }
        Value::Object(values) => {
            for value in values.values_mut() {
                redact_secret(value, secret);
            }
        }
        _ => {}
    }
}

/// Runs the operation in a fresh session; a 404 on an established session means
/// the server dropped it, so start over once (spec: 404 MUST start a new session).
async fn run(client: &EgressClient, target: &McpTarget, op: &Op<'_>) -> Result<Value, McpError> {
    let endpoint = reqwest::Url::parse(&target.url)
        .map_err(|_| McpError::Egress("invalid MCP endpoint URL".into()))?;
    if !endpoint.username().is_empty() || endpoint.password().is_some() {
        return Err(McpError::Egress(
            "MCP endpoint URL must not contain credentials".into(),
        ));
    }
    let deadline = Instant::now() + target.timeout;
    let cleanup_budget = (target.timeout / 2).min(CLEANUP_CAP);
    let operation_deadline = deadline.checked_sub(cleanup_budget).unwrap_or(deadline);
    let mut result = match once(
        client,
        target,
        op,
        operation_deadline,
        deadline,
        cleanup_budget,
    )
    .await
    {
        Err(McpError::SessionExpired) => {
            once(
                client,
                target,
                op,
                operation_deadline,
                deadline,
                cleanup_budget,
            )
            .await
        }
        other => other,
    };
    if let (Ok(value), Some(token)) = (
        &mut result,
        target
            .bearer_token
            .as_deref()
            .filter(|token| !token.is_empty()),
    ) {
        redact_secret(value, token);
    }
    result
}

async fn once(
    client: &EgressClient,
    target: &McpTarget,
    op: &Op<'_>,
    operation_deadline: Instant,
    deadline: Instant,
    cleanup_budget: Duration,
) -> Result<Value, McpError> {
    let mut session = Session::default();
    let result = match timeout_at(
        operation_deadline,
        attempt(client, target, op, &mut session),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(McpError::Timeout),
    };
    if session.id.is_some() && !matches!(result, Err(McpError::SessionExpired)) {
        cleanup(client, target, &session, deadline, cleanup_budget).await;
    }
    result
}

async fn attempt(
    client: &EgressClient,
    target: &McpTarget,
    op: &Op<'_>,
    session: &mut Session,
) -> Result<Value, McpError> {
    initialize(client, target, session).await?;
    notify(client, target, session, "notifications/initialized").await?;
    match op {
        Op::List => {
            let mut tools = Vec::new();
            let mut cursor: Option<String> = None;
            let mut remaining_bytes = MAX_TOOL_LIST_BYTES;
            for _ in 0..MAX_PAGES {
                if remaining_bytes == 0 {
                    return Err(McpError::Protocol(
                        "tools/list exceeds the 1 MiB response limit".into(),
                    ));
                }
                let params = match &cursor {
                    Some(c) => json!({ "cursor": c }),
                    None => json!({}),
                };
                let (mut result, response_bytes) = rpc(
                    client,
                    target,
                    session,
                    "tools/list",
                    params,
                    remaining_bytes,
                )
                .await?;
                remaining_bytes = remaining_bytes.saturating_sub(response_bytes);
                let next_cursor = match result.get("nextCursor") {
                    Some(Value::String(next)) if !next.is_empty() => Some(next.clone()),
                    None | Some(Value::Null) | Some(Value::String(_)) => None,
                    Some(_) => {
                        return Err(McpError::Protocol(
                            "tools/list nextCursor is not a string".into(),
                        ));
                    }
                };
                let page = result
                    .get_mut("tools")
                    .and_then(Value::as_array_mut)
                    .ok_or_else(|| McpError::Protocol("tools/list result has no tools".into()))?;
                if tools.len().saturating_add(page.len()) > MAX_TOOL_COUNT {
                    return Err(McpError::Protocol(format!(
                        "tools/list has more than {MAX_TOOL_COUNT} tools"
                    )));
                }
                tools.append(page);
                match next_cursor {
                    Some(next) => cursor = Some(next),
                    None => return Ok(Value::Array(tools)),
                }
            }
            Err(McpError::Protocol(format!(
                "tools/list has more than {MAX_PAGES} pages"
            )))
        }
        Op::Call { name, arguments } => {
            let params = json!({ "name": name, "arguments": arguments });
            let (result, _) = rpc(
                client,
                target,
                session,
                "tools/call",
                params,
                client.policy().max_response_bytes(),
            )
            .await?;
            Ok(result)
        }
    }
}

async fn initialize(
    client: &EgressClient,
    target: &McpTarget,
    session: &mut Session,
) -> Result<(), McpError> {
    session.next_id = 1;
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": REQUESTED_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "z8run", "version": env!("CARGO_PKG_VERSION") },
        },
    });
    let resp = post(client, target, session, &body).await?;
    session.id = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let (result, _) = read_rpc(client, target, resp, 1, MAX_INIT_RESPONSE_BYTES).await?;
    let version = result
        .get("protocolVersion")
        .and_then(Value::as_str)
        .ok_or_else(|| McpError::Protocol("initialize result has no protocolVersion".into()))?;
    session.version = Some(
        SUPPORTED_VERSIONS
            .iter()
            .find(|v| **v == version)
            .copied()
            .ok_or_else(|| {
                let shown: String = version.chars().take(32).collect();
                McpError::Protocol(format!("unsupported protocol version {shown}"))
            })?,
    );
    Ok(())
}

async fn notify(
    client: &EgressClient,
    target: &McpTarget,
    session: &Session,
    method: &str,
) -> Result<(), McpError> {
    let body = json!({ "jsonrpc": "2.0", "method": method });
    post(client, target, session, &body).await.map(|_| ())
}

async fn rpc(
    client: &EgressClient,
    target: &McpTarget,
    session: &mut Session,
    method: &str,
    params: Value,
    max_response_bytes: usize,
) -> Result<(Value, usize), McpError> {
    session.next_id += 1;
    let id = session.next_id;
    let body = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    let resp = post(client, target, session, &body).await?;
    read_rpc(client, target, resp, id, max_response_bytes).await
}

fn apply_common(
    mut req: reqwest::RequestBuilder,
    target: &McpTarget,
    session: &Session,
) -> reqwest::RequestBuilder {
    req = req.timeout(target.timeout);
    if let Some(token) = &target.bearer_token {
        req = req.bearer_auth(token);
    }
    if let Some(version) = session.version {
        req = req.header("MCP-Protocol-Version", version);
    }
    if let Some(id) = &session.id {
        req = req.header("Mcp-Session-Id", id);
    }
    req
}

/// POSTs one JSON-RPC message and checks the HTTP status.
async fn post(
    client: &EgressClient,
    target: &McpTarget,
    session: &Session,
    body: &Value,
) -> Result<Response, McpError> {
    let req = client
        .request(Method::POST, &target.url)
        .map_err(egress_err)?;
    let resp = apply_common(req, target, session)
        .header("Accept", "application/json, text/event-stream")
        .json(body)
        .send()
        .await
        .map_err(reqwest_err)?;
    let status = resp.status();
    if status.as_u16() == 404 && session.id.is_some() {
        return Err(McpError::SessionExpired);
    }
    if !status.is_success() {
        return Err(McpError::Http(status.as_u16()));
    }
    Ok(resp)
}

/// Extracts the JSON-RPC response with `id` from a bounded JSON or SSE body.
async fn read_rpc(
    client: &EgressClient,
    target: &McpTarget,
    resp: Response,
    id: u64,
    max_response_bytes: usize,
) -> Result<(Value, usize), McpError> {
    let is_sse = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(str::to_ascii_lowercase)
        .map(|ct| {
            if ct.starts_with("text/event-stream") {
                Some(true)
            } else if ct.starts_with("application/json") {
                Some(false)
            } else {
                None
            }
        })
        .ok_or_else(|| McpError::Protocol("response has no content type".into()))?
        .ok_or_else(|| McpError::Protocol("unexpected response content type".into()))?;
    let (text, response_bytes) = read_response_text(client, resp, max_response_bytes).await?;
    let response = if is_sse {
        let mut response = None;
        for data in sse_events(&text) {
            let Ok(payload) = serde_json::from_str::<Value>(&data) else {
                continue;
            };
            if let Some(message) = response_message(payload, id)? {
                response = Some(message);
                break;
            }
        }
        response
    } else {
        let payload = serde_json::from_str(&text)
            .map_err(|_| McpError::Protocol("response is not valid JSON".into()))?;
        response_message(payload, id)?
    };
    let message = response.ok_or_else(|| McpError::Protocol("no response for request".into()))?;
    if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(McpError::Protocol("response is not JSON-RPC 2.0".into()));
    }

    if let Some(error) = message.get("error") {
        let code = error
            .get("code")
            .and_then(Value::as_i64)
            .ok_or_else(|| McpError::Protocol("JSON-RPC error has no integer code".into()))?;
        let mut message = error
            .get("message")
            .and_then(Value::as_str)
            .ok_or_else(|| McpError::Protocol("JSON-RPC error has no message".into()))?
            .to_string();
        if !target.url.is_empty() {
            message = message.replace(&target.url, "[redacted URL]");
        }
        if let Some(token) = target.bearer_token.as_deref().filter(|t| !t.is_empty()) {
            message = message.replace(token, "[redacted]");
        }
        let message = message.chars().take(MAX_RPC_MESSAGE_CHARS).collect();
        return Err(McpError::Rpc { code, message });
    }
    let result = message
        .get("result")
        .cloned()
        .ok_or_else(|| McpError::Protocol("response has neither result nor error".into()))?;
    Ok((result, response_bytes))
}

async fn read_response_text(
    client: &EgressClient,
    mut resp: Response,
    max_response_bytes: usize,
) -> Result<(String, usize), McpError> {
    let limit = max_response_bytes.min(client.policy().max_response_bytes());
    let content_length = resp.content_length();
    if content_length
        .is_some_and(|length| usize::try_from(length).map_or(true, |length| length > limit))
    {
        return Err(McpError::Protocol(format!(
            "MCP response body exceeds the {limit} byte limit"
        )));
    }
    let capacity = content_length
        .and_then(|length| usize::try_from(length).ok())
        .unwrap_or_default()
        .min(limit);
    let mut body = Vec::with_capacity(capacity);
    while let Some(chunk) = resp.chunk().await.map_err(reqwest_err)? {
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(McpError::Protocol(format!(
                "MCP response body exceeds the {limit} byte limit"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    let size = body.len();
    let text = String::from_utf8(body)
        .map_err(|_| McpError::Protocol("MCP response is not valid UTF-8".into()))?;
    Ok((text, size))
}

fn response_message(payload: Value, id: u64) -> Result<Option<Value>, McpError> {
    fn one(message: Value, id: u64) -> Result<Option<Value>, McpError> {
        if message.get("method").is_some() {
            if message.get("id").is_some() {
                return Err(McpError::Protocol(
                    "server-initiated requests are unsupported".into(),
                ));
            }
            return Ok(None);
        }
        Ok((message.get("id").and_then(Value::as_u64) == Some(id)).then_some(message))
    }

    match payload {
        Value::Array(messages) => {
            for message in messages {
                if let Some(response) = one(message, id)? {
                    return Ok(Some(response));
                }
            }
            Ok(None)
        }
        message => one(message, id),
    }
}

/// Joins the `data:` lines of each SSE event (events end at a blank line).
fn sse_events(text: &str) -> Vec<String> {
    text.replace("\r\n", "\n")
        .split("\n\n")
        .filter_map(|event| {
            let data: Vec<&str> = event
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(|d| d.strip_prefix(' ').unwrap_or(d))
                .collect();
            (!data.is_empty()).then(|| data.join("\n"))
        })
        .collect()
}

/// Best-effort session termination bounded by the caller's remaining deadline.
async fn cleanup(
    client: &EgressClient,
    target: &McpTarget,
    session: &Session,
    deadline: Instant,
    budget: Duration,
) {
    let budget = budget.min(deadline.saturating_duration_since(Instant::now()));
    if budget.is_zero() {
        return;
    }
    let Ok(req) = client.request(Method::DELETE, &target.url) else {
        return;
    };
    let req = apply_common(req, target, session).timeout(budget);
    let _ = timeout_at(deadline, req.send()).await;
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::egress::EgressPolicy;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Clone, Debug)]
    pub(crate) struct Req {
        pub method: String,
        pub target: String,
        pub headers: HashMap<String, String>,
        pub body: Value,
    }

    impl Req {
        pub fn rpc_method(&self) -> &str {
            self.body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("")
        }
        pub fn id(&self) -> Value {
            self.body.get("id").cloned().unwrap_or(Value::Null)
        }
    }

    pub(crate) type Log = Arc<Mutex<Vec<Req>>>;

    /// Loopback MCP mock: `handler` returns a full HTTP response, or `None` to hang.
    pub(crate) async fn mock<F>(handler: F) -> (u16, Log)
    where
        F: Fn(&Req) -> Option<String> + Send + Sync + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let log: Log = Arc::default();
        let handler = Arc::new(handler);
        let seen = log.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (handler, seen) = (handler.clone(), seen.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let (head_end, len) = loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                            let len = head
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .and_then(|v| v.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                            break (pos + 4, len);
                        }
                    };
                    while buf.len() < head_end + len {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let mut lines = head.lines();
                    let mut request_line = lines.next().unwrap_or("").split_whitespace();
                    let method = request_line.next().unwrap_or("").to_string();
                    let target = request_line.next().unwrap_or("").to_string();
                    let headers = lines
                        .filter_map(|l| l.split_once(':'))
                        .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string()))
                        .collect();
                    let body = serde_json::from_slice(&buf[head_end..]).unwrap_or(Value::Null);
                    let req = Req {
                        method,
                        target,
                        headers,
                        body,
                    };
                    seen.lock().unwrap().push(req.clone());
                    match handler(&req) {
                        Some(resp) => {
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let _ = sock.shutdown().await;
                        }
                        None => tokio::time::sleep(Duration::from_secs(5)).await,
                    }
                });
            }
        });
        (port, log)
    }

    pub(crate) fn http(status: &str, content_type: &str, extra: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    pub(crate) fn json_ok(id: Value, result: Value, extra: &str) -> String {
        let body = json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string();
        http("200 OK", "application/json", extra, &body)
    }

    pub(crate) fn accepted() -> String {
        http("202 Accepted", "text/plain", "", "")
    }

    pub(crate) fn init_ok(req: &Req, version: &str, session: &str) -> String {
        json_ok(
            req.id(),
            json!({ "protocolVersion": version, "capabilities": {}, "serverInfo": {"name": "mock", "version": "1"} }),
            &format!("mcp-session-id: {session}\r\n"),
        )
    }

    pub(crate) fn client() -> EgressClient {
        EgressClient::new(EgressPolicy::strict("127.0.0.1/32"))
    }

    pub(crate) fn target(port: u16, token: Option<&str>) -> McpTarget {
        McpTarget {
            url: format!("http://127.0.0.1:{port}/mcp"),
            bearer_token: token.map(str::to_string),
            timeout: Duration::from_secs(5),
        }
    }

    #[tokio::test]
    async fn lists_tools_over_json_with_session_headers_and_delete() {
        let (port, log) = mock(|req| {
            if req.method == "DELETE" {
                return Some(http("200 OK", "text/plain", "", ""));
            }
            match req.rpc_method() {
                "initialize" => Some(init_ok(req, "2025-06-18", "sess-1")),
                "notifications/initialized" => Some(accepted()),
                "tools/list" => Some(json_ok(
                    req.id(),
                    json!({ "tools": [{ "name": "echo", "inputSchema": { "type": "object" } }] }),
                    "",
                )),
                _ => None,
            }
        })
        .await;

        let tools = list_tools(&client(), &target(port, Some("mcp-test-token")))
            .await
            .unwrap();
        assert_eq!(tools[0]["name"], "echo");

        let log = log.lock().unwrap();
        let seq: Vec<_> = log
            .iter()
            .map(|r| format!("{} {}", r.method, r.rpc_method()))
            .collect();
        assert_eq!(
            seq,
            [
                "POST initialize",
                "POST notifications/initialized",
                "POST tools/list",
                "DELETE "
            ]
        );
        assert_eq!(log[0].body["params"]["protocolVersion"], "2025-11-25");
        assert!(!log[0].headers.contains_key("mcp-session-id"));
        assert!(!log[0].headers.contains_key("mcp-protocol-version"));
        assert_eq!(
            log[0].headers["accept"],
            "application/json, text/event-stream"
        );
        for req in &log[1..] {
            assert_eq!(req.headers["mcp-session-id"], "sess-1");
            assert_eq!(req.headers["mcp-protocol-version"], "2025-06-18");
        }
        assert!(log
            .iter()
            .all(|r| r.headers["authorization"] == "Bearer mcp-test-token"));
    }

    #[tokio::test]
    async fn call_tool_reads_sse_and_skips_interleaved_notifications() {
        let (port, _) = mock(|req| match req.rpc_method() {
            "initialize" => Some(init_ok(req, "2025-11-25", "s")),
            "notifications/initialized" => Some(accepted()),
            "tools/call" => {
                let note = json!({"jsonrpc":"2.0","method":"notifications/progress","params":{"progress":1}});
                let other = json!({"jsonrpc":"2.0","id":99,"result":{"content":[]}});
                let answer = json!({"jsonrpc":"2.0","id":req.id(),"result":{
                    "content":[{"type":"text","text":"hi"}],"isError":false}});
                let body = format!(
                    ": comment\r\n\r\ndata:\r\n\r\ndata: {note}\r\n\r\ndata: {other}\r\n\r\nevent: message\r\ndata: {answer}\r\n\r\n"
                );
                Some(http("200 OK", "text/event-stream", "", &body))
            }
            _ if req.method == "DELETE" => Some(http("204 No Content", "text/plain", "", "")),
            _ => None,
        })
        .await;

        let result = call_tool(&client(), &target(port, None), "echo", json!({"a": 1}))
            .await
            .unwrap();
        assert_eq!(result["content"][0]["text"], "hi");
    }

    #[tokio::test]
    async fn call_tool_sends_name_and_arguments_and_returns_is_error() {
        let (port, log) = mock(|req| match req.rpc_method() {
            "initialize" => Some(init_ok(req, "2025-03-26", "s")),
            "notifications/initialized" => Some(accepted()),
            "tools/call" => Some(json_ok(
                req.id(),
                json!({"content":[{"type":"text","text":"boom"}],"isError":true}),
                "",
            )),
            _ => Some(http("200 OK", "text/plain", "", "")),
        })
        .await;
        let result = call_tool(&client(), &target(port, None), "t", json!({"x": 2}))
            .await
            .unwrap();
        assert_eq!(result["isError"], true);
        let log = log.lock().unwrap();
        let call = log.iter().find(|r| r.rpc_method() == "tools/call").unwrap();
        assert_eq!(call.body["params"], json!({"name":"t","arguments":{"x":2}}));
    }

    #[tokio::test]
    async fn follows_cursors_and_errors_instead_of_truncating() {
        let (port, _) = mock(|req| match req.rpc_method() {
            "initialize" => Some(init_ok(req, "2025-11-25", "s")),
            "notifications/initialized" => Some(accepted()),
            "tools/list" => {
                let cursor = req.body["params"]["cursor"].as_str().unwrap_or("p1");
                Some(json_ok(
                    req.id(),
                    json!({"tools":[{"name": cursor}],"nextCursor": "p2"}),
                    "",
                ))
            }
            _ => Some(http("200 OK", "text/plain", "", "")),
        })
        .await;
        let err = list_tools(&client(), &target(port, None))
            .await
            .unwrap_err();
        assert!(matches!(err, McpError::Protocol(m) if m.contains("pages")));

        let (port, log) = mock(|req| match req.rpc_method() {
            "initialize" => Some(init_ok(req, "2025-11-25", "s")),
            "notifications/initialized" => Some(accepted()),
            "tools/list" => Some(match req.body["params"]["cursor"].as_str() {
                None => json_ok(
                    req.id(),
                    json!({"tools":[{"name":"a"}],"nextCursor":"c2"}),
                    "",
                ),
                Some(_) => json_ok(req.id(), json!({"tools":[{"name":"b"}]}), ""),
            }),
            _ => Some(http("200 OK", "text/plain", "", "")),
        })
        .await;
        let tools = list_tools(&client(), &target(port, None)).await.unwrap();
        assert_eq!(tools.len(), 2);
        let lists: Vec<_> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.rpc_method() == "tools/list")
            .map(|r| r.body["params"].clone())
            .collect();
        assert_eq!(lists, [json!({}), json!({"cursor":"c2"})]);
    }

    #[tokio::test]
    async fn malformed_tools_cursor_is_a_protocol_error() {
        let (port, _) = mock(|req| match req.rpc_method() {
            "initialize" => Some(init_ok(req, "2025-11-25", "s")),
            "notifications/initialized" => Some(accepted()),
            "tools/list" => Some(json_ok(
                req.id(),
                json!({ "tools": [], "nextCursor": 42 }),
                "",
            )),
            _ => Some(http("200 OK", "text/plain", "", "")),
        })
        .await;

        let err = list_tools(&client(), &target(port, None))
            .await
            .unwrap_err();
        assert!(matches!(err, McpError::Protocol(message) if message.contains("nextCursor")));
    }

    #[tokio::test]
    async fn remote_tool_data_redacts_the_bearer_token() {
        let (port, _) = mock(|req| match req.rpc_method() {
            "initialize" => Some(init_ok(req, "2025-11-25", "s")),
            "notifications/initialized" => Some(accepted()),
            "tools/call" => Some(json_ok(
                req.id(),
                json!({
                    "content": [{"type": "text", "text": "echo: mcp-test-token"}],
                    "structuredContent": {"value": "mcp-test-token"}
                }),
                "",
            )),
            _ => Some(http("200 OK", "text/plain", "", "")),
        })
        .await;

        let result = call_tool(
            &client(),
            &target(port, Some("mcp-test-token")),
            "echo",
            json!({}),
        )
        .await
        .unwrap();
        assert_eq!(result["content"][0]["text"], "echo: [redacted]");
        assert_eq!(result["structuredContent"]["value"], "[redacted]");
    }

    #[tokio::test]
    async fn rpc_error_is_typed_and_redacts_the_token() {
        let (port, log) = mock(|req| match req.rpc_method() {
            "initialize" => Some(init_ok(req, "2025-11-25", "s")),
            "notifications/initialized" => Some(accepted()),
            "tools/call" => {
                let message = format!(
                    "bad token mcp-test-token here at http://{}/mcp",
                    req.headers["host"]
                );
                let body = json!({"jsonrpc":"2.0","id":req.id(),"error":{
                    "code":-32602,"message":message}})
                .to_string();
                Some(http("200 OK", "application/json", "", &body))
            }
            _ => Some(http("200 OK", "text/plain", "", "")),
        })
        .await;
        let err = call_tool(
            &client(),
            &target(port, Some("mcp-test-token")),
            "t",
            json!({}),
        )
        .await
        .unwrap_err();
        match &err {
            McpError::Rpc { code, message } => {
                assert_eq!(*code, -32602);
                assert_eq!(message, "bad token [redacted] here at [redacted URL]");
            }
            other => panic!("{other:?}"),
        }
        assert!(!err.to_string().contains("mcp-test-token"));
        assert!(!err.to_string().contains("http://"));
        // Session still cleaned up after a failed call.
        assert_eq!(log.lock().unwrap().last().unwrap().method, "DELETE");
    }

    #[tokio::test]
    async fn unsupported_protocol_version_is_rejected() {
        let (port, _) = mock(|req| match req.rpc_method() {
            "initialize" => Some(init_ok(req, "2024-11-05", "s")),
            _ => Some(http("200 OK", "text/plain", "", "")),
        })
        .await;
        let err = list_tools(&client(), &target(port, None))
            .await
            .unwrap_err();
        assert!(matches!(err, McpError::Protocol(m) if m.contains("2024-11-05")));
    }

    #[tokio::test]
    async fn expired_session_reinitializes_once() {
        let inits = Arc::new(Mutex::new(0u32));
        let counter = inits.clone();
        let (port, log) = mock(move |req| match req.rpc_method() {
            "initialize" => {
                let mut n = counter.lock().unwrap();
                *n += 1;
                Some(init_ok(req, "2025-11-25", &format!("sess-{n}")))
            }
            "notifications/initialized" => Some(accepted()),
            "tools/call" if req.headers["mcp-session-id"] == "sess-1" => {
                Some(http("404 Not Found", "text/plain", "", ""))
            }
            "tools/call" => Some(json_ok(req.id(), json!({"content":[]}), "")),
            _ => Some(http("200 OK", "text/plain", "", "")),
        })
        .await;
        let result = call_tool(&client(), &target(port, None), "t", json!({}))
            .await
            .unwrap();
        assert_eq!(result["content"], json!([]));
        assert_eq!(*inits.lock().unwrap(), 2);
        let calls = log
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.rpc_method() == "tools/call")
            .count();
        assert_eq!(calls, 2);

        // A second 404 is surfaced, not retried again.
        let inits = Arc::new(Mutex::new(0u32));
        let counter = inits.clone();
        let (port, _) = mock(move |req| match req.rpc_method() {
            "initialize" => {
                *counter.lock().unwrap() += 1;
                Some(init_ok(req, "2025-11-25", "s"))
            }
            "notifications/initialized" => Some(accepted()),
            "tools/call" => Some(http("404 Not Found", "text/plain", "", "")),
            _ => Some(http("200 OK", "text/plain", "", "")),
        })
        .await;
        let err = call_tool(&client(), &target(port, None), "t", json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, McpError::SessionExpired));
        assert_eq!(*inits.lock().unwrap(), 2);
    }

    #[tokio::test]
    async fn http_error_status_and_timeout_are_typed() {
        let (port, _) = mock(|_| Some(http("401 Unauthorized", "text/plain", "", ""))).await;
        let err = list_tools(&client(), &target(port, None))
            .await
            .unwrap_err();
        assert!(matches!(err, McpError::Http(401)));

        let (port, _) = mock(|_| None).await;
        let mut t = target(port, None);
        t.timeout = Duration::from_millis(200);
        let err = list_tools(&client(), &t).await.unwrap_err();
        assert!(matches!(err, McpError::Timeout), "{err:?}");
    }

    #[tokio::test]
    async fn bearer_token_is_not_forwarded_to_a_cross_host_redirect() {
        let (destination_port, destination_log) = mock(|req| match req.rpc_method() {
            "initialize" => Some(init_ok(req, "2025-11-25", "s")),
            "notifications/initialized" => Some(accepted()),
            "tools/list" => Some(json_ok(req.id(), json!({"tools": []}), "")),
            _ => Some(http("200 OK", "text/plain", "", "")),
        })
        .await;
        let destination = format!("http://localhost:{destination_port}/mcp");
        let (source_port, source_log) = mock(move |req| {
            if req.method == "DELETE" {
                return Some(http("200 OK", "text/plain", "", ""));
            }
            Some(http(
                "307 Temporary Redirect",
                "text/plain",
                &format!("location: {destination}\r\n"),
                "",
            ))
        })
        .await;
        let client = EgressClient::new(EgressPolicy::strict("127.0.0.1/32,::1/128,localhost"));
        let target = target(source_port, Some("mcp-test-token"));

        assert!(list_tools(&client, &target).await.unwrap().is_empty());
        assert!(source_log.lock().unwrap().iter().any(|req| req
            .headers
            .get("authorization")
            .is_some_and(|value| value == "Bearer mcp-test-token")));
        assert!(destination_log
            .lock()
            .unwrap()
            .iter()
            .all(|req| !req.headers.contains_key("authorization")));
    }

    #[tokio::test]
    async fn tool_list_limits_total_response_bytes_across_pages() {
        let padding = "x".repeat(MAX_TOOL_LIST_BYTES / 2);
        let (port, log) = mock(move |req| match req.rpc_method() {
            "initialize" => Some(init_ok(req, "2025-11-25", "s")),
            "notifications/initialized" => Some(accepted()),
            "tools/list" => Some(json_ok(
                req.id(),
                json!({
                    "tools": [{"name": "large", "description": padding.clone()}],
                    "nextCursor": "next"
                }),
                "",
            )),
            _ => Some(http("200 OK", "text/plain", "", "")),
        })
        .await;

        let err = list_tools(&client(), &target(port, None))
            .await
            .unwrap_err();
        assert!(matches!(err, McpError::Protocol(message) if message.contains("byte limit")));
        assert_eq!(
            log.lock()
                .unwrap()
                .iter()
                .filter(|req| req.rpc_method() == "tools/list")
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn tool_list_limits_total_tool_count() {
        let tools: Vec<_> = (0..=MAX_TOOL_COUNT)
            .map(|index| json!({"name": format!("tool-{index}"), "inputSchema": {}}))
            .collect();
        let (port, _) = mock(move |req| match req.rpc_method() {
            "initialize" => Some(init_ok(req, "2025-11-25", "s")),
            "notifications/initialized" => Some(accepted()),
            "tools/list" => Some(json_ok(req.id(), json!({"tools": tools.clone()}), "")),
            _ => Some(http("200 OK", "text/plain", "", "")),
        })
        .await;

        let err = list_tools(&client(), &target(port, None))
            .await
            .unwrap_err();
        assert!(matches!(err, McpError::Protocol(message) if message.contains("1000 tools")));
    }

    #[tokio::test]
    async fn resolver_errors_do_not_disclose_internal_hostnames_or_ips() {
        let client = EgressClient::new(EgressPolicy::strict(""));
        let target = McpTarget {
            url: "http://localhost:1/mcp".into(),
            bearer_token: None,
            timeout: Duration::from_secs(2),
        };
        let err = list_tools(&client, &target).await.unwrap_err().to_string();
        assert!(!err.contains("localhost"));
        assert!(!err.contains("127.0.0.1"));
        assert!(!err.contains("::1"));
    }

    #[tokio::test]
    async fn rejects_credentials_embedded_in_endpoint_url() {
        let (port, log) = mock(|_| None).await;
        let mut target = target(port, None);
        target.url = format!("http://user:secret@127.0.0.1:{port}/mcp");

        let err = list_tools(&client(), &target).await.unwrap_err();
        assert!(matches!(&err, McpError::Egress(message) if message.contains("credentials")));
        assert!(!err.to_string().contains("secret"));
        assert!(log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn strict_egress_refuses_loopback_without_allowlist() {
        let (port, log) = mock(|req| Some(init_ok(req, "2025-11-25", "s"))).await;
        let strict = EgressClient::new(EgressPolicy::strict(""));
        let err = list_tools(&strict, &target(port, Some("mcp-test-token")))
            .await
            .unwrap_err();
        assert!(matches!(&err, McpError::Egress(m) if m.contains("blocked by the egress policy")));
        assert!(!err.to_string().contains("mcp-test-token"));
        assert!(log.lock().unwrap().is_empty());
    }
}
