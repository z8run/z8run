//! MCP client node: calls one tool on an MCP server over Streamable HTTP.
//!
//! Outputs:
//!   - "output" port: tool result `{tool, content, structuredContent}`
//!   - "error" port: transport/protocol failures and tool results with `isError`

use crate::configure_fields;
use crate::egress::EgressClient;
use crate::engine::NodeExecutor;
use crate::error::Z8Result;
use crate::mcp::{call_tool, McpTarget};
use crate::message::FlowMessage;
use crate::node_factory;
use crate::utils::node_helpers::{
    error_output_with_context, require_non_empty, resolve_template_value,
};
use serde_json::{json, Value};
use std::time::Duration;
use tracing::warn;

const MAX_TIMEOUT_MS: u64 = 300_000;

pub struct McpNode {
    name: String,
    server_url: String,
    bearer_token: String,
    tool: String,
    arguments: Value,
    timeout_ms: u64,
}

impl McpNode {
    async fn run(&self, client: &EgressClient, msg: FlowMessage) -> Vec<FlowMessage> {
        let arguments = match resolve_template_value(&self.arguments, &msg.payload) {
            Value::Null => json!({}),
            args @ Value::Object(_) => args,
            _ => {
                return error_output_with_context(
                    &msg,
                    "MCP arguments must be a JSON object",
                    json!({ "tool": self.tool }),
                )
            }
        };
        let target = McpTarget {
            url: self.server_url.clone(),
            bearer_token: Some(self.bearer_token.clone()).filter(|t| !t.is_empty()),
            timeout: Duration::from_millis(self.timeout_ms),
        };

        match call_tool(client, &target, &self.tool, arguments).await {
            Ok(result) => {
                let mut payload = json!({
                    "tool": self.tool,
                    "content": result.get("content").cloned().unwrap_or(Value::Null),
                    "structuredContent": result.get("structuredContent").cloned().unwrap_or(Value::Null),
                });
                if result.get("isError").and_then(Value::as_bool) == Some(true) {
                    let map = payload.as_object_mut().expect("payload is an object");
                    map.insert("error".into(), json!("MCP tool reported an error"));
                    vec![msg.derive(msg.source_node, "error", payload)]
                } else {
                    vec![msg.derive(msg.source_node, "output", payload)]
                }
            }
            Err(e) => {
                warn!(node = %self.name, tool = %self.tool, error = %e, "MCP call failed");
                error_output_with_context(&msg, &e.to_string(), json!({ "tool": self.tool }))
            }
        }
    }
}

#[async_trait::async_trait]
impl NodeExecutor for McpNode {
    async fn process(&self, msg: FlowMessage) -> Z8Result<Vec<FlowMessage>> {
        Ok(self.run(crate::egress::client(), msg).await)
    }

    async fn configure(&mut self, config: Value) -> Z8Result<()> {
        configure_fields!(config, self,
            "name" => name: str,
            "serverUrl" => server_url: str,
            "bearerToken" => bearer_token: str,
            "tool" => tool: str,
            "arguments" => arguments: value,
            "timeoutMs" => timeout_ms: u64,
        );
        self.server_url = self.server_url.trim().to_string();
        if config
            .get("timeoutMs")
            .is_some_and(|value| value.as_u64().is_none())
        {
            return Err(crate::error::Z8Error::Internal(
                "MCP node timeoutMs must be an integer".into(),
            ));
        }
        Ok(())
    }

    async fn validate(&self) -> Z8Result<()> {
        require_non_empty(&self.server_url, "MCP node requires a server URL")?;
        require_non_empty(&self.tool, "MCP node requires a tool name")?;
        if self.bearer_token.starts_with("vault:") {
            return Err(crate::error::Z8Error::Internal(
                "MCP bearerToken vault reference was not resolved".into(),
            ));
        }
        if !self.arguments.is_null() && !self.arguments.is_object() {
            return Err(crate::error::Z8Error::Internal(
                "MCP node arguments must be a JSON object".into(),
            ));
        }
        if self.timeout_ms == 0 || self.timeout_ms > MAX_TIMEOUT_MS {
            return Err(crate::error::Z8Error::Internal(format!(
                "MCP node timeoutMs must be between 1 and {MAX_TIMEOUT_MS}"
            )));
        }
        Ok(())
    }

