//! Durable flow-job execution and cron/timer scheduling.

use chrono::{DateTime, Duration as ChronoDuration, LocalResult, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use cron::Schedule;
use serde::Deserialize;
use serde_json::Value;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio::time::{self, Instant};
use tracing::warn;
use uuid::Uuid;
use z8run_core::engine::{ExecutionOutcome, FlowExecutionCheckpoint};
use z8run_core::flyte2::{Flyte2Gateway, FlyteRunOutcome, FlyteRunResult};
use z8run_core::message::FlowMessage;
use z8run_storage::repository::{
    EncryptedFlowCheckpoint, FlowJobClaim, FlowJobState, FlowSchedule, NewFlowJob,
};

use crate::routes;
use crate::state::AppState;

const JOB_LEASE_SECONDS: i64 = 60;
const LEASE_REFRESH: Duration = Duration::from_secs(5);
const RECOVERY_INTERVAL: Duration = Duration::from_secs(15);
const JOB_POLL_INTERVAL: Duration = Duration::from_millis(250);
const SCHEDULER_INTERVAL: Duration = Duration::from_secs(1);
const MAX_FLYTE_POLL_SECONDS: u32 = 300;
/// Starts queue, external-wait and scheduler workers after nodes are registered.
pub fn spawn_workers(state: Arc<AppState>) -> [JoinHandle<()>; 3] {
    [
        tokio::spawn(worker_loop(Arc::clone(&state))),
        tokio::spawn(waiting_external_loop(Arc::clone(&state))),
        tokio::spawn(scheduler_loop(state)),
    ]
}

/// Builds immutable schedule records from trigger nodes in a saved canvas snapshot.
pub(crate) fn schedules_from_snapshot(
    snapshot: &z8run_core::flow::Flow,
    workspace_id: Uuid,
    flow_id: Uuid,
    after: DateTime<Utc>,
) -> Result<Vec<FlowSchedule>, crate::error::ApiError> {
    let Some(nodes) = snapshot
        .metadata
        .positions
        .get("canvas_nodes")
        .and_then(serde_json::Value::as_array)
    else {
        return Ok(Vec::new());
    };

    nodes
        .iter()
        .filter_map(|node| {
            let node_type = node["data"]["type"].as_str().unwrap_or("");
            matches!(node_type, "cron-trigger" | "timer").then_some((node, node_type))
        })
        .map(|(node, node_type)| {
            let trigger_node_id =
                node["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| {
                        crate::error::ApiError::bad_request("Scheduled trigger needs a canvas id")
                    })?;
            let config = node["data"]["config"].clone();
            let next_fire_at = next_schedule_time(node_type, &config, after)
                .map_err(crate::error::ApiError::bad_request)?;
            Ok(FlowSchedule {
                workspace_id,
                flow_id,
                trigger_node_id: trigger_node_id.to_string(),
                trigger_type: node_type.to_string(),
                snapshot: snapshot.clone(),
                config,
                next_fire_at,
            })
        })
        .collect()
}

