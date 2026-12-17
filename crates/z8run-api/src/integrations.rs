//! Connector registry, signed integration ingress, and its queue worker.

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use hmac::{Hmac, Mac};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio::time::{self, Instant};
use tracing::warn;
use uuid::Uuid;
use z8run_core::engine::{ExecutionOutcome, FlowExecutionCheckpoint};
use z8run_core::flow::Flow;
use z8run_core::message::FlowMessage;
use z8run_storage::repository::{
    IntegrationKeyState, IntegrationReceiptOutcome, IntegrationRunClaim, IntegrationRunState,
    IntegrationRunStatus, NewFlowContinuation,
};

use crate::error::ApiError;
use crate::routes;
use crate::state::AppState;
use crate::workspace::WorkspaceContext;

/// A connector's identity and declared inbound event types.
#[derive(Debug, Clone)]
pub struct ConnectorSpec {
    pub id: String,
    pub event_types: Vec<z8run_runtime::ManifestEvent>,
}

impl ConnectorSpec {
    pub fn supports_source_kind(&self, kind: &str) -> bool {
        self.event_types
            .iter()
            .any(|event| event.source_kind == kind)
    }

    fn event_type(&self, name: &str) -> Option<&z8run_runtime::ManifestEvent> {
        self.event_types
            .iter()
            .find(|event| event.event_type == name)
    }
}

pub(crate) const INTEGRATION_VAULT_PREFIX: &str = "__integrations/";

pub(crate) fn key_vault_name(connector: &str, binding_id: Uuid, key_id: Uuid) -> String {
    format!("{INTEGRATION_VAULT_PREFIX}{connector}/bindings/{binding_id}/keys/{key_id}")
}

type HmacSha256 = Hmac<Sha256>;

const MAX_EVENT_BODY_BYTES: usize = 256 * 1024;
const MAX_PENDING_RUNS: usize = 1_000;
const RUN_LEASE_SECONDS: i64 = 60;
const LEASE_REFRESH: Duration = Duration::from_secs(15);
const RECOVERY_INTERVAL: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const ERROR_BACKOFF: Duration = Duration::from_secs(5);

enum IntegrationExecution {
    Terminal(ExecutionOutcome),
    Suspended {
        checkpoint: Box<FlowExecutionCheckpoint>,
        snapshot: Box<Flow>,
        trigger_node_id: String,
    },
}
/// Public, signed connector ingress. It intentionally does not use JWT or
/// cookie-origin middleware; the raw event body is authenticated with HMAC.
pub fn public_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/integrations/events/{z8_binding_id}", post(receive_event))
        .layer(DefaultBodyLimit::max(MAX_EVENT_BODY_BYTES))
}

/// Workspace members may inspect run metadata, but never the persisted event.
pub fn workspace_routes() -> Router<Arc<AppState>> {
    Router::new().route("/integrations/runs/{run_id}", get(get_run_status))
}

