//! Flow execution engine.
//!
//! Receives a flow, compiles it into an execution plan,
//! and orchestrates concurrent node execution using Tokio.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, oneshot, Notify, RwLock};
use tracing::{debug, error, info, instrument, warn};
use uuid::Uuid;

use crate::error::{Z8Error, Z8Result};
use crate::flow::{Flow, FlowStatus};
use crate::message::FlowMessage;
use crate::scheduler::ExecutionPlan;

/// Result of one node invocation. A suspension has made a durable external
/// request but has not produced graph outputs yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeProcessResult {
    Continue(Vec<FlowMessage>),
    Suspend {
        token: serde_json::Value,
        input: FlowMessage,
    },
}

/// Terminal result of an awaited flow execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionOutcome {
    Completed,
    Failed(String),
    Stopped,
    Suspended(FlowExecutionCheckpoint),
}

/// Serializable state at a completed graph-step boundary.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct FlowExecutionCheckpoint {
    /// The first step not yet executed.
    pub next_step: usize,
    /// Messages already emitted by completed nodes, addressed to downstream nodes.
    pub pending_messages: Vec<PendingFlowMessage>,
    /// External node calls whose outputs have not yet been resolved.
    pub suspended: Vec<SuspendedNodeInvocation>,
    /// Nodes whose external calls resolved since the previous execution step.
    #[serde(default)]
    pub resolved_external_nodes: Vec<Uuid>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct PendingFlowMessage {
    pub target_node_id: Uuid,
    pub message: FlowMessage,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct SuspendedNodeInvocation {
    pub node_id: Uuid,
    pub input: FlowMessage,
    pub token: serde_json::Value,
}

struct PlanExecutionOptions<'a> {
    supports_suspension: bool,
    checkpoint: Option<&'a FlowExecutionCheckpoint>,
}

impl FlowExecutionCheckpoint {
    /// Resolves one external call and queues its outputs for the next step.
    pub fn resolve_suspension(
        &mut self,
        flow: &Flow,
        node_id: Uuid,
        input_message_id: Uuid,
        outputs: Vec<FlowMessage>,
    ) -> bool {
        let Some(index) = self
            .suspended
            .iter()
            .position(|call| call.node_id == node_id && call.input.id == input_message_id)
        else {
            return false;
        };
        self.suspended.remove(index);
        if !self.suspended.iter().any(|call| call.node_id == node_id)
            && !self.resolved_external_nodes.contains(&node_id)
        {
            self.resolved_external_nodes.push(node_id);
            self.resolved_external_nodes.sort_unstable();
        }
        let outgoing = flow.outgoing_edges(node_id);
        for message in outputs {
            for edge in &outgoing {
                if message.source_port == edge.from_port || outgoing.len() == 1 {
                    self.pending_messages.push(PendingFlowMessage {
                        target_node_id: edge.to_node,
                        message: message.clone(),
                    });
                }
            }
        }
        true
    }
}

/// Event emitted by the engine during execution.
#[derive(Debug, Clone)]
pub enum EngineEvent {
    /// A flow started executing.
    FlowStarted { flow_id: Uuid, trace_id: Uuid },
    /// A node started processing.
    NodeStarted { flow_id: Uuid, node_id: Uuid },
    /// A node finished processing.
    NodeCompleted {
        flow_id: Uuid,
        node_id: Uuid,
        duration_us: u64,
        /// Truncated output payload for UI display (first output message).
        output_preview: Option<serde_json::Value>,
    },

    /// A node invocation is waiting for an external operation to finish.
    NodeWaitingExternal { flow_id: Uuid, node_id: Uuid },
    /// An external node invocation resolved and its flow is resuming.
    NodeExternalResolved { flow_id: Uuid, node_id: Uuid },
    /// A node was skipped (received no message in a conditional branch).
    NodeSkipped { flow_id: Uuid, node_id: Uuid },
    /// A node failed.
    NodeError {
        flow_id: Uuid,
        node_id: Uuid,
        error: String,
    },
    /// A message was sent between nodes.
    MessageSent {
        flow_id: Uuid,
        from_node: Uuid,
        to_node: Uuid,
        message_id: Uuid,
        /// Truncated payload for UI display.
        payload_preview: Option<serde_json::Value>,
    },
    /// A streaming chunk from a node (e.g., LLM token).
    StreamChunk {
        flow_id: Uuid,
        node_id: Uuid,
        chunk: String,
        /// Whether this is the final chunk.
        done: bool,
    },
    /// A flow completed execution.
    FlowCompleted {
        flow_id: Uuid,
        trace_id: Uuid,
        duration_ms: u64,
    },
    /// A flow failed.
    FlowError {
        flow_id: Uuid,
        trace_id: Uuid,
        error: String,
    },
    /// An execution was cancelled (flow stopped, or its caller gave up, e.g.
    /// a webhook timeout). Terminal, like `FlowCompleted` and `FlowError`.
    FlowStopped {
        flow_id: Uuid,
        trace_id: Uuid,
        duration_ms: u64,
    },
}

impl EngineEvent {
    /// Returns the id of the flow this event belongs to.
    ///
    /// Used to route events to the right client (e.g. per-user WebSocket
    /// filtering) without matching every variant at the call site.
    pub fn flow_id(&self) -> Uuid {
        match self {
            EngineEvent::FlowStarted { flow_id, .. }
            | EngineEvent::NodeStarted { flow_id, .. }
            | EngineEvent::NodeCompleted { flow_id, .. }
            | EngineEvent::NodeWaitingExternal { flow_id, .. }
            | EngineEvent::NodeExternalResolved { flow_id, .. }
            | EngineEvent::NodeSkipped { flow_id, .. }
            | EngineEvent::NodeError { flow_id, .. }
            | EngineEvent::MessageSent { flow_id, .. }
            | EngineEvent::StreamChunk { flow_id, .. }
            | EngineEvent::FlowCompleted { flow_id, .. }
            | EngineEvent::FlowError { flow_id, .. }
            | EngineEvent::FlowStopped { flow_id, .. } => *flow_id,
        }
    }
}

