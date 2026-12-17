//! Execute typed script configurations through the API-owned isolated runner.

use crate::engine::{NodeExecutor, NodeExecutorFactory};
use crate::message::FlowMessage;
use crate::script::{ScriptGateway, ScriptNodeConfig};
use crate::utils::node_helpers::{error_output_with_context, resolve_template_value};
use crate::Z8Result;
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

pub struct ScriptNode {
    gateway: Arc<dyn ScriptGateway>,
    config: ScriptNodeConfig,
    workspace_id: Option<Uuid>,
}

impl ScriptNode {
    fn new(gateway: Arc<dyn ScriptGateway>) -> Self {
        Self {
            gateway,
            config: ScriptNodeConfig::default(),
            workspace_id: None,
        }
    }

    async fn run(&self, msg: FlowMessage) -> Vec<FlowMessage> {
        let Some(workspace_id) = self.workspace_id else {
            return error_output_with_context(
                &msg,
                "Script node is missing trusted workspace context",
                json!({ "language": self.config.language.as_str() }),
            );
        };
        let parameters = resolve_template_value(&self.config.parameters, &msg.payload);
        if let Err(error) = self.config.validate_runtime_parameters(&parameters) {
            return error_output_with_context(
                &msg,
                &error,
                json!({ "language": self.config.language.as_str() }),
            );
        }
        let result = self
            .gateway
            .run(
                workspace_id,
                self.config.language,
                &self.config.source,
                parameters,
                &self.config.secret_env,
                self.config.timeout_ms,
            )
            .await;
        match result {
            Ok(payload) => vec![msg.derive(msg.source_node, "output", payload)],
            Err(error) => error_output_with_context(
                &msg,
                &error,
                json!({ "language": self.config.language.as_str() }),
            ),
        }
    }
}

#[async_trait::async_trait]
impl NodeExecutor for ScriptNode {
    async fn process(&self, msg: FlowMessage) -> Z8Result<Vec<FlowMessage>> {
        Ok(self.run(msg).await)
    }

    async fn configure(&mut self, config: Value) -> Z8Result<()> {
        self.workspace_id = config
            .get("__z8_workspace")
            .and_then(Value::as_str)
            .and_then(|value| value.parse().ok());
        self.config = serde_json::from_value(config)
            .map_err(|_| crate::Z8Error::Internal("Script node config is invalid".into()))?;
        Ok(())
    }

    async fn validate(&self) -> Z8Result<()> {
        self.config.validate().map_err(crate::Z8Error::Internal)?;
        if self.workspace_id.is_none() {
            return Err(crate::Z8Error::Internal(
                "Script node is missing trusted workspace context".into(),
            ));
        }
        Ok(())
    }

    fn node_type(&self) -> &str {
        "script"
    }
}

pub struct ScriptNodeFactory {
    gateway: Arc<dyn ScriptGateway>,
}

impl ScriptNodeFactory {
    pub fn new(gateway: Arc<dyn ScriptGateway>) -> Self {
        Self { gateway }
    }
}

#[async_trait::async_trait]
impl NodeExecutorFactory for ScriptNodeFactory {
    async fn create(&self, config: Value) -> Z8Result<Box<dyn NodeExecutor>> {
        let mut node = ScriptNode::new(Arc::clone(&self.gateway));
        node.configure(config).await?;
        node.validate().await?;
        Ok(Box::new(node))
    }

    fn node_type(&self) -> &str {
        "script"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script::ScriptLanguage;
    use std::collections::BTreeMap;
    use tokio::sync::Mutex;

    type CapturedScriptCall = (
        Uuid,
        ScriptLanguage,
        String,
        Value,
        BTreeMap<String, String>,
        u64,
    );

    #[derive(Default)]
    struct FakeGateway {
        calls: Mutex<Vec<CapturedScriptCall>>,
    }

    #[async_trait::async_trait]
    impl ScriptGateway for FakeGateway {
        async fn run(
            &self,
            workspace_id: Uuid,
            language: ScriptLanguage,
            source: &str,
            parameters: Value,
            secret_refs: &BTreeMap<String, String>,
            timeout_ms: u64,
        ) -> Result<Value, String> {
            self.calls.lock().await.push((
                workspace_id,
                language,
                source.to_string(),
                parameters.clone(),
                secret_refs.clone(),
                timeout_ms,
            ));
            Ok(json!({ "echo": parameters }))
        }
    }

    fn config(workspace_id: Uuid) -> Value {
        json!({
            "language": "python",
            "source": "print('unused')",
            "parametersSchema": {
                "type": "object",
                "properties": {"name": {"type": "string"}},
                "required": ["name"],
                "additionalProperties": false
            },
            "parameters": {"name": "{payload.name}"},
            "secretEnv": {"API_TOKEN": "vault:service-token"},
            "timeoutMs": 1000,
            "__z8_workspace": workspace_id.to_string()
        })
    }

    #[tokio::test]
    async fn resolves_templates_and_passes_vault_references_unchanged() {
        let workspace_id = Uuid::now_v7();
        let gateway = Arc::new(FakeGateway::default());
        let factory = ScriptNodeFactory::new(gateway.clone());
        let node = factory.create(config(workspace_id)).await.unwrap();
        let source_node = Uuid::now_v7();
        let result = node
            .process(FlowMessage::new(
                source_node,
                "output",
                json!({ "payload": { "name": "Ada" } }),
                Uuid::now_v7(),
            ))
            .await
            .unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].source_port, "output");
        assert_eq!(result[0].payload, json!({ "echo": { "name": "Ada" } }));
        let calls = gateway.calls.lock().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, workspace_id);
        assert_eq!(calls[0].1, ScriptLanguage::Python);
        assert_eq!(calls[0].2, "print('unused')");
        assert_eq!(calls[0].3, json!({ "name": "Ada" }));
        assert_eq!(calls[0].4["API_TOKEN"], "vault:service-token");
        assert_eq!(calls[0].5, 1000);
    }

    #[tokio::test]
    async fn rejects_runtime_parameter_type_mismatch_before_gateway_call() {
        let workspace_id = Uuid::now_v7();
        let gateway = Arc::new(FakeGateway::default());
        let factory = ScriptNodeFactory::new(gateway.clone());
        let node = factory.create(config(workspace_id)).await.unwrap();
        let result = node
            .process(FlowMessage::new(
                Uuid::now_v7(),
                "output",
                json!({ "payload": { "name": 42 } }),
                Uuid::now_v7(),
            ))
            .await
            .unwrap();

        assert_eq!(result[0].source_port, "error");
        assert_eq!(gateway.calls.lock().await.len(), 0);
    }
}
