//! Launch a pinned Flyte 2 task through the API-owned durable run gateway.

use crate::configure_fields;
use crate::engine::{NodeExecutor, NodeExecutorFactory, NodeProcessResult};
use crate::error::Z8Result;
use crate::flyte2::{Flyte2CreateRequest, Flyte2Gateway, FlyteRunOutcome, FlyteRunResult};
use crate::message::FlowMessage;
use crate::utils::node_helpers::{error_output_with_context, resolve_template_value};
use chrono::{Duration, Utc};
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

const MAX_POLL_SECONDS: u32 = 300;
const MAX_WAIT_HOURS: u32 = 168;

/// Validates the public flow-stored configuration; trusted IDs are added by the API.
pub fn validate_flyte2_config(config: &Value) -> Result<(), String> {
    let config = config
        .as_object()
        .ok_or_else(|| "Flyte 2 node config must be a JSON object".to_string())?;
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
        return Err("Flyte 2 bearerToken must be a workspace vault reference".into());
    }
    for field in ["org", "project", "domain", "taskName", "taskVersion"] {
        let value = config
            .get(field)
            .and_then(Value::as_str)
            .unwrap_or_default();
        let max_len = if field == "taskName" { 255 } else { 63 };
        if value.trim().is_empty() || value.len() > max_len {
            return Err(format!(
                "Flyte 2 {field} must contain 1 to {max_len} characters"
            ));
        }
    }
    if config
        .get("inputs")
        .is_some_and(|inputs| !inputs.is_object())
    {
        return Err("Flyte 2 inputs must be a JSON object".into());
    }
    crate::flyte2::inputs_to_literals(
        config
            .get("inputs")
            .unwrap_or(&Value::Object(Default::default())),
    )?;
    let poll_seconds = config
        .get("pollSeconds")
        .map(|value| {
            value
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .ok_or_else(|| "Flyte 2 pollSeconds must be an integer".to_string())
        })
        .transpose()?
        .unwrap_or(5);
    if !(1..=MAX_POLL_SECONDS).contains(&poll_seconds) {
        return Err(format!(
            "Flyte 2 pollSeconds must be between 1 and {MAX_POLL_SECONDS}"
        ));
    }
    let max_wait_hours = config
        .get("maxWaitHours")
        .map(|value| {
            value
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .ok_or_else(|| "Flyte 2 maxWaitHours must be an integer".to_string())
        })
        .transpose()?
        .unwrap_or(24);
    if !(1..=MAX_WAIT_HOURS).contains(&max_wait_hours) {
        return Err(format!(
            "Flyte 2 maxWaitHours must be between 1 and {MAX_WAIT_HOURS}"
        ));
    }
    Ok(())
}

pub struct Flyte2Node {
    gateway: Arc<dyn Flyte2Gateway>,
    server_url: String,
    bearer_token: String,
    org: String,
    project: String,
    domain: String,
    task_name: String,
    task_version: String,
    inputs: Value,
    wait_for_completion: bool,
    poll_seconds: u64,
    max_wait_hours: u64,
    workspace_id: Option<Uuid>,
    flow_id: Option<Uuid>,
    node_id: Option<Uuid>,
}

impl Flyte2Node {
    fn new(gateway: Arc<dyn Flyte2Gateway>) -> Self {
        Self {
            gateway,
            server_url: String::new(),
            bearer_token: String::new(),
            org: String::new(),
            project: String::new(),
            domain: String::new(),
            task_name: String::new(),
            task_version: String::new(),
            inputs: json!({}),
            wait_for_completion: true,
            poll_seconds: 5,
            max_wait_hours: 24,
            workspace_id: None,
            flow_id: None,
            node_id: None,
        }
    }