/// Trait implemented by all executable nodes.
/// Native nodes implement it directly;
/// WASM nodes implement it via the z8run-runtime.
#[async_trait::async_trait]
pub trait NodeExecutor: Send + Sync {
    /// Processes a message and returns zero or more output messages.
    async fn process(&self, msg: FlowMessage) -> Z8Result<Vec<FlowMessage>>;
    /// Processes a message that may suspend at a durable external boundary.
    /// Existing nodes keep their ordinary output behavior by default.
    async fn process_with_control(&self, msg: FlowMessage) -> Z8Result<NodeProcessResult> {
        self.process(msg).await.map(NodeProcessResult::Continue)
    }

    /// Initializes the node with its configuration.
    async fn configure(&mut self, config: serde_json::Value) -> Z8Result<()>;

    /// Validates the configuration before execution.
    async fn validate(&self) -> Z8Result<()>;

    /// Cleanup when stopping the node.
    async fn shutdown(&self) -> Z8Result<()> {
        Ok(())
    }

    /// Optionally provides an event emitter for streaming.
    /// Default implementation does nothing.
    fn set_event_emitter(&mut self, _tx: broadcast::Sender<EngineEvent>) {}

    /// Returns the name of the node type.
    fn node_type(&self) -> &str;
}

/// Cooperative cancellation handle for a running flow.
///
/// Combines an atomic flag (for cheap polling and to cover subscribers that
/// register after cancellation) with a [`Notify`] (to wake an awaiting driver
/// immediately when cancellation fires). `tokio-util`'s `CancellationToken` is
/// not a dependency of this crate, so we implement the equivalent semantics
/// with the primitives already available in `tokio`.
#[derive(Clone)]
struct CancelHandle {
    flag: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl CancelHandle {
    fn new() -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
        }
    }

    /// Requests cancellation and wakes any driver awaiting [`Self::cancelled`].
    fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// Returns whether cancellation has been requested.
    fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// Resolves as soon as cancellation has been requested.
    async fn cancelled(&self) {
        loop {
            // Register interest BEFORE checking the flag so a `cancel()` that
            // races between the check and the await cannot be missed
            // (`notify_waiters` does not store a permit for future waiters).
            let notified = self.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
            if self.is_cancelled() {
                return;
            }
        }
    }
}

/// Execution state of one running execution of a flow.
struct ActiveFlow {
    /// Flow this execution belongs to.
    flow_id: Uuid,
    _flow: Flow,
    _plan: ExecutionPlan,
    status: FlowStatus,
    /// Handle used by [`FlowEngine::stop`] to cancel the running driver task.
    cancel: CancelHandle,
}

/// z8run flow execution engine.
pub struct FlowEngine {
    /// Executions in progress, keyed by trace id. A flow can run several times
    /// concurrently (e.g. parallel webhook calls), so keying by flow id would
    /// let executions overwrite and remove each other's entries.
    active_flows: Arc<RwLock<HashMap<Uuid, ActiveFlow>>>,
    /// Broadcast channel to emit engine events.
    event_tx: broadcast::Sender<EngineEvent>,
    /// Registry of node executors by type.
    node_registry: Arc<RwLock<HashMap<String, Arc<dyn NodeExecutorFactory>>>>,
    /// Channel buffer size between nodes.
    default_buffer_size: usize,
}

/// Factory that creates NodeExecutor instances for a node type.
#[async_trait::async_trait]
pub trait NodeExecutorFactory: Send + Sync {
    /// Creates a new executor instance with the given configuration.
    async fn create(&self, config: serde_json::Value) -> Z8Result<Box<dyn NodeExecutor>>;
    /// Returns the node type that this factory produces.
    fn node_type(&self) -> &str;
}

/// Returns the longest prefix of `s` that is at most `max` bytes and ends on
/// a UTF-8 character boundary, so slicing never splits a multibyte char (A-07).
fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Keys whose values are secrets and must never appear in previews. Compared
/// case-insensitively with `-` normalized to `_`, by EXACT name so that fields
/// like `total_tokens` or `max_tokens` are not over-redacted.
const SENSITIVE_PREVIEW_KEYS: &[&str] = &[
    "authorization",
    "proxy_authorization",
    "cookie",
    "set_cookie",
    "x_api_key",
    "api_key",
    "apikey",
    "x_auth_token",
    "auth_token",
    "authtoken",
    "password",
    "passwd",
    "secret",
    "client_secret",
    "token",
    "access_token",
    "refresh_token",
    "id_token",
    "private_key",
    "x_signature",
    "x_hub_signature",
    "x_hub_signature_256",
];

fn is_sensitive_key(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase().replace('-', "_");
    SENSITIVE_PREVIEW_KEYS.contains(&normalized.as_str())
}

/// `scheme://user:password@` → `scheme://user:***@`.
static URL_USERINFO: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)\b([a-z][a-z0-9+.-]*://[^\s/:@]+):[^\s/@]+@").unwrap()
});

/// Values of secret-bearing query parameters (`?token=...&api_key=...`).
static SECRET_QUERY_PARAM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)([?&](?:token|access_token|api_key|apikey|key|secret|password|signature|sig|auth)=)[^&\s#]*",
    )
    .unwrap()
});

/// Returns a copy of `value` with secrets removed, for previews only (A-09).
///
/// Previews reach the UI through engine events, so headers such as
/// `Authorization`/`Cookie` and credentials embedded in URLs are masked here.
/// The functional payload that nodes pass along is never modified.
fn redact_preview(value: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let redacted = if is_sensitive_key(k) {
                        Value::String("[REDACTED]".to_string())
                    } else {
                        redact_preview(v)
                    };
                    (k.clone(), redacted)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(redact_preview).collect()),
        Value::String(s) => {
            let s = URL_USERINFO.replace_all(s, "$1:***@");
            Value::String(SECRET_QUERY_PARAM.replace_all(&s, "$1***").into_owned())
        }
        other => other.clone(),
    }
}

/// Builds the UI preview of a payload: secrets redacted, then size-bounded.
fn truncate_payload(value: &serde_json::Value) -> serde_json::Value {
    let redacted = redact_preview(value);
    truncate_redacted(&redacted)
}