    fn node_type(&self) -> &str {
        "mcp"
    }
}

node_factory!(McpNodeFactory, McpNode, "mcp", {
    name: "MCP Tool".to_string(),
    server_url: String::new(),
    bearer_token: String::new(),
    tool: String::new(),
    arguments: json!({}),
    timeout_ms: 30_000
});

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::tests::{accepted, client, http, init_ok, json_ok, mock};
    use uuid::Uuid;

    fn node(port: u16) -> McpNode {
        McpNode {
            name: "mcp".into(),
            server_url: format!("http://127.0.0.1:{port}/mcp"),
            bearer_token: String::new(),
            tool: "add".into(),
            arguments: json!({ "n": "{payload.n}", "label": "x{payload.n}" }),
            timeout_ms: 5000,
        }
    }

    fn msg() -> FlowMessage {
        FlowMessage::new(
            Uuid::nil(),
            "out",
            json!({ "payload": { "n": 7 } }),
            Uuid::nil(),
        )
    }

    async fn server(is_error: bool) -> (u16, crate::mcp::tests::Log) {
        mock(move |req| match req.rpc_method() {
            "initialize" => Some(init_ok(req, "2025-11-25", "s")),
            "notifications/initialized" => Some(accepted()),
            "tools/call" => Some(json_ok(
                req.id(),
                json!({"content":[{"type":"text","text":"ok"}],"structuredContent":{"sum":8},"isError":is_error}),
                "",
            )),
            _ => Some(http("200 OK", "text/plain", "", "")),
        })
        .await
    }

    #[tokio::test]
    async fn success_goes_to_output_with_templated_arguments() {
        let (port, log) = server(false).await;
        let out = node(port).run(&client(), msg()).await;
        assert_eq!(out[0].source_port, "output");
        assert_eq!(out[0].payload["tool"], "add");
        assert_eq!(out[0].payload["structuredContent"], json!({"sum": 8}));
        assert_eq!(out[0].payload["content"][0]["text"], "ok");
        let log = log.lock().unwrap();
        let call = log.iter().find(|r| r.rpc_method() == "tools/call").unwrap();
        assert_eq!(
            call.body["params"]["arguments"],
            json!({"n": 7, "label": "x7"})
        );
    }

    #[tokio::test]
    async fn is_error_result_goes_to_error_port() {
        let (port, _) = server(true).await;
        let out = node(port).run(&client(), msg()).await;
        assert_eq!(out[0].source_port, "error");
        assert_eq!(out[0].payload["error"], "MCP tool reported an error");
        assert_eq!(out[0].payload["content"][0]["text"], "ok");
    }

    #[tokio::test]
    async fn transport_failure_goes_to_error_port_without_the_token() {
        let (port, _) =
            mock(|_| Some(http("500 Internal Server Error", "text/plain", "", ""))).await;
        let mut n = node(port);
        n.bearer_token = "mcp-test-token".into();
        let out = n.run(&client(), msg()).await;
        assert_eq!(out[0].source_port, "error");
        assert!(out[0].payload["error"].as_str().unwrap().contains("500"));
        assert!(!out[0].payload.to_string().contains("mcp-test-token"));
    }

    #[tokio::test]
    async fn validate_rejects_bad_config() {
        let mut n = node(1);
        assert!(n.validate().await.is_ok());
        n.timeout_ms = MAX_TIMEOUT_MS + 1;
        assert!(n.validate().await.is_err());
        n.timeout_ms = 1000;
        n.bearer_token = "vault:missing".into();
        assert!(n.validate().await.is_err());
        n.bearer_token.clear();
        n.tool.clear();
        assert!(n.validate().await.is_err());
    }

    #[tokio::test]
    async fn configure_rejects_fractional_timeout() {
        let mut n = node(1);
        assert!(n.configure(json!({ "timeoutMs": 1.5 })).await.is_err());
    }
}