fn next_schedule_time(
    trigger_type: &str,
    config: &serde_json::Value,
    after: DateTime<Utc>,
) -> Result<DateTime<Utc>, String> {
    match trigger_type {
        "timer" => {
            let interval = match config.get("interval") {
                None => 5_000,
                Some(value) => value
                    .as_u64()
                    .ok_or_else(|| "Timer interval must be an integer".to_string())?,
            };
            let unit = match config.get("unit") {
                None => "ms",
                Some(value) => value
                    .as_str()
                    .ok_or_else(|| "Timer unit must be a string".to_string())?,
            };
            let multiplier = match unit {
                "ms" => 1_u64,
                "s" => 1_000,
                "m" => 60_000,
                _ => return Err("Timer unit must be ms, s, or m".into()),
            };
            let millis = interval
                .checked_mul(multiplier)
                .filter(|millis| *millis >= 100)
                .and_then(|millis| i64::try_from(millis).ok())
                .ok_or_else(|| {
                    "Timer interval must be at least 100ms and fit in a signed duration".to_string()
                })?;
            after
                .checked_add_signed(ChronoDuration::milliseconds(millis))
                .ok_or_else(|| "Timer schedule exceeds the supported date range".into())
        }
        "cron-trigger" => {
            let expression = match config.get("cron") {
                None => "0 * * * *",
                Some(value) => value
                    .as_str()
                    .ok_or_else(|| "Cron expression must be a string".to_string())?,
            };
            let field_count = expression.split_whitespace().count();
            let normalized = match field_count {
                5 | 6 => format!("0 {expression}"),
                _ => return Err("Cron expression must have five fields and optional year".into()),
            };
            let timezone = match config.get("timezone") {
                None => "UTC",
                Some(value) => value
                    .as_str()
                    .ok_or_else(|| "Cron timezone must be a string".to_string())?,
            };
            let timezone = Tz::from_str(timezone)
                .map_err(|_| "Cron timezone must be a valid IANA timezone".to_string())?;
            let schedule = Schedule::from_str(&normalized)
                .map_err(|_| "Cron expression is invalid".to_string())?;
            let local_after = after.with_timezone(&timezone);
            let mut next = schedule
                .after(&local_after)
                .next()
                .map(|time| time.with_timezone(&Utc));
            if matches!(
                timezone.from_local_datetime(&local_after.naive_local()),
                LocalResult::Ambiguous(_, _)
            ) {
                let hour_start = local_after
                    .naive_local()
                    .date()
                    .and_hms_opt(local_after.hour(), 0, 0)
                    .expect("local hour is valid");
                let hour_end = hour_start + ChronoDuration::hours(1);
                let before_hour = Utc.from_utc_datetime(&(hour_start - ChronoDuration::seconds(1)));
                for candidate in schedule.after(&before_hour) {
                    let local_time = candidate.naive_utc();
                    if local_time >= hour_end {
                        break;
                    }
                    if let LocalResult::Ambiguous(_, second) =
                        timezone.from_local_datetime(&local_time)
                    {
                        let second = second.with_timezone(&Utc);
                        if second > after && next.as_ref().is_none_or(|current| second < *current) {
                            next = Some(second);
                        }
                    }
                }
            }
            next.ok_or_else(|| "Cron expression has no future occurrence".into())
        }
        _ => Err("Unsupported schedule trigger".into()),
    }
}

async fn worker_loop(state: Arc<AppState>) {
    let worker_id = Uuid::now_v7().to_string();
    let mut next_recovery = Instant::now();
    loop {
        if Instant::now() >= next_recovery {
            if state
                .storage
                .recover_expired_flow_jobs(Utc::now())
                .await
                .is_err()
            {
                warn!("Flow-job worker could not recover expired jobs");
            }
            next_recovery = Instant::now() + RECOVERY_INTERVAL;
        }

        let now = Utc::now();
        match state
            .storage
            .claim_flow_job(
                &worker_id,
                now,
                now + ChronoDuration::seconds(JOB_LEASE_SECONDS),
            )
            .await
        {
            Ok(Some(job)) => process_claimed_job(Arc::clone(&state), &worker_id, job).await,
            Ok(None) => time::sleep(JOB_POLL_INTERVAL).await,
            Err(_) => {
                warn!("Flow-job worker could not claim a job");
                time::sleep(Duration::from_secs(5)).await;
            }
        }
    }
}

