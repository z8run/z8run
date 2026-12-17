//! Background recorder that persists flow execution history (FUNC-008).
//!
//! The engine broadcasts execution events regardless of trigger source (API or
//! hooks). This task subscribes to that stream and writes each run's start and
//! completion into the `executions` table via [`ExecutionRepository`], so the
//! last-run status of a flow survives after it leaves the in-memory active set.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::broadcast::error::RecvError;
use tokio::sync::broadcast::Receiver;
use tracing::{debug, warn};
use uuid::Uuid;
use z8run_core::engine::EngineEvent;
use z8run_storage::repository::ExecutionRepository;

/// Spawns the recorder and keeps active execution ownership leases alive.
pub fn spawn(
    mut events: Receiver<EngineEvent>,
    executions: Arc<dyn ExecutionRepository>,
    owner_id: Uuid,
) {
    tokio::spawn(async move {
        let mut in_flight: HashMap<Uuid, Uuid> = HashMap::new();
        let mut heartbeat = tokio::time::interval(Duration::from_secs(5));
        heartbeat.tick().await;

        loop {
            tokio::select! {
                _ = heartbeat.tick() => {
                    if let Err(error) = executions.heartbeat_running(owner_id).await {
                        warn!(%error, %owner_id, "Failed to refresh execution owner lease");
                    }
                }
                received = events.recv() => match received {
                    Ok(EngineEvent::FlowStarted { flow_id, trace_id }) => {
                        if in_flight.contains_key(&trace_id) {
                            continue;
                        }
                        match executions.record_start(flow_id, trace_id, owner_id).await {
                            Ok(execution_id) => {
                                in_flight.insert(trace_id, execution_id);
                            }
                            Err(error) => warn!(%error, %flow_id, "Failed to record execution start"),
                        }
                    }
                    Ok(EngineEvent::FlowCompleted { trace_id, duration_ms, .. }) => {
                        if let Some(execution_id) = in_flight.remove(&trace_id) {
                            if let Err(error) = executions
                                .record_completion(execution_id, owner_id, "completed", duration_ms, None)
                                .await
                            {
                                warn!(%error, "Failed to record execution completion");
                            }
                        }
                    }
                    Ok(EngineEvent::FlowError { trace_id, error, .. }) => {
                        if let Some(execution_id) = in_flight.remove(&trace_id) {
                            if let Err(record_error) = executions
                                .record_completion(execution_id, owner_id, "error", 0, Some(&error))
                                .await
                            {
                                warn!(%record_error, "Failed to record execution error");
                            }
                        }
                    }
                    Ok(EngineEvent::FlowStopped { trace_id, duration_ms, .. }) => {
                        if let Some(execution_id) = in_flight.remove(&trace_id) {
                            if let Err(error) = executions
                                .record_completion(execution_id, owner_id, "stopped", duration_ms, None)
                                .await
                            {
                                warn!(%error, "Failed to record stopped execution");
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(RecvError::Lagged(missed)) => {
                        warn!(missed, "Execution recorder lagged; some runs may be unrecorded");
                    }
                    Err(RecvError::Closed) => {
                        debug!("Engine event stream closed; execution recorder stopping");
                        break;
                    }
                }
            }
        }
    });
}

/// Reconciles PostgreSQL executions after their owner lease expires.
pub fn spawn_stale_reaper(executions: Arc<dyn ExecutionRepository>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        interval.tick().await;
        loop {
            interval.tick().await;
            match executions
                .interrupt_stale_running(
                    chrono::Utc::now() - chrono::Duration::seconds(15),
                    "Interrupted: the owning server stopped while this run was in progress",
                )
                .await
            {
                Ok(0) => {}
                Ok(count) => warn!(
                    executions = count,
                    "Interrupted runs with expired owner leases"
                ),
                Err(error) => warn!(%error, "Could not reconcile expired execution owner leases"),
            }
        }
    });
}
