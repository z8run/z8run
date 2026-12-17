//! Flyte 2 run gateway contract used by the built-in node.
//!
//! Core owns the node-facing request/result types; the API owns transport,
//! workspace vault access, and durable run reconciliation.

use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct Flyte2CreateRequest {
    pub server_url: String,
    /// Workspace vault reference such as `vault:flyte-token`; never plaintext.
    pub bearer_token_ref: String,
    pub org: String,
    pub project: String,
    pub domain: String,
    pub task_name: String,
    pub task_version: String,
    pub inputs: Value,
    pub poll_seconds: u32,
    pub max_wait_hours: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlyteRunOutcome {
    Pending,
    Succeeded,
    Failed,
    Indeterminate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlyteRunResult {
    pub run_id: String,
    /// Flyte's phase enum name, retained for user-visible status and recovery.
    pub phase: String,
    pub outcome: FlyteRunOutcome,
    pub output_uri: Option<String>,
    pub poll_seconds: u32,
    pub max_wait_at: DateTime<Utc>,
}

#[async_trait::async_trait]
pub trait Flyte2Gateway: Send + Sync {
    async fn create_run(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        trace_id: Uuid,
        node_id: Uuid,
        request: Flyte2CreateRequest,
    ) -> Result<FlyteRunResult, String>;

    async fn get_run_details(
        &self,
        workspace_id: Uuid,
        run_id: &str,
    ) -> Result<FlyteRunResult, String>;
}

/// Converts scalar JSON inputs to Flyte 2's inline Literal JSON. Integer
/// values use the protobuf JSON int64 string representation.
pub fn inputs_to_literals(inputs: &Value) -> Result<Vec<Value>, String> {
    let object = inputs
        .as_object()
        .ok_or_else(|| "Flyte inputs must be a JSON object".to_string())?;
    object
        .iter()
        .map(|(name, value)| {
            if name.is_empty() || name.len() > 255 {
                return Err("Flyte input names must contain 1 to 255 characters".into());
            }
            let primitive = match value {
                Value::String(value) => serde_json::json!({ "stringValue": value }),
                Value::Bool(value) => serde_json::json!({ "booleanValue": value }),
                Value::Number(number) if number.as_i64().is_some() => {
                    serde_json::json!({ "integerValue": number.as_i64().unwrap().to_string() })
                }
                Value::Number(number) if number.is_f64() => {
                    let value = number
                        .as_f64()
                        .filter(|value| value.is_finite())
                        .ok_or_else(|| "Flyte float inputs must be finite".to_string())?;
                    serde_json::json!({ "floatValue": value })
                }
                _ => {
                    return Err(format!(
                        "Flyte input '{name}' must be a string, int64, finite float, or boolean"
                    ));
                }
            };
            Ok(serde_json::json!({
                "name": name,
                "value": { "scalar": { "primitive": primitive } }
            }))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn inputs_are_typed_and_int64_uses_json_string_encoding() {
        let literals = inputs_to_literals(&json!({
            "text": "hello",
            "count": i64::MAX,
            "ratio": 1.25,
            "enabled": true,
        }))
        .unwrap();

        assert_eq!(
            literals,
            vec![
                json!({"name":"count","value":{"scalar":{"primitive":{"integerValue":i64::MAX.to_string()}}}}),
                json!({"name":"enabled","value":{"scalar":{"primitive":{"booleanValue":true}}}}),
                json!({"name":"ratio","value":{"scalar":{"primitive":{"floatValue":1.25}}}}),
                json!({"name":"text","value":{"scalar":{"primitive":{"stringValue":"hello"}}}}),
            ]
        );
    }

    #[test]
    fn inputs_reject_null_structured_and_out_of_range_values() {
        for inputs in [
            json!({"value": null}),
            json!({"value": [1, 2]}),
            json!({"value": {"nested": true}}),
            json!({"value": u64::MAX}),
        ] {
            assert!(inputs_to_literals(&inputs).is_err());
        }
        assert!(inputs_to_literals(&json!([])).is_err());
    }
}
