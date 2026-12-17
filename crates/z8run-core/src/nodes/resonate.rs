//! Invoke or resolve durable promises through the API-owned Resonate gateway.

use crate::configure_fields;
use crate::engine::{NodeExecutor, NodeExecutorFactory};
use crate::message::FlowMessage;
use crate::resonate::{ResonateGateway, ResonateInvokeRequest};
use crate::utils::node_helpers::{error_output_with_context, resolve_template_value};
use crate::Z8Result;
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

const MAX_TIMEOUT_MS: u64 = 300_000;

pub struct ResonateNode {
    gateway: Arc<dyn ResonateGateway>,
    action: String,
    server_url: String,
    bearer_token: String,
    function: String,
    group: String,
    args: Value,
    promise_id: String,
    value: Value,
    resolution: String,
    timeout_ms: u64,
    workspace_id: Option<Uuid>,
    flow_id: Option<Uuid>,
    node_id: Option<Uuid>,
}

impl ResonateNode {
    fn new(gateway: Arc<dyn ResonateGateway>) -> Self {
        Self {
            gateway,
            action: "invoke".into(),
            server_url: String::new(),
            bearer_token: String::new(),
            function: String::new(),
            group: String::new(),
            args: json!({}),
            promise_id: String::new(),
            value: Value::Null,
            resolution: "resolved".into(),
            timeout_ms: 60_000,
            workspace_id: None,
            flow_id: None,
            node_id: None,
        }
    }

    async fn run(&self, msg: FlowMessage) -> Vec<FlowMessage> {
        let result = match self.action.as_str() {
            "invoke" => {
                let (Some(workspace_id), Some(flow_id), Some(node_id)) =
                    (self.workspace_id, self.flow_id, self.node_id)
                else {
                    return error_output_with_context(
                        &msg,
                        "Resonate invoke is missing trusted execution context",
                        json!({ "action": self.action }),
                    );
                };
                let args = resolve_template_value(&self.args, &msg.payload);
                self.gateway
                    .invoke(
                        workspace_id,
                        flow_id,
                        msg.trace_id,
                        node_id,
                        ResonateInvokeRequest {
                            server_url: self.server_url.clone(),
                            bearer_token_ref: self.bearer_token.clone(),
                            function: self.function.clone(),
                            group: self.group.clone(),
                            args,
                            timeout_ms: self.timeout_ms,
                        },
                    )
                    .await
                    .map(|result| {
                        json!({
                            "promiseId": result.promise_id,
                            "state": result.state,
                        })
                    })
            }
            "resolve" => {
                let Some(workspace_id) = self.workspace_id else {
                    return error_output_with_context(
                        &msg,
                        "Resonate resolve is missing trusted workspace context",
                        json!({ "action": self.action }),
                    );
                };
                let promise_id = self.promise_id.as_str();
                if promise_id.is_empty() {
                    return error_output_with_context(
                        &msg,
                        "Resonate resolve requires a promise ID",
                        json!({ "action": self.action }),
                    );
                }
                let value = resolve_template_value(&self.value, &msg.payload);
                self.gateway
                    .resolve(
                        workspace_id,
                        self.flow_id.unwrap_or_default(),
                        promise_id,
                        &self.resolution,
                        value,
                    )
                    .await
                    .map(|state| {
                        json!({
                            "promiseId": promise_id,
                            "state": state,
                        })
                    })
            }
            _ => Err("Resonate action is invalid".to_string()),
        };

        match result {
            Ok(payload) => vec![msg.derive(msg.source_node, "output", payload)],
            Err(error) => error_output_with_context(&msg, &error, json!({ "action": self.action })),
        }
    }
}

#[async_trait::async_trait]
impl NodeExecutor for ResonateNode {
    async fn process(&self, msg: FlowMessage) -> Z8Result<Vec<FlowMessage>> {
        Ok(self.run(msg).await)
    }

    async fn configure(&mut self, config: Value) -> Z8Result<()> {
        configure_fields!(config, self,
            "action" => action: str,
            "serverUrl" => server_url: str,
            "bearerToken" => bearer_token: str,
            "function" => function: str,
            "group" => group: str,
            "args" => args: value,
            "promiseId" => promise_id: str,
            "value" => value: value,
            "resolution" => resolution: str,
            "timeoutMs" => timeout_ms: u64,
        );
        self.workspace_id = config_uuid(&config, "__z8_workspace");
        self.flow_id = config_uuid(&config, "__z8_flow");
        self.node_id = config_uuid(&config, "__z8_node");
        Ok(())
    }