    async fn run(&self, msg: FlowMessage) -> NodeProcessResult {
        let (Some(workspace_id), Some(flow_id), Some(node_id)) =
            (self.workspace_id, self.flow_id, self.node_id)
        else {
            return NodeProcessResult::Continue(error_output_with_context(
                &msg,
                "Flyte 2 node is missing trusted execution context",
                json!({}),
            ));
        };
        let inputs = resolve_template_value(&self.inputs, &msg.payload);
        let request = Flyte2CreateRequest {
            server_url: self.server_url.clone(),
            bearer_token_ref: self.bearer_token.clone(),
            org: self.org.clone(),
            project: self.project.clone(),
            domain: self.domain.clone(),
            task_name: self.task_name.clone(),
            task_version: self.task_version.clone(),
            inputs,
            poll_seconds: self.poll_seconds as u32,
            max_wait_hours: self.max_wait_hours as u32,
        };
        let result = self
            .gateway
            .create_run(workspace_id, flow_id, msg.trace_id, node_id, request)
            .await;
        match result {
            Ok(result)
                if result.outcome == FlyteRunOutcome::Pending && self.wait_for_completion =>
            {
                NodeProcessResult::Suspend {
                    token: json!({
                        "run_id": result.run_id,
                        "poll_seconds": result.poll_seconds,
                        "max_wait_at": result.max_wait_at,
                        "next_poll_at": (Utc::now()
                            + Duration::seconds(result.poll_seconds as i64))
                        .to_rfc3339(),
                    }),
                    input: msg,
                }
            }
            Ok(result) if result.outcome == FlyteRunOutcome::Succeeded => {
                NodeProcessResult::Continue(vec![run_output(&msg, node_id, &result)])
            }
            Ok(result) if result.outcome == FlyteRunOutcome::Pending => {
                NodeProcessResult::Continue(vec![run_output(&msg, node_id, &result)])
            }
            Ok(result) => NodeProcessResult::Continue(error_output_with_context(
                &msg,
                if result.outcome == FlyteRunOutcome::Indeterminate {
                    "Flyte 2 run is indeterminate and requires reconciliation"
                } else {
                    "Flyte 2 task failed"
                },
                json!({ "run_id": result.run_id, "phase": result.phase }),
            )),
            Err(error) => {
                NodeProcessResult::Continue(error_output_with_context(&msg, &error, json!({})))
            }
        }
    }
}

fn run_output(msg: &FlowMessage, node_id: Uuid, result: &FlyteRunResult) -> FlowMessage {
    let mut payload = json!({ "run_id": result.run_id, "phase": result.phase });
    if let Some(output_uri) = &result.output_uri {
        payload["output_uri"] = Value::String(output_uri.clone());
    }
    msg.derive(node_id, "output", payload)
}

/// Builds the graph outputs for a remote run that completed after suspension.
pub fn resume_output_messages(
    input: &FlowMessage,
    node_id: Uuid,
    result: &FlyteRunResult,
) -> Vec<FlowMessage> {
    match result.outcome {
        FlyteRunOutcome::Succeeded => vec![run_output(input, node_id, result)],
        FlyteRunOutcome::Failed if result.phase == "MAX_WAIT_EXCEEDED" => {
            error_output_with_context(
                input,
                "Flyte 2 run exceeded maxWaitHours",
                json!({ "run_id": result.run_id, "phase": result.phase }),
            )
        }
        FlyteRunOutcome::Failed => error_output_with_context(
            input,
            "Flyte 2 task failed",
            json!({ "run_id": result.run_id, "phase": result.phase }),
        ),
        FlyteRunOutcome::Indeterminate => error_output_with_context(
            input,
            "Flyte 2 run is indeterminate and requires reconciliation",
            json!({ "run_id": result.run_id, "phase": result.phase }),
        ),
        FlyteRunOutcome::Pending => Vec::new(),
    }
}

#[async_trait::async_trait]
impl NodeExecutor for Flyte2Node {
    async fn process(&self, msg: FlowMessage) -> Z8Result<Vec<FlowMessage>> {
        let original = msg.clone();
        Ok(match self.run(msg).await {
            NodeProcessResult::Continue(outputs) => outputs,
            NodeProcessResult::Suspend { token, .. } => error_output_with_context(
                &original,
                "Flyte 2 wait requires a durable flow execution",
                token,
            ),
        })
    }