async fn receive_event(
    State(state): State<Arc<AppState>>,
    Path(binding_id): Path<Uuid>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let timestamp_text = required_header(&headers, "x-z8-timestamp")?;
    let nonce = required_header(&headers, "x-z8-nonce")?;
    let key_id =
        Uuid::parse_str(required_header(&headers, "x-z8-key-id")?).map_err(|_| invalid_auth())?;
    let signature = required_header(&headers, "x-z8-signature")?;
    let timestamp = timestamp_text.parse::<i64>().map_err(|_| invalid_auth())?;
    let signed_at = DateTime::<Utc>::from_timestamp(timestamp, 0).ok_or_else(invalid_auth)?;
    let now = Utc::now();
    if signed_at < now - ChronoDuration::seconds(300)
        || signed_at > now + ChronoDuration::seconds(300)
        || !valid_nonce(nonce)
    {
        return Err(invalid_auth());
    }

    let context = state
        .storage
        .integration_ingress_context(binding_id, key_id)
        .await
        .map_err(|_| ApiError::internal("Integration ingress unavailable"))?
        .ok_or_else(|| ApiError::not_found("Integration binding not found"))?;
    let spec = state
        .connector(&context.connector)
        .ok_or_else(|| ApiError::not_found("Integration binding not found"))?;
    if !matches!(
        context.key_state,
        Some(IntegrationKeyState::Active | IntegrationKeyState::Retiring)
    ) {
        return Err(invalid_auth());
    }

    let secret = state
        .vault
        .retrieve_in_workspace(
            context.workspace_id,
            &key_vault_name(&context.connector, binding_id, key_id),
        )
        .await
        .map_err(|_| ApiError::internal("Integration ingress unavailable"))?;
    verify_signature(
        signature,
        timestamp_text,
        nonce,
        binding_id,
        body.as_ref(),
        secret.as_bytes(),
    )?;
    drop(secret);

    // Parse only after authenticating the exact bytes the connector signed.
    let event_body: Value = serde_json::from_slice(&body)
        .map_err(|_| ApiError::bad_request("Invalid integration event"))?;
    let validated = validate_event(&event_body, &spec)?;
    let body_hash = Sha256::digest(&body);
    let run_id = Uuid::now_v7();
    let outcome = state
        .storage
        .record_integration_event(
            binding_id,
            key_id,
            nonce,
            now + ChronoDuration::seconds(300),
            validated.event_id,
            &body_hash[..],
            validated.source_kind,
            validated.source_ref,
            &event_body,
            run_id,
            now,
            MAX_PENDING_RUNS,
        )
        .await
        .map_err(|_| ApiError::internal("Integration ingress unavailable"))?;

    match outcome {
        IntegrationReceiptOutcome::Queued(run_id) => Ok((
            StatusCode::ACCEPTED,
            Json(serde_json::json!({"run_id": run_id})),
        )),
        IntegrationReceiptOutcome::Duplicate(run_id) => {
            Ok((StatusCode::OK, Json(serde_json::json!({"run_id": run_id}))))
        }
        IntegrationReceiptOutcome::Conflict => Err(ApiError::conflict(
            "Event ID was already used with a different body",
        )),
        IntegrationReceiptOutcome::NonceReplay | IntegrationReceiptOutcome::KeyUnavailable => {
            Err(invalid_auth())
        }
        IntegrationReceiptOutcome::BindingNotFound | IntegrationReceiptOutcome::SourceMismatch => {
            Err(ApiError::not_found("Integration binding not found"))
        }
        IntegrationReceiptOutcome::QueueFull => Ok((
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({"error": "Integration queue is full"})),
        )),
    }
}

async fn get_run_status(
    State(state): State<Arc<AppState>>,
    axum::Extension(context): axum::Extension<WorkspaceContext>,
    Path(run_id): Path<Uuid>,
) -> Result<Json<IntegrationRunStatus>, ApiError> {
    let status = state
        .storage
        .integration_run_status_in_workspace(context.workspace_id, run_id)
        .await
        .map_err(|_| ApiError::internal("Run status unavailable"))?
        .ok_or_else(|| ApiError::not_found("Run not found"))?;
    Ok(Json(status))
}

fn required_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str, ApiError> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(invalid_auth)
}

fn valid_nonce(nonce: &str) -> bool {
    nonce.len() == 32
        && nonce
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn invalid_auth() -> ApiError {
    ApiError::unauthorized("Invalid integration credentials")
}

fn verify_signature(
    signature: &str,
    timestamp: &str,
    nonce: &str,
    binding_id: Uuid,
    body: &[u8],
    secret: &[u8],
) -> Result<(), ApiError> {
    let signature = signature.strip_prefix("sha256=").ok_or_else(invalid_auth)?;
    let signature = hex::decode(signature).map_err(|_| invalid_auth())?;
    if signature.len() != 32 {
        return Err(invalid_auth());
    }
    let binding_id = binding_id.to_string();
    let mut mac = HmacSha256::new_from_slice(secret)
        .map_err(|_| ApiError::internal("Integration ingress unavailable"))?;
    mac.update(timestamp.as_bytes());
    mac.update(b"\n");
    mac.update(nonce.as_bytes());
    mac.update(b"\n");
    mac.update(binding_id.as_bytes());
    mac.update(b"\n");
    mac.update(body);
    mac.verify_slice(&signature).map_err(|_| invalid_auth())
}

fn invalid_event() -> ApiError {
    ApiError::bad_request("Invalid integration event")
}

struct ValidatedEvent<'a> {
    event_id: &'a str,
    source_kind: &'a str,
    source_ref: &'a str,
}