    async fn validate(&self) -> Z8Result<()> {
        let invalid = |message: &str| crate::Z8Error::Internal(message.to_string());
        if !matches!(self.action.as_str(), "invoke" | "resolve") {
            return Err(invalid("Resonate action must be invoke or resolve"));
        }
        if self.workspace_id.is_none() {
            return Err(invalid(
                "Resonate node is missing trusted workspace context",
            ));
        }
        match self.action.as_str() {
            "invoke" => {
                validate_server_url(&self.server_url).map_err(|_| {
                    invalid("Resonate serverUrl must be an absolute HTTP(S) origin")
                })?;
                let Some(key) = self.bearer_token.strip_prefix("vault:") else {
                    return Err(invalid(
                        "Resonate bearerToken must be a workspace vault reference",
                    ));
                };
                if key.is_empty() {
                    return Err(invalid(
                        "Resonate bearerToken vault reference requires a key",
                    ));
                }
                if self.function.trim().is_empty() || self.function.len() > 255 {
                    return Err(invalid(
                        "Resonate function must contain 1 to 255 characters",
                    ));
                }
                if !valid_group(&self.group) {
                    return Err(invalid("Resonate group has an invalid format"));
                }
                if self.timeout_ms == 0 || self.timeout_ms > MAX_TIMEOUT_MS {
                    return Err(invalid("Resonate timeoutMs must be between 1 and 300000"));
                }
                if self.flow_id.is_none() || self.node_id.is_none() {
                    return Err(invalid(
                        "Resonate invoke is missing trusted flow or node context",
                    ));
                }
            }
            "resolve" => {
                if self.flow_id.is_none() {
                    return Err(invalid("Resonate resolve is missing trusted flow context"));
                }
                if self.promise_id.trim().is_empty() {
                    return Err(invalid("Resonate resolve requires promiseId"));
                }
                if !matches!(self.resolution.as_str(), "resolved" | "rejected") {
                    return Err(invalid("Resonate resolution must be resolved or rejected"));
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    fn node_type(&self) -> &str {
        "resonate"
    }
}

pub struct ResonateNodeFactory {
    gateway: Arc<dyn ResonateGateway>,
}

impl ResonateNodeFactory {
    pub fn new(gateway: Arc<dyn ResonateGateway>) -> Self {
        Self { gateway }
    }
}

#[async_trait::async_trait]
impl NodeExecutorFactory for ResonateNodeFactory {
    async fn create(&self, config: Value) -> Z8Result<Box<dyn NodeExecutor>> {
        let mut node = ResonateNode::new(Arc::clone(&self.gateway));
        node.configure(config).await?;
        node.validate().await?;
        Ok(Box::new(node))
    }

    fn node_type(&self) -> &str {
        "resonate"
    }
}

fn config_uuid(config: &Value, key: &str) -> Option<Uuid> {
    config.get(key)?.as_str()?.parse().ok()
}

fn validate_server_url(raw: &str) -> Result<(), url::ParseError> {
    let url = url::Url::parse(raw)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
    {
        return Err(url::ParseError::InvalidDomainCharacter);
    }
    Ok(())
}

fn valid_group(group: &str) -> bool {
    !group.is_empty()
        && group.len() <= 128
        && group
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::FlowMessage;
    use crate::resonate::ResonateInvokeResult;
    use std::sync::Mutex;
    type RecordedInvocation = (Uuid, Uuid, Uuid, Uuid, ResonateInvokeRequest);

    #[derive(Default)]
    struct RecordingGateway {
        invocation: Mutex<Option<RecordedInvocation>>,
    }

    #[async_trait::async_trait]
    impl ResonateGateway for RecordingGateway {
        async fn invoke(
            &self,
            workspace_id: Uuid,
            flow_id: Uuid,
            trace_id: Uuid,
            node_id: Uuid,
            request: ResonateInvokeRequest,
        ) -> Result<ResonateInvokeResult, String> {
            *self.invocation.lock().unwrap() =
                Some((workspace_id, flow_id, trace_id, node_id, request));
            Ok(ResonateInvokeResult {
                promise_id: "z8/promise".into(),
                state: "pending".into(),
            })
        }

        async fn register_child(
            &self,
            _workspace_id: Uuid,
            _parent_promise_id: &str,
            _child_promise_id: &str,
        ) -> Result<(), String> {
            Ok(())
        }

        async fn resolve(
            &self,
            _workspace_id: Uuid,
            _flow_id: Uuid,
            _promise_id: &str,
            _state: &str,
            _value: Value,
        ) -> Result<String, String> {
            Ok("resolved".into())
        }
    }

    #[tokio::test]
    async fn invoke_forwards_trusted_context_and_emits_promise_result() {
        let gateway = Arc::new(RecordingGateway::default());
        let factory = ResonateNodeFactory::new(gateway.clone());
        let workspace_id = Uuid::now_v7();
        let flow_id = Uuid::now_v7();
        let node_id = Uuid::now_v7();
        let config = json!({
            "action": "invoke",
            "serverUrl": "https://resonate.example",
            "bearerToken": "vault:token",
            "function": "approve",
            "group": "workers",
            "args": {"order": "42"},
            "timeoutMs": 10_000,
            "__z8_workspace": workspace_id,
            "__z8_flow": flow_id,
            "__z8_node": node_id,
        });
        let executor = factory.create(config).await.unwrap();
        let trace_id = Uuid::now_v7();
        let messages = executor
            .process(FlowMessage::new(
                Uuid::now_v7(),
                "input",
                json!({"payload": true}),
                trace_id,
            ))
            .await
            .unwrap();

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].source_port, "output");
        assert_eq!(
            messages[0].payload,
            json!({"promiseId": "z8/promise", "state": "pending"})
        );
        let invocation = gateway.invocation.lock().unwrap().take().unwrap();
        assert_eq!(invocation.0, workspace_id);
        assert_eq!(invocation.1, flow_id);
        assert_eq!(invocation.2, trace_id);
        assert_eq!(invocation.3, node_id);
        assert_eq!(invocation.4.bearer_token_ref, "vault:token");
        assert_eq!(invocation.4.args, json!({"order": "42"}));
    }
}