/// Truncate a JSON payload for UI preview (max ~500 chars).
/// Deeply nested objects get replaced with a summary.
fn truncate_redacted(value: &serde_json::Value) -> serde_json::Value {
    let s = value.to_string();
    if s.len() <= 500 {
        return value.clone();
    }
    // For large payloads, show top-level keys with truncated values
    if let serde_json::Value::Object(map) = value {
        let mut preview = serde_json::Map::new();
        for (k, v) in map.iter().take(10) {
            let vs = v.to_string();
            if vs.len() > 100 {
                preview.insert(
                    k.clone(),
                    serde_json::Value::String(format!("{}...", truncate_utf8(&vs, 97))),
                );
            } else {
                preview.insert(k.clone(), v.clone());
            }
        }
        if map.len() > 10 {
            preview.insert(
                "_truncated".to_string(),
                serde_json::Value::String(format!("...and {} more keys", map.len() - 10)),
            );
        }
        serde_json::Value::Object(preview)
    } else {
        // For non-objects, just truncate the string
        serde_json::Value::String(format!("{}...", truncate_utf8(&s, 497)))
    }
}

/// Routes a node's output messages to its downstream channels, emitting a
/// `MessageSent` event per delivery. A message goes to a target when its
/// `source_port` matches the edge's port, or when the node has a single
/// outgoing channel (the common pass-through case).
async fn dispatch_outputs(
    messages: &[FlowMessage],
    out_channels: &[(String, Uuid, mpsc::Sender<FlowMessage>)],
    event_tx: &broadcast::Sender<EngineEvent>,
    flow_id: Uuid,
    node_id: Uuid,
) {
    for msg in messages {
        for (port, to_node, tx) in out_channels {
            if msg.source_port == *port || out_channels.len() == 1 {
                let _ = event_tx.send(EngineEvent::MessageSent {
                    flow_id,
                    from_node: node_id,
                    to_node: *to_node,
                    message_id: msg.id,
                    payload_preview: Some(truncate_payload(&msg.payload)),
                });
                if tx.send(msg.clone()).await.is_err() {
                    warn!("Channel closed when sending to node {}", to_node);
                }
            }
        }
    }
}

impl FlowEngine {
    /// Creates a new flow engine.
    pub fn new() -> Self {
        let (event_tx, _) = broadcast::channel(1024);
        Self {
            active_flows: Arc::new(RwLock::new(HashMap::new())),
            event_tx,
            node_registry: Arc::new(RwLock::new(HashMap::new())),
            default_buffer_size: 256,
        }
    }

    /// Configures the backpressure buffer size.
    pub fn with_buffer_size(mut self, size: usize) -> Self {
        self.default_buffer_size = size;
        self
    }

    /// Registers a node factory for a specific type.
    pub async fn register_node_type(&self, factory: Arc<dyn NodeExecutorFactory>) {
        let node_type = factory.node_type().to_string();
        info!(node_type = %node_type, "Registering node type");
        self.node_registry.write().await.insert(node_type, factory);
    }

    /// Is this node type registered?
    ///
    /// Built-in types are a compile-time list, but WASM plugins only exist at
    /// runtime — anything validating a flow has to ask the engine rather than
    /// consult a hardcoded array, or a perfectly loadable plugin is rejected as
    /// unsupported.
    pub async fn has_node_type(&self, node_type: &str) -> bool {
        self.node_registry.read().await.contains_key(node_type)
    }

    /// Every registered node type, sorted. For diagnostics and for error
    /// messages that should tell the caller what IS available.
    pub async fn registered_node_types(&self) -> Vec<String> {
        let mut types: Vec<String> = self.node_registry.read().await.keys().cloned().collect();
        types.sort();
        types
    }

    /// Subscribes to engine events.
    pub fn subscribe_events(&self) -> broadcast::Receiver<EngineEvent> {
        self.event_tx.subscribe()
    }

    /// Publishes a terminal error for a durable execution that failed outside the engine task.
    pub fn report_durable_error(&self, flow_id: Uuid, trace_id: Uuid, error: impl Into<String>) {
        let _ = self.event_tx.send(EngineEvent::FlowError {
            flow_id,
            trace_id,
            error: error.into(),
        });
    }

    /// Compiles and executes a flow.
    #[instrument(skip(self, flow), fields(flow_id = %flow.id, flow_name = %flow.name))]
    pub async fn execute(&self, flow: Flow) -> Z8Result<Uuid> {
        self.execute_with_trigger(flow, None).await
    }

    /// Compiles and executes a flow with an optional trigger message.
    /// When `trigger_msg` is provided, root nodes receive it instead of generating a default one.
    #[instrument(skip(self, flow, trigger_msg), fields(flow_id = %flow.id, flow_name = %flow.name))]
    pub async fn execute_with_trigger(
        &self,
        flow: Flow,
        trigger_msg: Option<FlowMessage>,
    ) -> Z8Result<Uuid> {
        self.start_execution(flow, trigger_msg, None, None, None, false)
            .await
    }

    /// Executes a flow with a trigger message and waits for its terminal outcome.
    /// Uses a dedicated oneshot signal; terminal events are still broadcast as usual.
    pub async fn execute_with_trigger_and_wait(
        &self,
        flow: Flow,
        trigger_msg: FlowMessage,
    ) -> Z8Result<ExecutionOutcome> {
        let (tx, rx) = oneshot::channel();
        self.start_execution(flow, Some(trigger_msg), Some(tx), None, None, false)
            .await?;
        rx.await
            .map_err(|_| Z8Error::Internal("execution task ended without an outcome".into()))
    }

    /// Executes a flow, assigning a durable job id as its trace id, and waits for completion.
    pub async fn execute_and_wait(
        &self,
        flow: Flow,
        trigger: Option<FlowMessage>,
        trace_id: Uuid,
    ) -> Z8Result<ExecutionOutcome> {
        let (tx, rx) = oneshot::channel();
        self.start_execution(flow, trigger, Some(tx), Some(trace_id), None, false)
            .await?;
        rx.await
            .map_err(|_| Z8Error::Internal("execution task ended without an outcome".into()))
    }

    /// Executes a durable flow job and permits nodes to suspend at external boundaries.
    pub async fn execute_durable_and_wait(
        &self,
        flow: Flow,
        trigger: Option<FlowMessage>,
        trace_id: Uuid,
    ) -> Z8Result<ExecutionOutcome> {
        let (tx, rx) = oneshot::channel();
        self.start_execution(flow, trigger, Some(tx), Some(trace_id), None, true)
            .await?;
        rx.await
            .map_err(|_| Z8Error::Internal("execution task ended without an outcome".into()))
    }