    async fn process_with_control(&self, msg: FlowMessage) -> Z8Result<NodeProcessResult> {
        Ok(self.run(msg).await)
    }

    async fn configure(&mut self, config: Value) -> Z8Result<()> {
        configure_fields!(config, self,
            "serverUrl" => server_url: str,
            "bearerToken" => bearer_token: str,
            "org" => org: str,
            "project" => project: str,
            "domain" => domain: str,
            "taskName" => task_name: str,
            "taskVersion" => task_version: str,
            "inputs" => inputs: value,
            "waitForCompletion" => wait_for_completion: bool,
            "pollSeconds" => poll_seconds: u64,
            "maxWaitHours" => max_wait_hours: u64,
        );

        self.workspace_id = config_uuid(&config, "__z8_workspace");
        self.flow_id = config_uuid(&config, "__z8_flow");
        self.node_id = config_uuid(&config, "__z8_node");
        Ok(())
    }

    async fn validate(&self) -> Z8Result<()> {
        validate_flyte2_config(&json!({
            "serverUrl": self.server_url,
            "bearerToken": self.bearer_token,
            "org": self.org,
            "project": self.project,
            "domain": self.domain,
            "taskName": self.task_name,
            "taskVersion": self.task_version,
            "inputs": self.inputs,
            "pollSeconds": self.poll_seconds,
            "maxWaitHours": self.max_wait_hours,
        }))
        .map_err(crate::Z8Error::Internal)?;
        if self.workspace_id.is_none() || self.flow_id.is_none() || self.node_id.is_none() {
            return Err(crate::Z8Error::Internal(
                "Flyte 2 node is missing trusted execution context".into(),
            ));
        }
        Ok(())
    }

    fn node_type(&self) -> &str {
        "flyte2"
    }
}

pub struct Flyte2NodeFactory {
    gateway: Arc<dyn Flyte2Gateway>,
}

impl Flyte2NodeFactory {
    pub fn new(gateway: Arc<dyn Flyte2Gateway>) -> Self {
        Self { gateway }
    }
}

#[async_trait::async_trait]
impl NodeExecutorFactory for Flyte2NodeFactory {
    async fn create(&self, config: Value) -> Z8Result<Box<dyn NodeExecutor>> {
        let mut node = Flyte2Node::new(Arc::clone(&self.gateway));
        node.configure(config).await?;
        node.validate().await?;
        Ok(Box::new(node))
    }

    fn node_type(&self) -> &str {
        "flyte2"
    }
}

fn config_uuid(config: &Value, key: &str) -> Option<Uuid> {
    config.get(key)?.as_str()?.parse().ok()
}