async fn waiting_external_loop(state: Arc<AppState>) {
    let worker_id = Uuid::now_v7().to_string();
    loop {
        let now = Utc::now();
        match state
            .storage
            .claim_waiting_external_flow_job(
                &worker_id,
                now,
                now + ChronoDuration::seconds(JOB_LEASE_SECONDS),
            )
            .await
        {
            Ok(Some(job)) => {
                process_waiting_external_job(Arc::clone(&state), &worker_id, job).await;
            }
            Ok(None) => time::sleep(JOB_POLL_INTERVAL).await,
            Err(_) => {
                warn!("External-wait worker could not claim a flow job");
                time::sleep(Duration::from_secs(5)).await;
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct FlyteWaitToken {
    run_id: String,
    poll_seconds: u32,
    max_wait_at: DateTime<Utc>,
    next_poll_at: DateTime<Utc>,
}

fn parse_flyte_wait_token(token: &Value) -> Result<FlyteWaitToken, String> {
    let wait: FlyteWaitToken = serde_json::from_value(token.clone())
        .map_err(|_| "invalid persisted Flyte wait token".to_string())?;
    if wait.run_id.trim().is_empty() || !(1..=MAX_FLYTE_POLL_SECONDS).contains(&wait.poll_seconds) {
        return Err("invalid persisted Flyte wait token".into());
    }
    Ok(wait)
}

pub(crate) fn checkpoint_next_poll_at(
    checkpoint: &FlowExecutionCheckpoint,
) -> Result<DateTime<Utc>, String> {
    checkpoint
        .suspended
        .iter()
        .map(|call| {
            let wait = parse_flyte_wait_token(&call.token)?;
            Ok(wait.next_poll_at.min(wait.max_wait_at))
        })
        .collect::<Result<Vec<_>, String>>()?
        .into_iter()
        .min()
        .ok_or_else(|| "suspended checkpoint has no external calls".into())
}

async fn process_waiting_external_job(state: Arc<AppState>, worker_id: &str, job: FlowJobClaim) {
    let Some(encrypted) = job.checkpoint.as_ref() else {
        finish_waiting_job(&state, worker_id, &job, "encrypted checkpoint is missing").await;
        return;
    };
    let mut checkpoint = match open_checkpoint(&state, &job, encrypted) {
        Ok(checkpoint) => checkpoint,
        Err(_) => {
            finish_waiting_job(
                &state,
                worker_id,
                &job,
                "encrypted checkpoint could not be read",
            )
            .await;
            return;
        }
    };

    if checkpoint.suspended.is_empty() {
        queue_resume(&state, worker_id, &job, &checkpoint).await;
        return;
    }
    let waits = match checkpoint
        .suspended
        .iter()
        .map(|call| parse_flyte_wait_token(&call.token))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(waits) => waits,
        Err(_) => {
            finish_waiting_job(
                &state,
                worker_id,
                &job,
                "persisted Flyte wait token is invalid",
            )
            .await;
            return;
        }
    };
    let Some((index, wait)) = waits
        .iter()
        .enumerate()
        .min_by_key(|(_, wait)| wait.next_poll_at.min(wait.max_wait_at))
    else {
        finish_waiting_job(
            &state,
            worker_id,
            &job,
            "suspended checkpoint has no external calls",
        )
        .await;
        return;
    };
    let call = checkpoint.suspended[index].clone();
    let now = Utc::now();
    let result = if wait.max_wait_at <= now {
        Some(max_wait_result(wait))
    } else if wait.next_poll_at > now {
        None
    } else {
        match state
            .flyte2_gateway
            .get_run_details(job.workspace_id, &wait.run_id)
            .await
        {
            Ok(result) if result.outcome != FlyteRunOutcome::Pending => Some(result),
            Ok(_) | Err(_) if Utc::now() >= wait.max_wait_at => Some(max_wait_result(wait)),
            Ok(_) | Err(_) => {
                update_next_poll(&mut checkpoint, index, wait, Utc::now());
                defer_checkpoint(&state, worker_id, &job, &checkpoint).await;
                return;
            }
        }
    };

    let Some(result) = result else {
        defer_checkpoint(&state, worker_id, &job, &checkpoint).await;
        return;
    };
    let (mut flow, id_map) = match routes::canvas_to_flow(
        &job.snapshot,
        job.workspace_id,
        state.vault.as_ref(),
        &state.plugin_nodes(),
    )
    .await
    {
        Ok(flow) => flow,
        Err(_) => {
            finish_waiting_job(
                &state,
                worker_id,
                &job,
                "flow snapshot could not be resumed",
            )
            .await;
            return;
        }
    };
    if let Some(canvas_id) = job.trigger_node_id.as_deref() {
        let Some(trigger_id) = id_map.get(canvas_id).copied() else {
            finish_waiting_job(
                &state,
                worker_id,
                &job,
                "scheduled trigger is missing from snapshot",
            )
            .await;
            return;
        };
        routes::restrict_to_trigger(&mut flow, trigger_id);
    }
    let outputs =
        z8run_core::nodes::flyte2::resume_output_messages(&call.input, call.node_id, &result);
    if !checkpoint.resolve_suspension(&flow, call.node_id, call.input.id, outputs) {
        finish_waiting_job(
            &state,
            worker_id,
            &job,
            "Flyte checkpoint invocation could not be resolved",
        )
        .await;
        return;
    }
    if checkpoint.suspended.is_empty() {
        queue_resume(&state, worker_id, &job, &checkpoint).await;
    } else {
        defer_checkpoint(&state, worker_id, &job, &checkpoint).await;
    }
}

fn max_wait_result(wait: &FlyteWaitToken) -> FlyteRunResult {
    FlyteRunResult {
        run_id: wait.run_id.clone(),
        phase: "MAX_WAIT_EXCEEDED".into(),
        outcome: FlyteRunOutcome::Failed,
        output_uri: None,
        poll_seconds: wait.poll_seconds,
        max_wait_at: wait.max_wait_at,
    }
}

fn update_next_poll(
    checkpoint: &mut FlowExecutionCheckpoint,
    index: usize,
    wait: &FlyteWaitToken,
    now: DateTime<Utc>,
) {
    let next_poll_at = now + ChronoDuration::seconds(i64::from(wait.poll_seconds));
    checkpoint.suspended[index].token["next_poll_at"] = Value::String(next_poll_at.to_rfc3339());
}

async fn process_claimed_job(state: Arc<AppState>, worker_id: &str, job: FlowJobClaim) {
    let job_id = job.job_id;
    match state
        .storage
        .flow_job_cancel_requested(job_id, worker_id)
        .await
    {
        Ok(false) => {}
        Ok(true) => {
            finalize_job(
                &state,
                worker_id,
                job_id,
                FlowJobState::Stopped,
                Some("stopped before execution"),
            )
            .await;
            return;
        }
        Err(_) => {
            warn!(job_id = %job_id, "Could not check flow-job cancellation before execution");
            return;
        }
    }

    let execution = execute_job(&state, &job);
    tokio::pin!(execution);
    let mut refresh = time::interval_at(Instant::now() + LEASE_REFRESH, LEASE_REFRESH);
    let (outcome, abandon) = loop {
        tokio::select! {
            biased;
            result = &mut execution => break (Some(result), false),
            _ = refresh.tick() => {
                let now = Utc::now();
                let refreshed = state.storage.refresh_flow_job_lease(
                    job_id,
                    worker_id,
                    now,
                    now + ChronoDuration::seconds(JOB_LEASE_SECONDS),
                ).await;
                match refreshed {
                    Ok(true) => {}
                    Ok(false) | Err(_) => {
                        warn!(job_id = %job_id, "Flow-job worker could not refresh its lease");
                        state.engine.cancel_execution(job.trace_id).await;
                        break (None, true);
                    }
                }
                match state.storage.flow_job_cancel_requested(job_id, worker_id).await {
                    Ok(true) => {
                        state.engine.cancel_execution(job.trace_id).await;
                    }
                    Ok(false) => {}
                    Err(_) => {
                        warn!(job_id = %job_id, "Could not check flow-job cancellation");
                        state.engine.cancel_execution(job.trace_id).await;
                        break (None, true);
                    }
                }
            }
        }
    };
    if abandon {
        return;
    }

    let Some(outcome) = outcome else { return };
    match outcome {
        Ok(ExecutionOutcome::Completed) => {
            finalize_job(&state, worker_id, job_id, FlowJobState::Completed, None).await
        }
        Ok(ExecutionOutcome::Stopped) => {
            finalize_job(
                &state,
                worker_id,
                job_id,
                FlowJobState::Stopped,
                Some("flow execution stopped"),
            )
            .await
        }
        Ok(ExecutionOutcome::Suspended(checkpoint)) => {
            suspend_job(&state, worker_id, job_id, job.workspace_id, &checkpoint).await
        }
        Ok(ExecutionOutcome::Failed(_)) | Err(_) => {
            finalize_job(
                &state,
                worker_id,
                job_id,
                FlowJobState::Failed,
                Some("flow execution failed"),
            )
            .await
        }
    }
}

async fn execute_job(
    state: &AppState,
    job: &FlowJobClaim,
) -> Result<ExecutionOutcome, crate::error::ApiError> {
    let (mut flow, id_map) = routes::canvas_to_flow(
        &job.snapshot,
        job.workspace_id,
        state.vault.as_ref(),
        &state.plugin_nodes(),
    )
    .await?;
    let trigger = match job.trigger_node_id.as_deref() {
        Some(canvas_id) => {
            let trigger_id = id_map.get(canvas_id).copied().ok_or_else(|| {
                crate::error::ApiError::bad_request(
                    "Scheduled trigger is missing from its snapshot",
                )
            })?;
            routes::restrict_to_trigger(&mut flow, trigger_id);
            Some(FlowMessage::new(
                trigger_id,
                "trigger",
                job.trigger_payload
                    .clone()
                    .unwrap_or_else(|| serde_json::json!({})),
                job.trace_id,
            ))
        }
        None => None,
    };
    if let Some(encrypted) = job.checkpoint.as_ref() {
        let checkpoint = open_checkpoint(state, job, encrypted)
            .map_err(|_| crate::error::ApiError::internal("Flow checkpoint could not be read"))?;
        state
            .engine
            .execute_resumed_and_wait(flow, job.trace_id, checkpoint)
            .await
            .map_err(crate::error::ApiError::from)
    } else {
        state
            .engine
            .execute_durable_and_wait(flow, trigger, job.trace_id)
            .await
            .map_err(crate::error::ApiError::from)
    }
}

fn checkpoint_aad(workspace_id: Uuid, job_id: Uuid) -> String {
    format!("z8run-flow-job-checkpoint:v1:{workspace_id}:{job_id}")
}

pub(crate) fn seal_checkpoint(
    state: &AppState,
    workspace_id: Uuid,
    job_id: Uuid,
    checkpoint: &FlowExecutionCheckpoint,
) -> Result<EncryptedFlowCheckpoint, String> {
    let plaintext = serde_json::to_vec(checkpoint)
        .map_err(|_| "flow checkpoint serialization failed".to_string())?;
    let aad = checkpoint_aad(workspace_id, job_id);
    let (ciphertext, nonce) = state
        .checkpoint_crypto
        .encrypt_with_aad(&plaintext, aad.as_bytes())
        .map_err(|_| "flow checkpoint encryption failed".to_string())?;
    Ok(EncryptedFlowCheckpoint { ciphertext, nonce })
}

fn open_checkpoint(
    state: &AppState,
    job: &FlowJobClaim,
    encrypted: &EncryptedFlowCheckpoint,
) -> Result<FlowExecutionCheckpoint, String> {
    let aad = checkpoint_aad(job.workspace_id, job.job_id);
    let plaintext = state
        .checkpoint_crypto
        .decrypt_with_aad(&encrypted.ciphertext, &encrypted.nonce, aad.as_bytes())
        .map_err(|_| "flow checkpoint decryption failed".to_string())?;
    serde_json::from_slice(&plaintext).map_err(|_| "flow checkpoint parsing failed".to_string())
}

async fn suspend_job(
    state: &AppState,
    worker_id: &str,
    job_id: Uuid,
    workspace_id: Uuid,
    checkpoint: &FlowExecutionCheckpoint,
) {
    if checkpoint.suspended.is_empty() {
        finalize_job(
            state,
            worker_id,
            job_id,
            FlowJobState::Failed,
            Some("empty external-wait checkpoint"),
        )
        .await;
        return;
    }
    let next_poll_at = match checkpoint_next_poll_at(checkpoint) {
        Ok(next_poll_at) => next_poll_at,
        Err(_) => {
            finalize_job(
                state,
                worker_id,
                job_id,
                FlowJobState::Failed,
                Some("invalid external-wait checkpoint"),
            )
            .await;
            return;
        }
    };
    let encrypted = match seal_checkpoint(state, workspace_id, job_id, checkpoint) {
        Ok(encrypted) => encrypted,
        Err(_) => {
            finalize_job(
                state,
                worker_id,
                job_id,
                FlowJobState::Failed,
                Some("flow checkpoint could not be encrypted"),
            )
            .await;
            return;
        }
    };
    match state
        .storage
        .suspend_flow_job(job_id, worker_id, encrypted, next_poll_at, Utc::now())
        .await
    {
        Ok(true) => {}
        Ok(false) => match state
            .storage
            .flow_job_cancel_requested(job_id, worker_id)
            .await
        {
            Ok(true) => {
                finalize_job(
                    state,
                    worker_id,
                    job_id,
                    FlowJobState::Stopped,
                    Some("flow execution stopped"),
                )
                .await;
            }
            Ok(false) | Err(_) => {
                warn!(job_id = %job_id, "Flow-job lease expired before suspension was saved");
            }
        },
        Err(_) => warn!(job_id = %job_id, "Could not persist suspended flow checkpoint"),
    }
}

async fn queue_resume(
    state: &AppState,
    worker_id: &str,
    job: &FlowJobClaim,
    checkpoint: &FlowExecutionCheckpoint,
) {
    let encrypted = match seal_checkpoint(state, job.workspace_id, job.job_id, checkpoint) {
        Ok(encrypted) => encrypted,
        Err(_) => {
            finish_waiting_job(
                state,
                worker_id,
                job,
                "flow checkpoint could not be encrypted",
            )
            .await;
            return;
        }
    };
    match state
        .storage
        .queue_flow_job_resume(job.job_id, worker_id, encrypted, Utc::now())
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            warn!(job_id = %job.job_id, "External-wait lease expired before resume was queued")
        }
        Err(_) => warn!(job_id = %job.job_id, "Could not queue resumed flow job"),
    }
}

async fn defer_checkpoint(
    state: &AppState,
    worker_id: &str,
    job: &FlowJobClaim,
    checkpoint: &FlowExecutionCheckpoint,
) {
    let next_poll_at = match checkpoint_next_poll_at(checkpoint) {
        Ok(next_poll_at) => next_poll_at,
        Err(_) => {
            finish_waiting_job(
                state,
                worker_id,
                job,
                "persisted Flyte wait token is invalid",
            )
            .await;
            return;
        }
    };
    let encrypted = match seal_checkpoint(state, job.workspace_id, job.job_id, checkpoint) {
        Ok(encrypted) => encrypted,
        Err(_) => {
            finish_waiting_job(
                state,
                worker_id,
                job,
                "flow checkpoint could not be encrypted",
            )
            .await;
            return;
        }
    };
    match state
        .storage
        .defer_waiting_external_flow_job(job.job_id, worker_id, encrypted, next_poll_at, Utc::now())
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            warn!(job_id = %job.job_id, "External-wait lease expired before poll was deferred")
        }
        Err(_) => warn!(job_id = %job.job_id, "Could not defer external-wait poll"),
    }
}