    /// Resumes a durable execution from a completed-step checkpoint.
    pub async fn execute_resumed_and_wait(
        &self,
        flow: Flow,
        trace_id: Uuid,
        checkpoint: FlowExecutionCheckpoint,
    ) -> Z8Result<ExecutionOutcome> {
        let (tx, rx) = oneshot::channel();
        self.start_execution(flow, None, Some(tx), Some(trace_id), Some(checkpoint), true)
            .await?;
        rx.await
            .map_err(|_| Z8Error::Internal("execution task ended without an outcome".into()))
    }

    async fn start_execution(
        &self,
        flow: Flow,
        trigger_msg: Option<FlowMessage>,
        done: Option<oneshot::Sender<ExecutionOutcome>>,
        forced_trace_id: Option<Uuid>,
        resume: Option<FlowExecutionCheckpoint>,
        supports_suspension: bool,
    ) -> Z8Result<Uuid> {
        let trace_id = forced_trace_id.unwrap_or_else(|| {
            trigger_msg
                .as_ref()
                .map(|message| message.trace_id)
                .unwrap_or_else(Uuid::now_v7)
        });
        let flow_id = flow.id;
        let resolved_external_nodes = resume
            .as_ref()
            .map(|checkpoint| checkpoint.resolved_external_nodes.clone())
            .unwrap_or_default();

        info!("Compiling execution plan");
        let plan = ExecutionPlan::compile(&flow)?;
        info!(
            steps = plan.depth(),
            parallelism = plan.max_parallelism(),
            nodes = plan.total_nodes,
            "Execution plan compiled"
        );

        // Cancellation handle shared between the registered flow and the driver
        // task; `stop()` triggers it to cancel execution (FUNC-004).
        let cancel = CancelHandle::new();

        // Register flow as active
        {
            let mut active = self.active_flows.write().await;
            active.insert(
                trace_id,
                ActiveFlow {
                    flow_id,
                    _flow: flow.clone(),
                    _plan: plan.clone(),
                    status: FlowStatus::Running,
                    cancel: cancel.clone(),
                },
            );
        }

        // Emit startup event
        let _ = self
            .event_tx
            .send(EngineEvent::FlowStarted { flow_id, trace_id });

        let engine = self.clone_refs();
        let flow_clone = flow.clone();

        // Execute in background
        tokio::spawn(async move {
            let start = std::time::Instant::now();
            for node_id in resolved_external_nodes {
                let _ = engine
                    .event_tx
                    .send(EngineEvent::NodeExternalResolved { flow_id, node_id });
            }

            let result = engine
                .execute_plan(
                    &flow_clone,
                    &plan,
                    trace_id,
                    trigger_msg.as_ref(),
                    &cancel,
                    PlanExecutionOptions {
                        supports_suspension,
                        checkpoint: resume.as_ref(),
                    },
                )
                .await;

            let outcome = if cancel.is_cancelled() {
                info!(flow_id = %flow_id, "Flow execution cancelled");
                let _ = engine.event_tx.send(EngineEvent::FlowStopped {
                    flow_id,
                    trace_id,
                    duration_ms: start.elapsed().as_millis() as u64,
                });
                ExecutionOutcome::Stopped
            } else {
                match result {
                    Ok(None) => {
                        let duration_ms = start.elapsed().as_millis() as u64;
                        info!(duration_ms, "Flow completed successfully");
                        let _ = engine.event_tx.send(EngineEvent::FlowCompleted {
                            flow_id,
                            trace_id,
                            duration_ms,
                        });
                        engine
                            .set_execution_status(trace_id, FlowStatus::Completed)
                            .await;
                        ExecutionOutcome::Completed
                    }
                    Ok(Some(checkpoint)) => {
                        engine
                            .set_execution_status(trace_id, FlowStatus::Paused)
                            .await;
                        ExecutionOutcome::Suspended(checkpoint)
                    }
                    Err(error) => {
                        error!(error = %error, "Flow failed");
                        let _ = engine.event_tx.send(EngineEvent::FlowError {
                            flow_id,
                            trace_id,
                            error: error.to_string(),
                        });
                        engine
                            .set_execution_status(trace_id, FlowStatus::Error)
                            .await;
                        ExecutionOutcome::Failed(error.to_string())
                    }
                }
            };

            // FUNC-005: the flow has reached a terminal state (completed,
            // errored, or cancelled) and all terminal events have already been
            // broadcast. Remove it from the active set so the map does not grow
            // unbounded and `active_flow_ids()` reports only genuinely-active
            // flows.
            engine.remove_execution(trace_id).await;
            if let Some(done) = done {
                let _ = done.send(outcome);
            }
        });

        Ok(trace_id)
    }