fn validate_server_url(raw: &str) -> Result<(), String> {
    let url = url::Url::parse(raw)
        .map_err(|_| "Flyte 2 serverUrl must be an absolute HTTP(S) origin".to_string())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
    {
        return Err("Flyte 2 serverUrl must be an absolute HTTP(S) origin".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    type RecordedCreateRun = (Uuid, Uuid, Uuid, Uuid, Flyte2CreateRequest);

    #[derive(Clone)]
    struct MockGateway {
        calls: Arc<Mutex<Vec<RecordedCreateRun>>>,
        result: FlyteRunResult,
    }

    #[async_trait::async_trait]
    impl Flyte2Gateway for MockGateway {
        async fn create_run(
            &self,
            workspace_id: Uuid,
            flow_id: Uuid,
            trace_id: Uuid,
            node_id: Uuid,
            request: Flyte2CreateRequest,
        ) -> Result<FlyteRunResult, String> {
            self.calls
                .lock()
                .unwrap()
                .push((workspace_id, flow_id, trace_id, node_id, request));
            Ok(self.result.clone())
        }

        async fn get_run_details(
            &self,
            _workspace_id: Uuid,
            _run_id: &str,
        ) -> Result<FlyteRunResult, String> {
            Err("not used by this test".into())
        }
    }

    #[test]
    fn config_requires_vault_auth_origin_and_scalar_inputs() {
        let valid = serde_json::json!({
            "serverUrl": "https://flyte.example.test",
            "bearerToken": "vault:flyte-token",
            "org": "acme",
            "project": "analytics",
            "domain": "development",
            "taskName": "summarize",
            "taskVersion": "v3",
            "inputs": {"count": 3},
            "pollSeconds": 5,
            "maxWaitHours": 24
        });
        assert!(validate_flyte2_config(&valid).is_ok());

        for server_url in [
            "ftp://flyte.example.test",
            "https://user:password@flyte.example.test",
            "https://flyte.example.test/api",
            "https://flyte.example.test?tenant=other",
            "https://flyte.example.test/#fragment",
        ] {
            let mut config = valid.clone();
            config["serverUrl"] = serde_json::Value::String(server_url.into());
            assert!(validate_flyte2_config(&config).is_err(), "{server_url}");
        }

        let mut config = valid.clone();
        config["bearerToken"] = serde_json::Value::String("raw-token".into());
        assert!(validate_flyte2_config(&config).is_err());
        config = valid.clone();
        config["inputs"] = serde_json::json!({"nested": {"value": true}});
        assert!(validate_flyte2_config(&config).is_err());
        config = valid.clone();
        config["pollSeconds"] = serde_json::json!(301);
        assert!(validate_flyte2_config(&config).is_err());
        config["pollSeconds"] = serde_json::json!(5);
        config["maxWaitHours"] = serde_json::json!(169);
        assert!(validate_flyte2_config(&config).is_err());
    }

    #[tokio::test]
    async fn pending_run_suspends_with_trusted_identity_and_templated_inputs() {
        let workspace_id = Uuid::now_v7();
        let flow_id = Uuid::now_v7();
        let node_id = Uuid::now_v7();
        let trace_id = Uuid::now_v7();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let gateway = Arc::new(MockGateway {
            calls: Arc::clone(&calls),
            result: FlyteRunResult {
                run_id: "z8-test-run".into(),
                phase: "ACTION_PHASE_QUEUED".into(),
                outcome: FlyteRunOutcome::Pending,
                output_uri: None,
                poll_seconds: 5,
                max_wait_at: Utc::now() + Duration::hours(24),
            },
        });
        let factory = Flyte2NodeFactory::new(gateway);
        let executor = factory
            .create(serde_json::json!({
                "__z8_workspace": workspace_id.to_string(),
                "__z8_flow": flow_id.to_string(),
                "__z8_node": node_id.to_string(),
                "serverUrl": "https://flyte.example.test",
                "bearerToken": "vault:flyte-token",
                "org": "acme",
                "project": "analytics",
                "domain": "development",
                "taskName": "summarize",
                "taskVersion": "v3",
                "inputs": {"orderId": "{payload.id}"},
                "waitForCompletion": true,
                "pollSeconds": 5,
                "maxWaitHours": 24
            }))
            .await
            .unwrap();
        let input = FlowMessage::new(
            node_id,
            "input",
            serde_json::json!({"payload": {"id": "order-7"}}),
            trace_id,
        );
        let input_id = input.id;

        let result = executor.process_with_control(input).await.unwrap();
        let NodeProcessResult::Suspend { token, input } = result else {
            panic!("pending Flyte run must suspend a durable execution");
        };
        assert_eq!(input.id, input_id);
        assert_eq!(token["run_id"], "z8-test-run");
        assert_eq!(token["poll_seconds"], 5);
        let call = calls.lock().unwrap().pop().unwrap();
        assert_eq!(call.0, workspace_id);
        assert_eq!(call.1, flow_id);
        assert_eq!(call.2, trace_id);
        assert_eq!(call.3, node_id);
        assert_eq!(call.4.bearer_token_ref, "vault:flyte-token");
        assert_eq!(call.4.inputs, serde_json::json!({"orderId": "order-7"}));
    }
}
