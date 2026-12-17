//! Evaluates an immutable GoRules JDM decision on a node-owned local runtime.

use crate::engine::{NodeExecutor, NodeExecutorFactory};
use crate::error::{Z8Error, Z8Result};
use crate::message::FlowMessage;
use crate::utils::node_helpers::resolve_template_value;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;
use zen_engine::{model::DecisionContent, Decision, DecisionEngine, Variable};

const MAX_DECISION_BYTES: usize = 256 * 1024;
const CONFIGURATION_ERROR: &str = "ZEN decision configuration is invalid";
const EVALUATION_ERROR: &str = "ZEN decision evaluation failed";
const RUNTIME_ERROR: &str = "ZEN decision runtime is unavailable";
const INVALID_JDM: &str = "ZEN decision must be valid JDM JSON no larger than 256 KiB";
const INVALID_CONTEXT: &str = "ZEN decision context must be valid JSON";

/// Validates the decision and optional context stored in a canvas node.
///
/// Errors are static so callers never echo decision or context contents back to users.
pub fn validate_zen_decision_config(config: &Value) -> Result<(), &'static str> {
    let decision = decision_json(config)?;
    context_template(config.get("context"))?;
    compile_decision(decision).map(|_| ())
}

fn decision_json(config: &Value) -> Result<Value, &'static str> {
    let Some(value) = config.get("decision") else {
        return Err(INVALID_JDM);
    };

    match value {
        Value::String(raw) => {
            if raw.len() > MAX_DECISION_BYTES {
                return Err(INVALID_JDM);
            }
            serde_json::from_str(raw).map_err(|_| INVALID_JDM)
        }
        Value::Object(_) => {
            let encoded = serde_json::to_vec(value).map_err(|_| INVALID_JDM)?;
            if encoded.len() > MAX_DECISION_BYTES {
                return Err(INVALID_JDM);
            }
            Ok(value.clone())
        }
        _ => Err(INVALID_JDM),
    }
}

fn context_template(value: Option<&Value>) -> Result<Option<Value>, &'static str> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) if raw.trim().is_empty() => Ok(None),
        Some(Value::String(raw)) => serde_json::from_str(raw)
            .map(Some)
            .map_err(|_| INVALID_CONTEXT),
        Some(value) => Ok(Some(value.clone())),
    }
}

fn compile_decision(value: Value) -> Result<Decision, &'static str> {
    let content: DecisionContent = serde_json::from_value(value).map_err(|_| INVALID_JDM)?;
    let engine = DecisionEngine::default();
    let mut decision = engine
        .create_decision(Arc::new(content))
        .map_err(|_| INVALID_JDM)?;
    decision.compile();
    decision.validate().map_err(|_| INVALID_JDM)?;
    Ok(decision)
}

fn error_message(source_node: Uuid, trace_id: Uuid, error: &str) -> FlowMessage {
    FlowMessage::new(source_node, "error", json!({"error": error}), trace_id)
}

enum WorkerCommand {
    Configure {
        decision: Value,
        reply: oneshot::Sender<bool>,
    },
    Evaluate {
        context: Value,
        reply: oneshot::Sender<Result<Value, ()>>,
    },
}

pub struct ZenDecisionNode {
    context: Option<Value>,
    worker: Option<mpsc::Sender<WorkerCommand>>,
    config_error: Option<&'static str>,
}

impl ZenDecisionNode {
    fn new() -> Self {
        Self {
            context: None,
            worker: None,
            config_error: None,
        }
    }
}