    /// Executes the plan step by step.
    async fn execute_plan(
        &self,
        flow: &Flow,
        plan: &ExecutionPlan,
        trace_id: Uuid,
        trigger_msg: Option<&FlowMessage>,
        cancel: &CancelHandle,
        options: PlanExecutionOptions<'_>,
    ) -> Z8Result<Option<FlowExecutionCheckpoint>> {
        let PlanExecutionOptions {
            supports_suspension,
            checkpoint,
        } = options;
        // Communication channels between nodes: node_id -> sender
        let mut channels: HashMap<Uuid, mpsc::Sender<FlowMessage>> = HashMap::new();
        let mut receivers: HashMap<Uuid, mpsc::Receiver<FlowMessage>> = HashMap::new();

        // Determine which nodes have incoming edges (non-root nodes)
        let nodes_with_incoming: std::collections::HashSet<Uuid> =
            flow.edges.iter().map(|e| e.to_node).collect();

        // Create channels ONLY for nodes that have incoming edges.
        // Root nodes (no incoming edges) won't get a receiver,
        // so they'll take the "generate trigger message" path.
        for node in &flow.nodes {
            if node.enabled && nodes_with_incoming.contains(&node.id) {
                let (tx, rx) = mpsc::channel(flow.config.buffer_size.max(self.default_buffer_size));
                channels.insert(node.id, tx);
                receivers.insert(node.id, rx);
            }
        }
        let start_step = checkpoint.map_or(0, |checkpoint| checkpoint.next_step);
        if start_step > plan.steps.len() {
            return Err(Z8Error::Internal(
                "Flow checkpoint step exceeds the execution plan".into(),
            ));
        }
        if let Some(checkpoint) = checkpoint {
            if !checkpoint.suspended.is_empty() {
                return Err(Z8Error::Internal(
                    "Cannot resume a flow with unresolved external calls".into(),
                ));
            }
            for pending in &checkpoint.pending_messages {
                let Some(sender) = channels.get(&pending.target_node_id) else {
                    return Err(Z8Error::Internal(
                        "Flow checkpoint targets a missing node".into(),
                    ));
                };
                sender
                    .send(pending.message.clone())
                    .await
                    .map_err(|_| Z8Error::Internal("Flow checkpoint channel is closed".into()))?;
            }
        }

        let step_by_node: HashMap<Uuid, usize> = plan
            .steps
            .iter()
            .flat_map(|step| {
                step.node_ids
                    .iter()
                    .map(move |node_id| (*node_id, step.step))
            })
            .collect();
        let mut last_source_step = HashMap::new();
        for edge in &flow.edges {
            if channels.contains_key(&edge.to_node) {
                if let Some(source_step) = step_by_node.get(&edge.from_node) {
                    last_source_step
                        .entry(edge.to_node)
                        .and_modify(|last: &mut usize| *last = (*last).max(*source_step))
                        .or_insert(*source_step);
                }
            }
        }
        let completed_targets: Vec<_> = channels
            .keys()
            .filter(|target| {
                last_source_step
                    .get(target)
                    .is_none_or(|step| *step < start_step)
            })
            .copied()
            .collect();
        for target in completed_targets {
            channels.remove(&target);
        }

        // Execute each step of the plan
        for (step_index, step) in plan.steps.iter().enumerate().skip(start_step) {
            // FUNC-004: stop scheduling further nodes once cancellation is
            // requested. Returning early leaves the flow un-completed; the
            // driver task observes `cancel.is_cancelled()` and keeps the
            // user-set `Stopped` status.
            if cancel.is_cancelled() {
                warn!(
                    flow_id = %flow.id,
                    step = step.step,
                    "Flow cancelled; not scheduling further steps"
                );
                return Ok(None);
            }

            debug!(
                step = step.step,
                nodes = step.node_ids.len(),
                "Executing step"
            );

            let mut handles = Vec::new();

            for &node_id in &step.node_ids {
                let node = flow.find_node(node_id).ok_or(Z8Error::NodeNotFound {
                    flow_id: flow.id,
                    node_id,
                })?;

                let flow_id = flow.id;
                let event_tx = self.event_tx.clone();
                let node_type_str = node.node_type.0.clone();
                let node_config = node.config.clone();

                // Get the receiver for this node
                let mut rx = receivers.remove(&node_id);

                // Get the senders for target nodes
                let outgoing = flow.outgoing_edges(node_id);
                let out_channels: Vec<(String, Uuid, mpsc::Sender<FlowMessage>)> = outgoing
                    .iter()
                    .filter_map(|edge| {
                        channels
                            .get(&edge.to_node)
                            .map(|tx| (edge.from_port.clone(), edge.to_node, tx.clone()))
                    })
                    .collect();

                let registry = self.node_registry.clone();
                let trigger_clone = trigger_msg.cloned();

                let handle = tokio::spawn(async move {
                    let start = std::time::Instant::now();

                    // First output payload, captured for the UI preview.
                    let mut output_preview = None;
                    let mut suspended = Vec::new();

                    if let Some(ref mut receiver) = rx {
                        // FUNC-007: process EVERY message this node received, not
                        // just the first. Because nodes run in topological steps,
                        // all upstream senders are already dropped by the time this
                        // node runs, so the channel drains and closes without
                        // blocking. A node with several incoming edges therefore
                        // fires once per message instead of silently discarding all
                        // but the first.
                        let Some(first_msg) = receiver.recv().await else {
                            // Channel closed with no message: inactive branch.
                            debug!(node_id = %node_id, "Node skipped (no message received)");
                            let _ = event_tx.send(EngineEvent::NodeSkipped { flow_id, node_id });
                            return Ok(Vec::new());
                        };

                        let _ = event_tx.send(EngineEvent::NodeStarted { flow_id, node_id });

                        let reg = registry.read().await;
                        let factory = reg.get(&node_type_str).ok_or_else(|| {
                            Z8Error::Internal(format!(
                                "No executor registered for type '{}'",
                                node_type_str
                            ))
                        })?;
                        let mut executor = factory.create(node_config).await?;
                        executor.set_event_emitter(event_tx.clone());

                        let mut next = Some(first_msg);
                        while let Some(msg) = next {
                            let result = if supports_suspension {
                                executor.process_with_control(msg).await?
                            } else {
                                NodeProcessResult::Continue(executor.process(msg).await?)
                            };
                            match result {
                                NodeProcessResult::Continue(outputs) => {
                                    if output_preview.is_none() {
                                        output_preview =
                                            outputs.first().map(|m| truncate_payload(&m.payload));
                                    }
                                    dispatch_outputs(
                                        &outputs,
                                        &out_channels,
                                        &event_tx,
                                        flow_id,
                                        node_id,
                                    )
                                    .await;
                                }
                                NodeProcessResult::Suspend { token, input } => {
                                    suspended.push(SuspendedNodeInvocation {
                                        node_id,
                                        input,
                                        token,
                                    });
                                }
                            }
                            next = receiver.recv().await;
                        }
                    } else {
                        // Root node: always processes a single trigger message.
                        let _ = event_tx.send(EngineEvent::NodeStarted { flow_id, node_id });

                        let reg = registry.read().await;
                        let factory = reg.get(&node_type_str).ok_or_else(|| {
                            Z8Error::Internal(format!(
                                "No executor registered for type '{}'",
                                node_type_str
                            ))
                        })?;
                        let mut executor = factory.create(node_config).await?;
                        executor.set_event_emitter(event_tx.clone());

                        let root_msg = if let Some(ref tmsg) = trigger_clone {
                            let mut m = tmsg.clone();
                            m.source_node = node_id;
                            m
                        } else {
                            FlowMessage::new(
                                node_id,
                                "trigger",
                                serde_json::json!({"triggered": true}),
                                trace_id,
                            )
                        };
                        let result = if supports_suspension {
                            executor.process_with_control(root_msg).await?
                        } else {
                            NodeProcessResult::Continue(executor.process(root_msg).await?)
                        };
                        match result {
                            NodeProcessResult::Continue(outputs) => {
                                output_preview =
                                    outputs.first().map(|m| truncate_payload(&m.payload));
                                dispatch_outputs(
                                    &outputs,
                                    &out_channels,
                                    &event_tx,
                                    flow_id,
                                    node_id,
                                )
                                .await;
                            }
                            NodeProcessResult::Suspend { token, input } => {
                                suspended.push(SuspendedNodeInvocation {
                                    node_id,
                                    input,
                                    token,
                                });
                            }
                        }
                    }

                    if suspended.is_empty() {
                        let _ = event_tx.send(EngineEvent::NodeCompleted {
                            flow_id,
                            node_id,
                            duration_us: start.elapsed().as_micros() as u64,
                            output_preview,
                        });
                    } else {
                        let _ =
                            event_tx.send(EngineEvent::NodeWaitingExternal { flow_id, node_id });
                    }

                    Ok::<Vec<SuspendedNodeInvocation>, Z8Error>(suspended)
                });

                handles.push(handle);
            }

            // Wait for all nodes in the step to complete, honoring cancellation.
            // If `stop()` cancels mid-step, abort the in-flight node tasks so
            // their external calls / DB queries are not driven any further and
            // return promptly without scheduling the remaining steps.
            let mut suspended_calls = Vec::new();
            let mut idx = 0;
            while idx < handles.len() {
                let awaited = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    res = &mut handles[idx] => Some(res),
                };
                match awaited {
                    // Cancellation requested: abort every node task in this step
                    // (including any not yet awaited) and stop driving the flow.
                    None => {
                        for h in &handles {
                            h.abort();
                        }
                        warn!(
                            flow_id = %flow.id,
                            "Flow cancelled; aborting in-flight node tasks"
                        );
                        return Ok(None);
                    }
                    Some(Ok(Ok(calls))) => {
                        suspended_calls.extend(calls);
                        idx += 1;
                    }
                    Some(Ok(Err(e))) => return Err(e),
                    Some(Err(e)) => {
                        return Err(Z8Error::Internal(format!("Task panicked: {}", e)));
                    }
                }
            }
            if !suspended_calls.is_empty() {
                let mut targets: Vec<_> = receivers.keys().copied().collect();
                targets.sort_unstable();
                let mut pending_messages = Vec::new();
                for target_node_id in targets {
                    if let Some(receiver) = receivers.get_mut(&target_node_id) {
                        while let Ok(message) = receiver.try_recv() {
                            pending_messages.push(PendingFlowMessage {
                                target_node_id,
                                message,
                            });
                        }
                    }
                }
                suspended_calls.sort_by_key(|call| (call.node_id, call.input.id));
                return Ok(Some(FlowExecutionCheckpoint {
                    next_step: step_index + 1,
                    pending_messages,
                    suspended: suspended_calls,
                    resolved_external_nodes: Vec::new(),
                }));
            }

            // Drop the original senders for this step's outgoing targets.
            // The spawned tasks already cloned what they needed; those clones
            // are now dropped too (tasks finished). By removing the originals
            // here, downstream nodes that received NO message will see their
            // channel close → recv() returns None → they complete gracefully.
            // This is critical for conditional routing (switch/filter) where
            // only one branch receives a message.
            let targets_to_close: Vec<_> = channels
                .keys()
                .filter(|target| last_source_step.get(target) == Some(&step_index))
                .copied()
                .collect();
            for target in targets_to_close {
                channels.remove(&target);
            }
        }