async fn finish_waiting_job(state: &AppState, worker_id: &str, job: &FlowJobClaim, error: &str) {
    let now = Utc::now();
    match state
        .storage
        .finish_waiting_external_flow_job(
            job.job_id,
            worker_id,
            FlowJobState::Failed,
            now,
            Some(error),
            now,
        )
        .await
    {
        Ok(true) => state
            .engine
            .report_durable_error(job.flow_id, job.trace_id, error),
        Ok(false) => {
            warn!(job_id = %job.job_id, "External-wait lease expired before failure was saved")
        }
        Err(_) => warn!(job_id = %job.job_id, "Could not finalize failed external-wait job"),
    }
}

async fn finalize_job(
    state: &AppState,
    worker_id: &str,
    job_id: Uuid,
    status: FlowJobState,
    error: Option<&str>,
) {
    let now = Utc::now();
    match state
        .storage
        .complete_flow_job(job_id, worker_id, status, now, error, now)
        .await
    {
        Ok(true) => {}
        Ok(false) => warn!(job_id = %job_id, "Flow-job lease expired before finalization"),
        Err(_) => warn!(job_id = %job_id, "Flow-job worker could not finalize a job"),
    }
}

async fn scheduler_loop(state: Arc<AppState>) {
    let mut skip_missed = true;
    loop {
        let now = match state.storage.flow_scheduler_now().await {
            Ok(now) => now,
            Err(_) => {
                warn!("Scheduler could not read database time");
                time::sleep(SCHEDULER_INTERVAL).await;
                continue;
            }
        };
        match state.storage.due_flow_schedules(now).await {
            Ok(schedules) => {
                for schedule in schedules {
                    let next = match next_schedule_time(
                        &schedule.trigger_type,
                        &schedule.config,
                        now,
                    ) {
                        Ok(next) => next,
                        Err(_) => {
                            warn!(flow_id = %schedule.flow_id, trigger = %schedule.trigger_node_id, "Stored flow schedule is invalid");
                            continue;
                        }
                    };
                    if skip_missed {
                        if state
                            .storage
                            .skip_missed_flow_schedule(&schedule, next)
                            .await
                            .is_err()
                        {
                            warn!(flow_id = %schedule.flow_id, trigger = %schedule.trigger_node_id, "Could not advance an overdue schedule after startup");
                        }
                        continue;
                    }

                    let job_id = Uuid::now_v7();
                    let payload = schedule_payload(&schedule, schedule.next_fire_at);
                    let job = NewFlowJob {
                        job_id,
                        workspace_id: schedule.workspace_id,
                        flow_id: schedule.flow_id,
                        snapshot: schedule.snapshot.clone(),
                        trigger_node_id: Some(schedule.trigger_node_id.clone()),
                        trigger_payload: Some(payload),
                        scheduled_at: Some(schedule.next_fire_at),
                    };
                    if state
                        .storage
                        .enqueue_scheduled_flow_job(&schedule, schedule.next_fire_at, next, job)
                        .await
                        .is_err()
                    {
                        warn!(flow_id = %schedule.flow_id, trigger = %schedule.trigger_node_id, "Scheduler could not enqueue an occurrence");
                    }
                }
                if skip_missed {
                    skip_missed = false;
                }
            }
            Err(_) => warn!("Scheduler could not load due flow schedules"),
        }
        time::sleep(SCHEDULER_INTERVAL).await;
    }
}