#[async_trait::async_trait]
impl NodeExecutor for ZenDecisionNode {
    async fn process(&self, msg: FlowMessage) -> Z8Result<Vec<FlowMessage>> {
        if let Some(error) = self.config_error {
            return Ok(vec![error_message(msg.source_node, msg.trace_id, error)]);
        }

        let source_node = msg.source_node;
        let trace_id = msg.trace_id;
        let input = msg.payload;
        let Some(worker) = self.worker.as_ref() else {
            return Ok(vec![error_message(source_node, trace_id, RUNTIME_ERROR)]);
        };
        let context = self
            .context
            .as_ref()
            .map(|template| resolve_template_value(template, &input))
            .unwrap_or(input);
        let (reply, result) = oneshot::channel();
        if worker
            .send(WorkerCommand::Evaluate { context, reply })
            .await
            .is_err()
        {
            return Ok(vec![error_message(source_node, trace_id, RUNTIME_ERROR)]);
        }

        match result.await {
            Ok(Ok(value)) => Ok(vec![FlowMessage::new(
                source_node,
                "output",
                value,
                trace_id,
            )]),
            _ => Ok(vec![error_message(source_node, trace_id, EVALUATION_ERROR)]),
        }
    }

    async fn configure(&mut self, config: Value) -> Z8Result<()> {
        self.worker = None;
        self.config_error = None;
        self.context = None;
        self.context = match context_template(config.get("context")) {
            Ok(context) => context,
            Err(error) => {
                self.config_error = Some(error);
                return Ok(());
            }
        };
        let decision = match decision_json(&config) {
            Ok(decision) => decision,
            Err(error) => {
                self.config_error = Some(error);
                return Ok(());
            }
        };

        let worker = match spawn_decision_worker() {
            Ok(worker) => worker,
            Err(_) => {
                self.config_error = Some(RUNTIME_ERROR);
                return Ok(());
            }
        };
        let (reply, configured) = oneshot::channel();
        if worker
            .send(WorkerCommand::Configure { decision, reply })
            .await
            .is_err()
        {
            self.config_error = Some(RUNTIME_ERROR);
            return Ok(());
        }
        match configured.await {
            Ok(true) => self.worker = Some(worker),
            Ok(false) => self.config_error = Some(CONFIGURATION_ERROR),
            Err(_) => self.config_error = Some(RUNTIME_ERROR),
        }
        Ok(())
    }

    async fn validate(&self) -> Z8Result<()> {
        if self.config_error.is_some() || self.worker.is_none() {
            return Err(Z8Error::Internal(
                self.config_error.unwrap_or(RUNTIME_ERROR).into(),
            ));
        }
        Ok(())
    }

    fn node_type(&self) -> &str {
        "zen_decision"
    }
}

fn spawn_decision_worker() -> std::io::Result<mpsc::Sender<WorkerCommand>> {
    let (sender, receiver) = mpsc::channel(1);
    std::thread::Builder::new()
        .name("z8run-zen-decision".into())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            let local = tokio::task::LocalSet::new();
            local.block_on(&runtime, decision_worker(receiver));
        })?;
    Ok(sender)
}

async fn decision_worker(mut receiver: mpsc::Receiver<WorkerCommand>) {
    let mut decision = None;
    while let Some(command) = receiver.recv().await {
        match command {
            WorkerCommand::Configure {
                decision: content,
                reply,
            } => {
                if reply.is_closed() {
                    continue;
                }
                let compiled = compile_decision(content);
                let configured = compiled.is_ok();
                decision = compiled.ok();
                let _ = reply.send(configured);
            }
            WorkerCommand::Evaluate { context, mut reply } => {
                let result = match (decision.as_ref(), Variable::try_from_value(context)) {
                    (Some(decision), Ok(context)) => {
                        let evaluation = decision.evaluate(context);
                        tokio::pin!(evaluation);
                        tokio::select! {
                            biased;
                            result = &mut evaluation => result
                                .map(|response| response.result.to_value())
                                .map_err(|_| ()),
                            _ = reply.closed() => return,
                        }
                    }
                    _ => Err(()),
                };
                let _ = reply.send(result);
            }
        }
    }
}

pub struct ZenDecisionNodeFactory;

#[async_trait::async_trait]
impl NodeExecutorFactory for ZenDecisionNodeFactory {
    async fn create(&self, config: Value) -> Z8Result<Box<dyn NodeExecutor>> {
        let mut node = ZenDecisionNode::new();
        node.configure(config).await?;
        Ok(Box::new(node))
    }

