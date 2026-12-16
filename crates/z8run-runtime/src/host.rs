//! The single host I/O capability exposed to approved plugins.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use reqwest::header::{HeaderName, HeaderValue};
use reqwest::Method;
use serde::Deserialize;
use serde_json::{json, Value};
use url::Url;
use wasmtime::{Caller, Extern};
use z8run_core::egress::{EgressClient, EgressError, EgressPolicy};

use crate::manifest::{ManifestCredential, PluginManifest};
use crate::sandbox::StoreState;

pub const MAX_HTTP_BODY: usize = 1024 * 1024;
pub const MAX_HTTP_CALLS_PER_CALL: u32 = 16;
pub const MAX_HTTP_TIMEOUT: Duration = Duration::from_secs(10);

/// Everything `z8.http_fetch` may use for one node: allowed hosts, credential rules and values, a strict client.
pub struct HostContext {
    pub(crate) hosts: Vec<String>,
    pub(crate) credential_decls: Vec<ManifestCredential>,
    pub(crate) credentials: HashMap<String, String>,
    pub(crate) client: EgressClient,
    pub(crate) runtime: tokio::runtime::Handle,
}

impl HostContext {
    pub fn new(manifest: &PluginManifest, credentials: HashMap<String, String>) -> Self {
        let mut allow = std::env::var("Z8_EGRESS_ALLOW").unwrap_or_default();
        if cfg!(debug_assertions) {
            if !allow.is_empty() {
                allow.push(',');
            }
            allow.push_str("127.0.0.1/32,::1/128");
        }
        let policy = EgressPolicy::strict(&allow).with_max_response_bytes(MAX_HTTP_BODY);
        Self {
            hosts: manifest.capabilities.http_hosts.clone(),
            credential_decls: manifest.credentials.clone(),
            credentials,
            client: EgressClient::new_no_redirects(policy),
            runtime: tokio::runtime::Handle::current(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FetchRequest {
    method: String,
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    credential: Option<String>,
}

/// Implements `z8.http_fetch(ptr, len) -> ptr` using the node's approved host context.
pub(crate) fn http_fetch(
    mut caller: Caller<'_, StoreState>,
    ptr: i32,
    len: i32,
) -> wasmtime::Result<i32> {
    let request_bytes = {
        let memory = caller
            .get_export("memory")
            .and_then(Extern::into_memory)
            .ok_or_else(|| wasmtime::Error::msg("http_fetch: invalid request buffer"))?;
        let len = usize::try_from(len)
            .map_err(|_| wasmtime::Error::msg("http_fetch: invalid request buffer"))?;
        let start = usize::try_from(ptr)
            .map_err(|_| wasmtime::Error::msg("http_fetch: invalid request buffer"))?;
        let end = start
            .checked_add(len)
            .filter(|end| len <= MAX_HTTP_BODY + 65_536 && *end <= memory.data_size(&caller))
            .ok_or_else(|| wasmtime::Error::msg("http_fetch: invalid request buffer"))?;
        let mut bytes = vec![0; end - start];
        memory
            .read(&caller, start, &mut bytes)
            .map_err(|_| wasmtime::Error::msg("http_fetch: invalid request buffer"))?;
        bytes
    };

    let response = fetch(&mut caller, &request_bytes);
    let response_bytes = serde_json::to_vec(&response)
        .map_err(|e| wasmtime::Error::msg(format!("http_fetch: {e}")))?;
    let allocation_len = i32::try_from(response_bytes.len().saturating_add(4))
        .map_err(|_| wasmtime::Error::msg("http_fetch: response too large"))?;
    let alloc = caller
        .get_export("z8_alloc")
        .and_then(Extern::into_func)
        .ok_or_else(|| wasmtime::Error::msg("http_fetch: missing z8_alloc"))?
        .typed::<i32, i32>(&caller)?;
    let response_ptr = alloc.call(&mut caller, allocation_len)?;
    let start = usize::try_from(response_ptr)
        .map_err(|_| wasmtime::Error::msg("http_fetch: z8_alloc returned a negative pointer"))?;
    let memory = caller
        .get_export("memory")
        .and_then(Extern::into_memory)
        .ok_or_else(|| wasmtime::Error::msg("http_fetch: missing memory export"))?;
    let mut result = Vec::with_capacity(response_bytes.len() + 4);
    result.extend_from_slice(&(response_bytes.len() as u32).to_le_bytes());
    result.extend_from_slice(&response_bytes);
    memory
        .write(&mut caller, start, &result)
        .map_err(|e| wasmtime::Error::msg(format!("http_fetch: {e}")))?;
    Ok(response_ptr)
}

fn fetch(caller: &mut Caller<'_, StoreState>, request_bytes: &[u8]) -> Value {
    let (host, deadline) = {
        let state = caller.data_mut();
        state.http_calls = state.http_calls.saturating_add(1);
        if state.http_calls > MAX_HTTP_CALLS_PER_CALL {
            return failure(None, "call_limit");
        }
        (state.host.clone(), state.deadline)
    };
    let Some(host_context) = host else {
        return failure(None, "host_not_allowed");
    };
    let request: FetchRequest = match serde_json::from_slice(request_bytes) {
        Ok(request) => request,
        Err(_) => return failure(None, "invalid_request"),
    };
    let method = match request.method.as_str() {
        "GET" => Method::GET,
        "POST" => Method::POST,
        "PUT" => Method::PUT,
        "PATCH" => Method::PATCH,
        "DELETE" => Method::DELETE,
        "HEAD" => Method::HEAD,
        _ => return failure(None, "invalid_request"),
    };
    let url = match Url::parse(&request.url) {
        Ok(url) if !has_userinfo(&request.url, &url) => url,
        _ => return failure(None, "invalid_request"),
    };
    let hostname = match url.host_str() {
        Some(hostname) => hostname.trim_end_matches('.').to_ascii_lowercase(),
        None => return failure(None, "invalid_request"),
    };
    let debug_loopback_http = cfg!(debug_assertions)
        && url.scheme() == "http"
        && matches!(hostname.as_str(), "localhost" | "127.0.0.1");
    if url.scheme() != "https" && !debug_loopback_http {
        return failure(Some(&hostname), "scheme_not_allowed");
    }
    if !host_context
        .hosts
        .iter()
        .any(|allowed| allowed == &hostname)
    {
        return failure(Some(&hostname), "host_not_allowed");
    }

    let forbidden_headers = [
        "authorization",
        "proxy-authorization",
        "cookie",
        "host",
        "content-length",
        "transfer-encoding",
        "connection",
    ];
    let mut headers = Vec::with_capacity(request.headers.len() + 1);
    for (name, value) in request.headers {
        let name = match HeaderName::from_bytes(name.as_bytes()) {
            Ok(name) => name,
            Err(_) => return failure(Some(&hostname), "invalid_request"),
        };
        if forbidden_headers.contains(&name.as_str())
            || host_context
                .credential_decls
                .iter()
                .any(|credential| credential.header.eq_ignore_ascii_case(name.as_str()))
        {
            return failure(Some(&hostname), "invalid_request");
        }
        let value = match HeaderValue::from_str(&value) {
            Ok(value) => value,
            Err(_) => return failure(Some(&hostname), "invalid_request"),
        };
        headers.push((name, value));
    }
    if request
        .body
        .as_ref()
        .is_some_and(|body| body.len() > MAX_HTTP_BODY)
    {
        return failure(Some(&hostname), "too_large");
    }

    let credential = if let Some(name) = request.credential.as_deref() {
        let Some(declaration) = host_context
            .credential_decls
            .iter()
            .find(|declaration| declaration.name == name)
        else {
            return failure(Some(&hostname), "credential_not_declared");
        };
        if !declaration.hosts.iter().any(|allowed| allowed == &hostname) {
            return failure(Some(&hostname), "credential_host_not_allowed");
        }
        let Some(secret) = host_context.credentials.get(name) else {
            return failure(Some(&hostname), "credential_unbound");
        };
        let value = format!("{}{secret}", declaration.prefix);
        let value = match HeaderValue::from_str(&value) {
            Ok(value) => value,
            Err(_) => return failure(Some(&hostname), "invalid_request"),
        };
        Some((declaration.header.clone(), value))
    } else {
        None
    };

    let timeout = deadline
        .saturating_duration_since(std::time::Instant::now())
        .min(MAX_HTTP_TIMEOUT);
    if timeout.is_zero() {
        return failure(Some(&hostname), "deadline");
    }

    let client = host_context.client.clone();
    let url_text = url.as_str().to_owned();
    let credentials = host_context.credentials.clone();
    let response = host_context.runtime.block_on(async move {
        let mut builder = client
            .request(method, &url_text)
            .map_err(|error| error)?
            .timeout(timeout);
        for (name, value) in headers {
            builder = builder.header(name, value);
        }
        if let Some((name, value)) = credential {
            builder = builder.header(name, value);
        }
        if let Some(body) = request.body {
            builder = builder.body(body);
        }
        let response = builder.send().await.map_err(EgressError::Http)?;
        let status = response.status().as_u16();
        let mut response_headers = serde_json::Map::new();
        for (name, value) in response.headers() {
            if name.as_str() == "set-cookie" {
                continue;
            }
            if let Ok(value) = std::str::from_utf8(value.as_bytes()) {
                response_headers.insert(
                    name.as_str().to_string(),
                    Value::String(redact(value, &credentials)),
                );
            }
        }
        let body = client.read_bytes(response).await?;
        Ok::<_, EgressError>((status, response_headers, body))
    });

    let (status, headers, body) = match response {
        Ok(response) => response,
        Err(error) => return failure(Some(&hostname), egress_error_code(&error)),
    };
    let body = match String::from_utf8(body) {
        Ok(body) => redact(&body, &host_context.credentials),
        Err(_) => return failure(Some(&hostname), "non_utf8_body"),
    };
    json!({ "status": status, "headers": headers, "body": body })
}

fn has_userinfo(raw: &str, url: &Url) -> bool {
    !url.username().is_empty()
        || url.password().is_some()
        || raw
            .split_once("://")
            .and_then(|(_, remainder)| remainder.split(|ch| matches!(ch, '/' | '?' | '#')).next())
            .is_some_and(|authority| authority.contains('@'))
}

fn egress_error_code(error: &EgressError) -> &'static str {
    match error {
        EgressError::TooLarge(_) => "too_large",
        EgressError::Blocked(_)
        | EgressError::Resolve(_, _)
        | EgressError::Scheme(_)
        | EgressError::InvalidUrl(_) => "blocked",
        EgressError::Http(error) if error.is_timeout() => "timeout",
        EgressError::Http(_) | EgressError::Json(_) => "network",
    }
}

fn failure(host: Option<&str>, code: &'static str) -> Value {
    tracing::debug!(
        host = host.unwrap_or("unknown"),
        error = code,
        "Plugin HTTP request failed"
    );
    json!({ "error": code })
}

fn redact(value: &str, credentials: &HashMap<String, String>) -> String {
    let mut value = value.to_owned();
    for secret in credentials.values().filter(|secret| !secret.is_empty()) {
        value = value.replace(secret, "[REDACTED]");
    }
    value
}