fn schedule_payload(schedule: &FlowSchedule, fire_at: DateTime<Utc>) -> serde_json::Value {
    match schedule.trigger_type.as_str() {
        "cron-trigger" => serde_json::json!({
            "trigger": "cron",
            "cron": schedule.config.get("cron").and_then(serde_json::Value::as_str).unwrap_or("0 * * * *"),
            "timezone": schedule.config.get("timezone").and_then(serde_json::Value::as_str).unwrap_or("UTC"),
            "timestamp": fire_at.to_rfc3339(),
            "payload": schedule.config.get("payload").cloned().unwrap_or_else(|| serde_json::json!({})),
        }),
        _ => serde_json::json!({
            "trigger": "timer",
            "timestamp": fire_at.to_rfc3339(),
            "tick": 1,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cron_validation_rejects_bad_timezones_and_expressions() {
        let bad_timezone = serde_json::json!({"cron":"0 * * * *", "timezone":"Not/AZone"});
        assert!(next_schedule_time("cron-trigger", &bad_timezone, Utc::now()).is_err());
        let bad_expression = serde_json::json!({"cron":"not cron", "timezone":"UTC"});
        assert!(next_schedule_time("cron-trigger", &bad_expression, Utc::now()).is_err());
    }

    #[test]
    fn six_field_cron_normalizes_seconds_before_optional_year() {
        let config = serde_json::json!({"cron":"0 0 1 1 * 2027", "timezone":"UTC"});
        let after = DateTime::parse_from_rfc3339("2026-12-31T23:59:00Z")
            .unwrap()
            .to_utc();

        assert_eq!(
            next_schedule_time("cron-trigger", &config, after).unwrap(),
            DateTime::parse_from_rfc3339("2027-01-01T00:00:00Z")
                .unwrap()
                .to_utc()
        );
    }

    #[test]
    fn cron_schedule_handles_daylight_saving_transitions() {
        let missing = serde_json::json!({"cron":"30 2 * * *", "timezone":"America/New_York"});
        let before_gap = DateTime::parse_from_rfc3339("2026-03-08T06:59:00Z")
            .unwrap()
            .to_utc();
        let after_gap = next_schedule_time("cron-trigger", &missing, before_gap).unwrap();
        assert_eq!(
            after_gap,
            DateTime::parse_from_rfc3339("2026-03-09T06:30:00Z")
                .unwrap()
                .to_utc()
        );

        let repeated = serde_json::json!({"cron":"30 1 * * *", "timezone":"America/New_York"});
        let first = DateTime::parse_from_rfc3339("2026-11-01T05:29:00Z")
            .unwrap()
            .to_utc();
        let first_fire = next_schedule_time("cron-trigger", &repeated, first).unwrap();
        assert_eq!(
            first_fire,
            DateTime::parse_from_rfc3339("2026-11-01T05:30:00Z")
                .unwrap()
                .to_utc()
        );
        let second_fire = next_schedule_time("cron-trigger", &repeated, first_fire).unwrap();
        assert_eq!(
            second_fire,
            DateTime::parse_from_rfc3339("2026-11-01T06:30:00Z")
                .unwrap()
                .to_utc()
        );
    }
    #[derive(Clone)]
    struct FakeFlyte {
        create_calls: Arc<std::sync::atomic::AtomicUsize>,
        detail_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    async fn fake_create_run(
        axum::extract::State(fake): axum::extract::State<FakeFlyte>,
    ) -> axum::Json<serde_json::Value> {
        fake.create_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        axum::Json(serde_json::json!({
            "run": {"action": {"status": {"phase": "ACTION_PHASE_QUEUED"}}}
        }))
    }

    async fn fake_get_run_details(
        axum::extract::State(fake): axum::extract::State<FakeFlyte>,
    ) -> axum::Json<serde_json::Value> {
        let call = fake
            .detail_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let phase = if call == 0 {
            "ACTION_PHASE_QUEUED"
        } else {
            "ACTION_PHASE_SUCCEEDED"
        };
        axum::Json(serde_json::json!({
            "details": {
                "action": {
                    "status": {"phase": phase},
                    "attempts": [{"outputs": {"outputUri": "s3://flyte-output/result"}}]
                }
            }
        }))
    }

    fn worker_state(
        storage: Arc<z8run_storage::sqlite::SqliteStorage>,
        vault: Arc<z8run_storage::credential_vault::SqliteCredentialVault>,
    ) -> Arc<AppState> {
        let mut state = AppState::new(
            storage.clone(),
            storage.clone(),
            storage.clone(),
            storage,
            vault,
            crate::state::AppStateConfig {
                jwt_secret: "durable-flyte-test-jwt-key".into(),
                port: 0,
                cluster: None,
            },
        );
        state.flyte2_gateway = Arc::new(crate::flyte2::ApiFlyte2Gateway::with_client(
            Arc::clone(&state.storage),
            Arc::clone(&state.vault),
            Arc::new(z8run_core::egress::EgressClient::new_no_redirects(
                z8run_core::egress::EgressPolicy::permissive(),
            )),
        ));
        Arc::new(state)
    }

    #[tokio::test]
    async fn waiting_flyte_job_resumes_after_restart_without_resubmitting_create_run() {
        use axum::routing::post;
        use std::sync::atomic::AtomicUsize;
        use z8run_core::flow::Flow;
        use z8run_storage::credential_vault::{CredentialVault, SqliteCredentialVault};
        use z8run_storage::repository::{
            personal_workspace_id, FlowRepository, NewFlowJob, UserRecord, UserRepository,
        };
        use z8run_storage::sqlite::SqliteStorage;

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let storage = Arc::new(SqliteStorage::from_pool(pool.clone()));
        storage.migrate().await.unwrap();
        let vault = Arc::new(SqliteCredentialVault::new(
            pool,
            "durable-flyte-test-vault-key",
        ));
        let owner_id = Uuid::now_v7();
        storage
            .create_user(&UserRecord {
                id: owner_id,
                email: format!("{owner_id}@example.test"),
                username: format!("user-{}", owner_id.simple()),
                password_hash: "unused".into(),
                roles: vec!["user".into()],
                created_at: Utc::now(),
                updated_at: Utc::now(),
            })
            .await
            .unwrap();
        let workspace_id = personal_workspace_id(owner_id);

        let fake = FakeFlyte {
            create_calls: Arc::new(AtomicUsize::new(0)),
            detail_calls: Arc::new(AtomicUsize::new(0)),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_url = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new()
            .route(
                "/flyteidl2.workflow.RunService/CreateRun",
                post(fake_create_run),
            )
            .route(
                "/flyteidl2.workflow.RunService/GetRunDetails",
                post(fake_get_run_details),
            )
            .with_state(fake.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut snapshot = Flow::new("durable Flyte restart");
        snapshot.metadata.positions.insert(
            "canvas_nodes".into(),
            serde_json::json!([{
                "id": "flyte-node",
                "data": {
                    "type": "flyte2",
                    "label": "Flyte task",
                    "config": {
                        "serverUrl": server_url,
                        "bearerToken": "vault:flyte-token",
                        "org": "acme",
                        "project": "analytics",
                        "domain": "development",
                        "taskName": "summarize",
                        "taskVersion": "v3",
                        "inputs": {"count": 7},
                        "waitForCompletion": true,
                        "pollSeconds": 1,
                        "maxWaitHours": 24
                    }
                }
            }]),
        );
        let flow_id = snapshot.id;
        storage
            .save_flow_in_workspace(workspace_id, &snapshot, Some(owner_id))
            .await
            .unwrap();
        vault
            .store_in_workspace(workspace_id, "flyte-token", "test-token", Some(owner_id))
            .await
            .unwrap();
        let job_id = Uuid::now_v7();
        storage
            .enqueue_flow_job(NewFlowJob {
                job_id,
                workspace_id,
                flow_id,
                snapshot,
                trigger_node_id: None,
                trigger_payload: None,
                scheduled_at: None,
            })
            .await
            .unwrap();

        let first_state = worker_state(Arc::clone(&storage), Arc::clone(&vault));
        first_state.register_flyte2_node().await;
        let now = Utc::now();
        let first_job = storage
            .claim_flow_job(
                "before-restart",
                now,
                now + ChronoDuration::seconds(JOB_LEASE_SECONDS),
            )
            .await
            .unwrap()
            .unwrap();
        process_claimed_job(Arc::clone(&first_state), "before-restart", first_job).await;
        let status: String = sqlx::query_scalar("SELECT status FROM flow_jobs WHERE job_id = ?1")
            .bind(job_id.to_string())
            .fetch_one(storage.pool())
            .await
            .unwrap();
        assert_eq!(status, "waiting_external");
        drop(first_state);

        tokio::time::sleep(Duration::from_millis(1_100)).await;
        let restarted_state = worker_state(Arc::clone(&storage), vault);
        restarted_state.register_flyte2_node().await;
        let now = Utc::now();
        let waiting_job = storage
            .claim_waiting_external_flow_job(
                "after-restart-watcher",
                now,
                now + ChronoDuration::seconds(JOB_LEASE_SECONDS),
            )
            .await
            .unwrap()
            .unwrap();
        process_waiting_external_job(
            Arc::clone(&restarted_state),
            "after-restart-watcher",
            waiting_job,
        )
        .await;

        let now = Utc::now();
        let resumed_job = storage
            .claim_flow_job(
                "after-restart-resume",
                now,
                now + ChronoDuration::seconds(JOB_LEASE_SECONDS),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(resumed_job.checkpoint.is_some());
        process_claimed_job(
            Arc::clone(&restarted_state),
            "after-restart-resume",
            resumed_job,
        )
        .await;

        let status: String = sqlx::query_scalar("SELECT status FROM flow_jobs WHERE job_id = ?1")
            .bind(job_id.to_string())
            .fetch_one(storage.pool())
            .await
            .unwrap();
        assert_eq!(status, "completed");
        assert_eq!(
            fake.create_calls.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        assert_eq!(
            fake.detail_calls.load(std::sync::atomic::Ordering::Relaxed),
            2
        );
        server.abort();
    }
}
