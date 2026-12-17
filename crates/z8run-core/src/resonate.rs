//! Resonate promise gateway contract used by the built-in node.
//!
//! The core crate owns the protocol-neutral request model; the API crate owns
//! workspace storage, vault access, and the Resonate HTTP transport.

use serde_json::Value;
use uuid::Uuid;

/// Input to a durable Resonate promise invocation.
#[derive(Debug, Clone)]
pub struct ResonateInvokeRequest {
    pub server_url: String,
    /// A workspace vault reference such as `vault:resonate-token`; never plaintext.
    pub bearer_token_ref: String,
    pub function: String,
    pub group: String,
    pub args: Value,
    pub timeout_ms: u64,
}

/// Public result of creating or reusing a Resonate promise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResonateInvokeResult {
    pub promise_id: String,
    pub state: String,
}

/// Storage- and transport-independent operations required by Resonate nodes.
#[async_trait::async_trait]
pub trait ResonateGateway: Send + Sync {
    async fn invoke(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        trace_id: Uuid,
        node_id: Uuid,
        request: ResonateInvokeRequest,
    ) -> Result<ResonateInvokeResult, String>;

    async fn register_child(
        &self,
        workspace_id: Uuid,
        parent_promise_id: &str,
        child_promise_id: &str,
    ) -> Result<(), String>;

    async fn resolve(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        promise_id: &str,
        state: &str,
        value: Value,
    ) -> Result<String, String>;
}
