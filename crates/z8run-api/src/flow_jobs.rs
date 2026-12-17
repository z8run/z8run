//! Durable flow-job execution and cron/timer scheduling.

use chrono::{DateTime, Duration as ChronoDuration, LocalResult, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use cron::Schedule;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio::time::{self, Instant};
use tracing::warn;
use uuid::Uuid;
use z8run_core::engine::ExecutionOutcome;
use z8run_core::message::FlowMessage;
use z8run_storage::repository::{FlowJobClaim, FlowJobState, FlowSchedule, NewFlowJob};

use crate::routes;
use crate::state::AppState;

const JOB_LEASE_SECONDS: i64 = 60;
const LEASE_REFRESH: Duration = Duration::from_secs(5);
const RECOVERY_INTERVAL: Duration = Duration::from_secs(15);
const JOB_POLL_INTERVAL: Duration = Duration::from_millis(250);
const SCHEDULER_INTERVAL: Duration = Duration::from_secs(1);

/// Starts the queue worker and scheduler after all node executors are registered.
pub fn spawn_workers(state: Arc<AppState>) -> [JoinHandle<()>; 2] {
    [
        tokio::spawn(worker_loop(Arc::clone(&state))),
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
    state
        .engine
        .execute_and_wait(flow, trigger, job.trace_id)
        .await
        .map_err(crate::error::ApiError::from)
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
}