        Ok(None)
    }

    /// Stops the execution of a flow.
    ///
    /// In addition to marking the flow `Stopped`, this triggers the flow's
    /// cancellation handle so the running driver task stops scheduling new
    /// nodes and aborts any in-flight ones (FUNC-004). The driver task then
    /// removes the flow from the active set (FUNC-005).
    pub async fn stop(&self, flow_id: Uuid) -> Z8Result<()> {
        // Cancel EVERY in-flight execution of this flow, not just the latest.
        // `cancel()` only flips an atomic flag and notifies, so holding the
        // write lock here cannot deadlock against the driver's removal.
        let mut cancelled = 0;
        for af in self.active_flows.write().await.values_mut() {
            if af.flow_id == flow_id {
                af.cancel.cancel();
                af.status = FlowStatus::Stopped;
                cancelled += 1;
            }
        }
        info!(flow_id = %flow_id, executions = cancelled, "Flow stopped");
        Ok(())
    }

    /// Cancels a single execution by trace id (e.g. when its webhook caller
    /// timed out). Returns `false` if it had already finished.
    pub async fn cancel_execution(&self, trace_id: Uuid) -> bool {
        match self.active_flows.write().await.get_mut(&trace_id) {
            Some(af) => {
                af.cancel.cancel();
                af.status = FlowStatus::Stopped;
                true
            }
            None => false,
        }
    }

    /// Returns the state of an active flow.
    pub async fn flow_status(&self, flow_id: Uuid) -> Option<FlowStatus> {
        self.active_flows
            .read()
            .await
            .values()
            .find(|af| af.flow_id == flow_id)
            .map(|af| af.status.clone())
    }

    /// Returns the IDs of flows with at least one execution in progress.
    pub async fn active_flow_ids(&self) -> Vec<Uuid> {
        let active = self.active_flows.read().await;
        let ids: std::collections::HashSet<Uuid> = active.values().map(|af| af.flow_id).collect();
        ids.into_iter().collect()
    }

    async fn set_execution_status(&self, trace_id: Uuid, status: FlowStatus) {
        if let Some(af) = self.active_flows.write().await.get_mut(&trace_id) {
            af.status = status;
        }
    }

    /// Removes a flow from the active set once it has reached a terminal state
    /// (FUNC-005). Called by the driver task after all terminal events have
    /// been emitted.
    async fn remove_execution(&self, trace_id: Uuid) {
        self.active_flows.write().await.remove(&trace_id);
    }

    fn clone_refs(&self) -> Self {
        Self {
            active_flows: Arc::clone(&self.active_flows),
            event_tx: self.event_tx.clone(),
            node_registry: Arc::clone(&self.node_registry),
            default_buffer_size: self.default_buffer_size,
        }
    }
}

impl Default for FlowEngine {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::{Node, PortType};
    use std::time::Duration;

    /// A trivial single-node flow whose root "debug" node runs to completion.
    fn trivial_flow() -> Flow {
        let mut flow = Flow::new("Cleanup Test Flow");
        let debug = Node::new("Debug", "debug").with_input("input", PortType::Any);
        flow.add_node(debug);
        flow
    }