fn validate_event<'a>(
    event: &'a Value,
    spec: &ConnectorSpec,
) -> Result<ValidatedEvent<'a>, ApiError> {
    const FIELDS: [&str; 7] = [
        "schema_version",
        "event_id",
        "type",
        "occurred_at",
        "source",
        "subject",
        "data",
    ];
    let object = event
        .as_object()
        .filter(|object| {
            object.len() == FIELDS.len() && FIELDS.iter().all(|key| object.contains_key(*key))
        })
        .ok_or_else(invalid_event)?;
    if object.get("schema_version").and_then(Value::as_u64) != Some(2)
        || !object.get("data").is_some_and(Value::is_object)
    {
        return Err(invalid_event());
    }

    let event_id = object
        .get("event_id")
        .and_then(Value::as_str)
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii() && !byte.is_ascii_control())
        })
        .ok_or_else(invalid_event)?;
    let event_type = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(invalid_event)?;
    let declaration = spec.event_type(event_type).ok_or_else(invalid_event)?;

    let occurred_at = object
        .get("occurred_at")
        .and_then(Value::as_str)
        .ok_or_else(invalid_event)?;
    DateTime::parse_from_rfc3339(occurred_at).map_err(|_| invalid_event())?;

    let source = object
        .get("source")
        .and_then(Value::as_object)
        .filter(|source| {
            source.len() == 2 && source.contains_key("kind") && source.contains_key("ref")
        })
        .ok_or_else(invalid_event)?;
    let source_kind = source
        .get("kind")
        .and_then(Value::as_str)
        .filter(|kind| *kind == declaration.source_kind.as_str())
        .ok_or_else(invalid_event)?;
    let source_ref = source
        .get("ref")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty() && value.len() <= 128)
        .ok_or_else(invalid_event)?;

    let subject = object
        .get("subject")
        .and_then(Value::as_object)
        .filter(|subject| {
            subject.len() == declaration.subject_fields.len()
                && declaration
                    .subject_fields
                    .iter()
                    .all(|field| subject.contains_key(field))
        })
        .ok_or_else(invalid_event)?;
    if declaration.subject_fields.iter().any(|field| {
        !subject
            .get(field)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty() && value.len() <= 128)
    }) {
        return Err(invalid_event());
    }

    Ok(ValidatedEvent {
        event_id,
        source_kind,
        source_ref,
    })
}

/// Starts the queue worker after built-in and plugin node executors are registered.
pub fn spawn_worker(state: Arc<AppState>) -> JoinHandle<()> {
    let worker_id = Uuid::now_v7().to_string();
    tokio::spawn(async move {
        let mut next_recovery = Instant::now();
        loop {
            if Instant::now() >= next_recovery {
                if state
                    .storage
                    .recover_expired_integration_runs(Utc::now())
                    .await
                    .is_err()
                {
                    warn!("Integration worker could not recover expired runs");
                }
                next_recovery = Instant::now() + RECOVERY_INTERVAL;
            }

            let now = Utc::now();
            match state
                .storage
                .claim_integration_run(
                    &worker_id,
                    now,
                    now + ChronoDuration::seconds(RUN_LEASE_SECONDS),
                )
                .await
            {
                Ok(Some(run)) => process_claimed_run(Arc::clone(&state), &worker_id, run).await,
                Ok(None) => time::sleep(POLL_INTERVAL).await,
                Err(_) => {
                    warn!("Integration worker could not claim a run");
                    time::sleep(ERROR_BACKOFF).await;
                }
            }
        }
    })
}