    fn node_type(&self) -> &str {
        "zen_decision"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use uuid::Uuid;

    const DECISION: &str = r#"{
      "nodes": [
        {"id":"115975ef-2f43-4e22-b553-0da6f4cc7f68","type":"inputNode","position":{"x":0,"y":0},"name":"request"},
        {"id":"138b3b11-ff46-450f-9704-3f3c712067b2","type":"expressionNode","position":{"x":1,"y":0},"name":"increment","content":{"expressions":[{"id":"rowsPlusOne","key":"rowsPlusOne","value":"rows + 1"}]}},
        {"id":"db8797b1-bcc1-4fbf-a5d8-e7d43a181d5e","type":"outputNode","position":{"x":2,"y":0},"name":"response"}
      ],
      "edges": [
        {"id":"05740fa7-3755-4756-b85e-bc1af2f6773b","sourceId":"115975ef-2f43-4e22-b553-0da6f4cc7f68","type":"edge","targetId":"138b3b11-ff46-450f-9704-3f3c712067b2"},
        {"id":"5d89c1d6-e894-4e8a-bd13-22368c2a6bc7","sourceId":"138b3b11-ff46-450f-9704-3f3c712067b2","type":"edge","targetId":"db8797b1-bcc1-4fbf-a5d8-e7d43a181d5e"}
      ]
    }"#;

    async fn process(decision: &str, context: Option<Value>, payload: Value) -> Vec<FlowMessage> {
        let mut config = json!({"decision": decision});
        if let Some(context) = context {
            config["context"] = context;
        }
        let executor = ZenDecisionNodeFactory.create(config).await.unwrap();
        executor
            .process(FlowMessage::new(
                Uuid::new_v4(),
                "input",
                payload,
                Uuid::new_v4(),
            ))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn evaluates_jdm_with_the_incoming_payload_as_context() {
        let output = process(DECISION, None, json!({"rows": 10})).await;

        assert_eq!(output.len(), 1);
        assert_eq!(output[0].source_port, "output");
        assert_eq!(output[0].payload["rowsPlusOne"], 11);
    }

    #[tokio::test]
    async fn reuses_the_compiled_decision_for_multiple_messages() {
        let executor = ZenDecisionNodeFactory
            .create(json!({"decision": DECISION}))
            .await
            .unwrap();

        for rows in [10, 20] {
            let output = executor
                .process(FlowMessage::new(
                    Uuid::new_v4(),
                    "input",
                    json!({"rows": rows}),
                    Uuid::new_v4(),
                ))
                .await
                .unwrap();
            assert_eq!(output[0].source_port, "output");
            assert_eq!(output[0].payload["rowsPlusOne"], rows + 1);
        }
    }

    #[tokio::test]
    async fn resolves_a_context_template_before_evaluation() {
        let output = process(
            DECISION,
            Some(json!(r#"{"rows":"{record.count}"}"#)),
            json!({"record": {"count": 10}}),
        )
        .await;

        assert_eq!(output.len(), 1);
        assert_eq!(output[0].source_port, "output");
        assert_eq!(output[0].payload["rowsPlusOne"], 11);
    }

    #[tokio::test]
    async fn invalid_jdm_and_missing_input_use_the_error_port() {
        let invalid = process("{", None, json!({"rows": 10})).await;
        assert_eq!(invalid[0].source_port, "error");
        assert_eq!(invalid[0].payload, json!({"error": INVALID_JDM}));

        let missing = process(DECISION, None, json!({"other": 10})).await;
        assert_eq!(missing[0].source_port, "error");
        assert_eq!(missing[0].payload, json!({"error": EVALUATION_ERROR}));
    }

    #[test]
    fn validates_jdm_size_and_context_json() {
        let oversized = json!({"decision": " ".repeat(MAX_DECISION_BYTES + 1)});
        assert_eq!(validate_zen_decision_config(&oversized), Err(INVALID_JDM));
        assert_eq!(
            validate_zen_decision_config(&json!({"decision": DECISION, "context": "{"})),
            Err(INVALID_CONTEXT)
        );
    }
}