    /// FUNC-005: once a flow reaches a terminal state it must be removed from
    /// the active set, so `active_flow_ids()` never reports historical runs.
    #[tokio::test]
    async fn completed_flow_is_removed_from_active_set() {
        let engine = FlowEngine::new();
        engine
            .register_node_type(Arc::new(crate::nodes::debug::DebugNodeFactory))
            .await;

        let flow = trivial_flow();
        let flow_id = flow.id;
        let mut events = engine.subscribe_events();

        engine.execute(flow).await.unwrap();

        // Wait until the flow reaches a terminal event.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::FlowCompleted { flow_id: fid, .. })
                    | Ok(EngineEvent::FlowError { flow_id: fid, .. })
                        if fid == flow_id =>
                    {
                        break
                    }
                    _ => continue,
                }
            }
        })
        .await
        .expect("flow did not reach a terminal state in time");

        // The terminal event is emitted just before the entry is removed, so
        // allow the driver task a brief moment to run the removal.
        let removed = tokio::time::timeout(Duration::from_secs(5), async {
            while engine.active_flow_ids().await.contains(&flow_id) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;

        assert!(
            removed.is_ok(),
            "completed flow was not removed from active_flows"
        );
        assert!(
            !engine.active_flow_ids().await.contains(&flow_id),
            "active_flow_ids still reports a completed flow"
        );
    }

    #[tokio::test]
    async fn execute_and_wait_reports_completed_and_failed() {
        let engine = FlowEngine::new();
        engine
            .register_node_type(Arc::new(crate::nodes::debug::DebugNodeFactory))
            .await;

        let flow = trivial_flow();
        let node_id = flow.nodes[0].id;
        let msg = FlowMessage::new(node_id, "trigger", serde_json::json!({}), Uuid::now_v7());
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            engine.execute_with_trigger_and_wait(flow, msg),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(outcome, ExecutionOutcome::Completed);

        // No executor registered for this type: the root node fails.
        let mut bad = Flow::new("Bad");
        let n = Node::new("X", "missing_type").with_input("input", PortType::Any);
        let nid = n.id;
        bad.add_node(n);
        let msg = FlowMessage::new(nid, "trigger", serde_json::json!({}), Uuid::now_v7());
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            engine.execute_with_trigger_and_wait(bad, msg),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(outcome, ExecutionOutcome::Failed(e) if e.contains("missing_type")));
    }

    #[tokio::test]
    async fn execute_and_wait_uses_job_id_as_trace_id() {
        let engine = FlowEngine::new();
        engine
            .register_node_type(Arc::new(crate::nodes::debug::DebugNodeFactory))
            .await;
        let flow = trivial_flow();
        let mut events = engine.subscribe_events();
        let job_id = Uuid::now_v7();

        let outcome = engine.execute_and_wait(flow, None, job_id).await.unwrap();
        assert_eq!(outcome, ExecutionOutcome::Completed);
        assert!(matches!(
            events.recv().await.unwrap(),
            EngineEvent::FlowStarted { trace_id, .. } if trace_id == job_id
        ));
    }

    struct WaitFactory;
    struct WaitExecutor;

    #[async_trait::async_trait]
    impl NodeExecutor for WaitExecutor {
        async fn process(&self, _msg: FlowMessage) -> Z8Result<Vec<FlowMessage>> {
            Ok(Vec::new())
        }

        async fn process_with_control(&self, msg: FlowMessage) -> Z8Result<NodeProcessResult> {
            Ok(NodeProcessResult::Suspend {
                token: serde_json::json!({ "run_id": "test-run" }),
                input: msg,
            })
        }

        async fn configure(&mut self, _config: serde_json::Value) -> Z8Result<()> {
            Ok(())
        }

        async fn validate(&self) -> Z8Result<()> {
            Ok(())
        }

        fn node_type(&self) -> &str {
            "wait"
        }
    }

    #[async_trait::async_trait]
    impl NodeExecutorFactory for WaitFactory {
        async fn create(&self, _config: serde_json::Value) -> Z8Result<Box<dyn NodeExecutor>> {
            Ok(Box::new(WaitExecutor))
        }

        fn node_type(&self) -> &str {
            "wait"
        }
    }

    #[tokio::test]
    async fn durable_suspension_reports_external_wait_without_false_completion() {
        let engine = FlowEngine::new();
        engine.register_node_type(Arc::new(WaitFactory)).await;
        let mut flow = Flow::new("External Wait");
        let node = Node::new("Wait", "wait").with_input("input", PortType::Any);
        let node_id = node.id;
        flow.add_node(node);
        let trace_id = Uuid::now_v7();
        let mut events = engine.subscribe_events();

        let outcome = engine
            .execute_durable_and_wait(
                flow,
                Some(FlowMessage::new(
                    node_id,
                    "trigger",
                    serde_json::json!({}),
                    trace_id,
                )),
                trace_id,
            )
            .await
            .unwrap();

        assert!(matches!(outcome, ExecutionOutcome::Suspended(_)));
        let mut saw_wait = false;
        let mut saw_complete = false;
        while let Ok(event) = events.try_recv() {
            saw_wait |= matches!(event, EngineEvent::NodeWaitingExternal { node_id: id, .. } if id == node_id);
            saw_complete |=
                matches!(event, EngineEvent::NodeCompleted { node_id: id, .. } if id == node_id);
        }
        assert!(saw_wait, "suspended node did not report its waiting state");
        assert!(!saw_complete, "suspended node was reported as completed");
    }

    #[test]
    fn resolving_concurrent_calls_marks_node_complete_only_after_last_call() {
        let mut flow = Flow::new("Concurrent External Calls");
        let node = Node::new("Wait", "wait").with_input("input", PortType::Any);
        let node_id = node.id;
        flow.add_node(node);
        let first = FlowMessage::new(node_id, "input", serde_json::json!({}), Uuid::now_v7());
        let second = FlowMessage::new(node_id, "input", serde_json::json!({}), Uuid::now_v7());
        let mut checkpoint = FlowExecutionCheckpoint {
            next_step: 1,
            pending_messages: Vec::new(),
            suspended: vec![
                SuspendedNodeInvocation {
                    node_id,
                    input: first.clone(),
                    token: serde_json::json!({}),
                },
                SuspendedNodeInvocation {
                    node_id,
                    input: second.clone(),
                    token: serde_json::json!({}),
                },
            ],
            resolved_external_nodes: Vec::new(),
        };

        assert!(checkpoint.resolve_suspension(&flow, node_id, first.id, Vec::new()));
        assert!(checkpoint.resolved_external_nodes.is_empty());
        assert!(checkpoint.resolve_suspension(&flow, node_id, second.id, Vec::new()));
        assert_eq!(checkpoint.resolved_external_nodes, vec![node_id]);
        assert!(!checkpoint.resolve_suspension(&flow, node_id, second.id, Vec::new()));
        let old_checkpoint: FlowExecutionCheckpoint = serde_json::from_value(serde_json::json!({
            "next_step": 1,
            "pending_messages": [],
            "suspended": [],
        }))
        .unwrap();
        assert!(old_checkpoint.resolved_external_nodes.is_empty());
    }

    /// FUNC-004: the cancellation primitive must wake a driver already awaiting
    /// `cancelled()`, even when `cancel()` races with the awaiter registering.
    /// (A deterministic test of the primitive; end-to-end cancellation of an
    /// in-flight external call is timing-dependent and intentionally not
    /// asserted here.)
    #[tokio::test]
    async fn cancel_handle_wakes_awaiter() {
        let handle = CancelHandle::new();
        assert!(!handle.is_cancelled());

        let awaiter = {
            let h = handle.clone();
            tokio::spawn(async move { h.cancelled().await })
        };

        // Give the awaiter a chance to register, then request cancellation.
        tokio::task::yield_now().await;
        handle.cancel();
        assert!(handle.is_cancelled());

        tokio::time::timeout(Duration::from_secs(1), awaiter)
            .await
            .expect("cancelled() did not resolve after cancel()")
            .expect("awaiter task panicked");
    }

    /// FUNC-007: a node with several incoming edges must process EVERY message,
    /// not just the first. Two root nodes fan into `C`, which forwards to `D`;
    /// `C` must therefore emit two outgoing messages (one per input), proving
    /// both inputs were consumed rather than one silently dropped.
    #[tokio::test]
    async fn multi_input_node_processes_every_message() {
        use crate::flow::Edge;

        let engine = FlowEngine::new();
        engine
            .register_node_type(Arc::new(crate::nodes::debug::DebugNodeFactory))
            .await;

        let mut flow = Flow::new("Fan-in Flow");
        let a = Node::new("A", "debug").with_output("output", PortType::Any);
        let b = Node::new("B", "debug").with_output("output", PortType::Any);
        let c = Node::new("C", "debug")
            .with_input("input", PortType::Any)
            .with_output("output", PortType::Any);
        let d = Node::new("D", "debug").with_input("input", PortType::Any);
        let (a_id, b_id, c_id, d_id) = (a.id, b.id, c.id, d.id);
        flow.add_node(a);
        flow.add_node(b);
        flow.add_node(c);
        flow.add_node(d);
        flow.edges.push(Edge::new(a_id, "output", c_id, "input"));
        flow.edges.push(Edge::new(b_id, "output", c_id, "input"));
        flow.edges.push(Edge::new(c_id, "output", d_id, "input"));

        let flow_id = flow.id;
        let mut events = engine.subscribe_events();
        engine.execute(flow).await.unwrap();

        // Count the messages C forwarded to D, up to flow completion.
        let from_c = tokio::time::timeout(Duration::from_secs(5), async {
            let mut count = 0;
            loop {
                match events.recv().await {
                    Ok(EngineEvent::MessageSent { from_node, .. }) if from_node == c_id => {
                        count += 1;
                    }
                    Ok(EngineEvent::FlowCompleted { flow_id: fid, .. })
                    | Ok(EngineEvent::FlowError { flow_id: fid, .. })
                        if fid == flow_id =>
                    {
                        break count;
                    }
                    _ => continue,
                }
            }
        })
        .await
        .expect("flow did not complete in time");

        assert_eq!(
            from_c, 2,
            "fan-in node forwarded {from_c} of 2 inputs (must process every message)"
        );
    }

    /// A-07: previews are cut by byte index; a multibyte character straddling
    /// the cut must not panic. Covers both thresholds (non-object at 497,
    /// object values at 97).
    #[test]
    fn truncate_payload_handles_multibyte_at_both_thresholds() {
        // Non-object: `"` + 495 ASCII puts the 2-byte 'é' across byte 497.
        let long = serde_json::Value::String(format!("{}é{}", "a".repeat(495), "b".repeat(100)));
        let out = truncate_payload(&long);
        let text = out.as_str().expect("string preview");
        assert!(text.ends_with("..."));
        assert!(text.len() <= 500);

        // Object value: `"` + 95 ASCII puts the 4-byte emoji across byte 97.
        let value = format!("{}\u{1F600}{}", "a".repeat(95), "b".repeat(500));
        let obj = serde_json::json!({ "k": value });
        let out = truncate_payload(&obj);
        let preview = out["k"].as_str().expect("truncated value");
        assert!(preview.ends_with("..."));
        assert!(preview.len() <= 100);
    }

    /// A-09: previews shown in the UI must not leak credentials, but must keep
    /// ordinary data (including look-alike keys such as `total_tokens`).
    #[test]
    fn preview_redacts_secrets_but_keeps_data() {
        let payload = serde_json::json!({
            "headers": {
                "Authorization": "Bearer abc",
                "cookie": "z8_session=xyz",
                "X-Api-Key": "k-123",
                "accept": "application/json"
            },
            "url": "https://bob:hunter2@api.example.com/v1?token=t0k&q=search",
            "usage": { "total_tokens": 42, "max_tokens": 100 },
            "items": [{ "password": "p", "name": "keep" }]
        });

        let preview = truncate_payload(&payload);
        let text = preview.to_string();
        for (i, secret) in ["abc", "xyz", "k-123", "hunter2", "t0k", "\"p\""]
            .iter()
            .enumerate()
        {
            // Don't echo the secret into test output; its index is enough.
            assert!(
                !text.contains(secret),
                "secret #{i} leaked into the preview"
            );
        }
        assert_eq!(preview["headers"]["accept"], "application/json");
        assert_eq!(preview["usage"]["total_tokens"], 42);
        assert_eq!(preview["items"][0]["name"], "keep");
        assert_eq!(
            preview["url"],
            "https://bob:***@api.example.com/v1?token=***&q=search"
        );

        // The functional payload is untouched.
        assert_eq!(payload["headers"]["Authorization"], "Bearer abc");
    }
}