async fn process_claimed_run(state: Arc<AppState>, worker_id: &str, run: IntegrationRunClaim) {
    let run_id = run.run_id;
    let execution = execute_run(&state, &run);
    tokio::pin!(execution);
    let mut refresh = time::interval_at(Instant::now() + LEASE_REFRESH, LEASE_REFRESH);
    let mut lease_lost = false;
    let outcome = loop {
        tokio::select! {
            biased;
            outcome = &mut execution => break outcome,
            _ = refresh.tick(), if !lease_lost => {
                let now = Utc::now();
                match state.storage.refresh_integration_run_lease(
                    run_id,
                    worker_id,
                    now,
                    now + ChronoDuration::seconds(RUN_LEASE_SECONDS),
                ).await {
                    Ok(true) => {}
                    Ok(false) => {
                        lease_lost = true;
                        state.engine.cancel_execution(run_id).await;
                    }
                    Err(_) => warn!(run_id = %run_id, "Integration worker could not refresh a run lease"),
                }
            }
        }
    };
    if lease_lost {
        return;
    }

    let outcome = match outcome {
        Ok(IntegrationExecution::Suspended {
            checkpoint,
            snapshot,
            trigger_node_id,
        }) => {
            let job_id = Uuid::now_v7();
            let now = Utc::now();
            let next_poll_at = match crate::flow_jobs::checkpoint_next_poll_at(&checkpoint) {
                Ok(next_poll_at) => next_poll_at,
                Err(_) => {
                    warn!(run_id = %run_id, "Suspended connector flow has an invalid checkpoint");
                    return;
                }
            };
            let checkpoint = match crate::flow_jobs::seal_checkpoint(
                &state,
                run.workspace_id,
                job_id,
                &checkpoint,
            ) {
                Ok(checkpoint) => checkpoint,
                Err(_) => {
                    warn!(run_id = %run_id, "Could not encrypt suspended connector flow checkpoint");
                    return;
                }
            };
            let continuation = NewFlowContinuation {
                job_id,
                trace_id: run.run_id,
                workspace_id: run.workspace_id,
                flow_id: run.flow_id,
                snapshot: *snapshot,
                trigger_node_id: Some(trigger_node_id),
                checkpoint,
                next_poll_at,
                integration_run_id: Some(run.run_id),
            };
            match state
                .storage
                .enqueue_integration_flow_continuation(continuation, worker_id, now)
                .await
            {
                Ok(true) => return,
                Ok(false) => {
                    warn!(run_id = %run_id, "Connector lease expired before continuation was saved");
                    return;
                }
                Err(_) => {
                    warn!(run_id = %run_id, "Could not atomically save connector continuation");
                    return;
                }
            }
        }
        Ok(IntegrationExecution::Terminal(outcome)) => outcome,
        Err(_) => {
            let now = Utc::now();
            match state
                .storage
                .complete_integration_run(
                    run_id,
                    worker_id,
                    IntegrationRunState::Failed,
                    now,
                    Some("Flow could not be started"),
                    now,
                )
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    warn!(run_id = %run_id, "Integration run lease expired before finalization")
                }
                Err(_) => warn!(run_id = %run_id, "Integration worker could not finalize a run"),
            }
            return;
        }
    };
    let (status, error) = match outcome {
        ExecutionOutcome::Completed => (IntegrationRunState::Completed, None),
        ExecutionOutcome::Failed(_) => (IntegrationRunState::Failed, Some("Flow execution failed")),
        ExecutionOutcome::Stopped => (IntegrationRunState::Failed, Some("Flow execution stopped")),
        ExecutionOutcome::Suspended(_) => {
            (IntegrationRunState::Failed, Some("Invalid flow suspension"))
        }
    };
    let now = Utc::now();
    match state
        .storage
        .complete_integration_run(run_id, worker_id, status, now, error, now)
        .await
    {
        Ok(true) => {}
        Ok(false) => warn!(run_id = %run_id, "Integration run lease expired before finalization"),
        Err(_) => warn!(run_id = %run_id, "Integration worker could not finalize a run"),
    }
}

async fn execute_run(
    state: &AppState,
    run: &IntegrationRunClaim,
) -> Result<IntegrationExecution, &'static str> {
    let snapshot = state
        .storage
        .get_deployment_revision_in_workspace(run.workspace_id, run.flow_id, run.revision_id)
        .await
        .map_err(|_| "Pinned deployment could not be loaded")?
        .ok_or("Pinned deployment was not found")?;
    let hook_routes =
        routes::collect_hook_routes(&snapshot).map_err(|_| "Pinned trigger is invalid")?;
    if hook_routes.len() != 1 {
        return Err("Pinned trigger is invalid");
    }
    let route = &hook_routes[0];
    let trigger_node_id = route.node_id.clone();
    let (mut flow, id_map) = routes::canvas_to_flow(
        &snapshot,
        run.workspace_id,
        state.vault.as_ref(),
        &state.plugin_nodes(),
    )
    .await
    .map_err(|_| "Pinned flow could not be compiled")?;
    let trigger_id = id_map
        .get(&trigger_node_id)
        .copied()
        .ok_or("Pinned trigger was not found")?;
    routes::restrict_to_trigger(&mut flow, trigger_id);

    let trigger_payload = serde_json::json!({
        "method": route.method,
        "path": route.path,
        "headers": Map::<String, Value>::new(),
        "query": Map::<String, Value>::new(),
        "body": run.event_body.clone(),
    });
    let trigger_message = FlowMessage::new(Uuid::nil(), "hook", trigger_payload, run.run_id);
    let outcome = state
        .engine
        .execute_durable_and_wait(flow, Some(trigger_message), run.run_id)
        .await
        .map_err(|_| "Flow could not be started")?;
    match outcome {
        ExecutionOutcome::Suspended(checkpoint) => Ok(IntegrationExecution::Suspended {
            checkpoint: Box::new(checkpoint),
            snapshot: Box::new(snapshot),
            trigger_node_id,
        }),
        outcome => Ok(IntegrationExecution::Terminal(outcome)),
    }
}
