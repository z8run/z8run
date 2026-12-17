//! Workspace-scoped Flyte 2 RPC transport and durable CreateRun idempotency.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use z8run_core::egress::{self, EgressClient};
use z8run_core::flyte2::{
    inputs_to_literals, Flyte2CreateRequest, Flyte2Gateway, FlyteRunOutcome, FlyteRunResult,
};
use z8run_storage::credential_vault::CredentialVault;
use z8run_storage::repository::{
    FlowRepository, FlyteRunCreateOutcome, FlyteRunRecord, FlyteRunState, FlyteRunUpdate,
    NewFlyteRun,
};

const RPC_TIMEOUT: Duration = Duration::from_secs(30);

/// Flyte RPC adapter. It stores the request identity before any CreateRun I/O.
pub struct ApiFlyte2Gateway {
    storage: Arc<dyn FlowRepository>,
    vault: Arc<dyn CredentialVault>,
    client: Arc<EgressClient>,
}

impl ApiFlyte2Gateway {
    pub fn new(storage: Arc<dyn FlowRepository>, vault: Arc<dyn CredentialVault>) -> Self {
        let policy = egress::client_no_redirects().policy().clone();
        Self::with_client(
            storage,
            vault,
            Arc::new(EgressClient::new_no_redirects(policy)),
        )
    }

    /// Uses the supplied no-redirect client; tests can provide an isolated policy.
    pub fn with_client(
        storage: Arc<dyn FlowRepository>,
        vault: Arc<dyn CredentialVault>,
        client: Arc<EgressClient>,
    ) -> Self {
        Self {
            storage,
            vault,
            client,
        }
    }

    async fn get_details(
        &self,
        workspace_id: Uuid,
        record: &FlyteRunRecord,
    ) -> Result<FlyteRunResult, String> {
        let token = self
            .vault
            .retrieve_in_workspace(workspace_id, &record.vault_key)
            .await
            .map_err(|_| "Flyte credential is unavailable in this workspace".to_string())?;
        let url = rpc_url(&record.server_url, "GetRunDetails")?;
        let body = json!({
            "runId": {
                "org": record.org,
                "project": record.project,
                "domain": record.domain,
                "name": record.run_id,
            }
        });
        let response = self
            .client
            .post(url.as_str())
            .map_err(|error| error.to_string())?
            .bearer_auth(token)
            .timeout(RPC_TIMEOUT)
            .json(&body)
            .send()
            .await
            .map_err(|error| {
                format!(
                    "Flyte GetRunDetails request failed: {}",
                    egress::describe(&error)
                )
            })?;
        if !response.status().is_success() {
            return Err(format!(
                "Flyte GetRunDetails returned HTTP {}",
                response.status().as_u16()
            ));
        }
        let response: Value = self
            .client
            .read_json(response)
            .await
            .map_err(|error| format!("Flyte GetRunDetails response was invalid: {error}"))?;
        let phase = response
            .pointer("/details/action/status/phase")
            .and_then(Value::as_str)
            .unwrap_or("ACTION_PHASE_UNSPECIFIED")
            .to_string();
        let (status, outcome) = phase_state(&phase);
        let output_uri = response
            .pointer("/details/action/attempts")
            .and_then(Value::as_array)
            .and_then(|attempts| attempts.last())
            .and_then(|attempt| attempt.pointer("/outputs/outputUri"))
            .and_then(Value::as_str)
            .filter(|uri| !uri.is_empty())
            .map(str::to_owned);
        self.storage
            .update_flyte_run(FlyteRunUpdate {
                workspace_id,
                flow_id: record.flow_id,
                trace_id: record.trace_id,
                node_id: record.node_id,
                status,
                phase: &phase,
                output_uri: output_uri.as_deref(),
            })
            .await
            .map_err(|_| "Could not persist Flyte run status".to_string())?;
        Ok(FlyteRunResult {
            run_id: record.run_id.clone(),
            phase,
            outcome,
            output_uri,
            poll_seconds: record.poll_seconds,
            max_wait_at: record.max_wait_at,
        })
    }
}

#[async_trait::async_trait]
impl Flyte2Gateway for ApiFlyte2Gateway {
    async fn create_run(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        trace_id: Uuid,
        node_id: Uuid,
        request: Flyte2CreateRequest,
    ) -> Result<FlyteRunResult, String> {
        let server_url = validate_server_url(&request.server_url)?;
        let vault_key = request
            .bearer_token_ref
            .strip_prefix("vault:")
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .ok_or_else(|| "Flyte bearerToken must reference a workspace vault key".to_string())?;
        let literals = inputs_to_literals(&request.inputs)?;
        let literals_json = serde_json::to_vec(&literals)
            .map_err(|_| "Could not encode Flyte inputs".to_string())?;
        let input_hash = hex::encode(Sha256::digest(literals_json));
        let mut identity = Sha256::new();
        for id in [workspace_id, flow_id, trace_id, node_id] {
            identity.update(id.as_bytes());
        }
        let run_id = format!("z8-{}", hex::encode(&identity.finalize()[..16]));
        let now = Utc::now();
        let poll_seconds = request.poll_seconds.max(1);
        let max_wait_at = now
            .checked_add_signed(chrono::Duration::hours(i64::from(request.max_wait_hours)))
            .ok_or_else(|| "Flyte max-wait exceeds supported time range".to_string())?;
        let new_run = NewFlyteRun {
            workspace_id,
            flow_id,
            trace_id,
            node_id,
            run_id: run_id.clone(),
            server_url: server_url.to_string(),
            vault_key: vault_key.to_string(),
            org: request.org,
            project: request.project,
            domain: request.domain,
            task_name: request.task_name,
            task_version: request.task_version,
            input_hash,
            poll_seconds,
            max_wait_at,
            created_at: now,
        };
        let record = match self
            .storage
            .begin_flyte_run(new_run)
            .await
            .map_err(|_| "Could not reserve the Flyte run identity".to_string())?
        {
            FlyteRunCreateOutcome::Conflict => {
                return Err("Flyte run identity conflicts with an existing request".into());
            }
            FlyteRunCreateOutcome::Existing(record) => {
                return match record.status {
                    FlyteRunState::Creating | FlyteRunState::Indeterminate => {
                        match self.get_details(workspace_id, &record).await {
                            Ok(result) => Ok(result),
                            Err(_) => {
                                self.update_run_state(
                                    &record,
                                    FlyteRunState::Indeterminate,
                                    "CREATE_RUN_REQUIRES_RECONCILIATION",
                                    None,
                                )
                                .await;
                                Ok(FlyteRunResult {
                                    phase: "INDETERMINATE".into(),
                                    ..run_result(&record, FlyteRunOutcome::Indeterminate)
                                })
                            }
                        }
                    }
                    FlyteRunState::Succeeded => Ok(run_result(&record, FlyteRunOutcome::Succeeded)),
                    FlyteRunState::Failed | FlyteRunState::Aborted | FlyteRunState::TimedOut => {
                        Ok(run_result(&record, FlyteRunOutcome::Failed))
                    }
                    FlyteRunState::Running => self.get_details(workspace_id, &record).await,
                };
            }
            FlyteRunCreateOutcome::Created => self
                .storage
                .flyte_run_in_workspace(workspace_id, &run_id)
                .await
                .map_err(|_| "Could not load the reserved Flyte run".to_string())?
                .ok_or_else(|| "Reserved Flyte run disappeared".to_string())?,
        };

        let token = match self
            .vault
            .retrieve_in_workspace(workspace_id, &record.vault_key)
            .await
        {
            Ok(token) => token,
            Err(_) => {
                self.update_run_state(
                    &record,
                    FlyteRunState::Failed,
                    "CREDENTIAL_UNAVAILABLE",
                    None,
                )
                .await;
                return Err("Flyte credential is unavailable in this workspace".into());
            }
        };
        let body = json!({
            "runId": {
                "org": record.org,
                "project": record.project,
                "domain": record.domain,
                "name": record.run_id,
            },
            "taskId": {
                "org": record.org,
                "project": record.project,
                "domain": record.domain,
                "name": record.task_name,
                "version": record.task_version,
            },
            "inputs": { "literals": literals },
        });
        let url = rpc_url(&record.server_url, "CreateRun")?;
        let response = self
            .client
            .post(url.as_str())
            .map_err(|error| error.to_string())?
            .bearer_auth(token)
            .timeout(RPC_TIMEOUT)
            .json(&body)
            .send()
            .await;
        let response = match response {
            Ok(response) if response.status().is_success() => response,
            Ok(response) => {
                let code = response.status().as_u16();
                let state = if code >= 500 {
                    FlyteRunState::Indeterminate
                } else {
                    FlyteRunState::Failed
                };
                self.update_run_state(&record, state, &format!("HTTP_{code}"), None)
                    .await;
                return Ok(run_result(
                    &record,
                    if state == FlyteRunState::Indeterminate {
                        FlyteRunOutcome::Indeterminate
                    } else {
                        FlyteRunOutcome::Failed
                    },
                ));
            }
            Err(error) => {
                self.update_run_state(
                    &record,
                    FlyteRunState::Indeterminate,
                    "CREATE_RUN_TRANSPORT_UNKNOWN",
                    None,
                )
                .await;
                tracing::warn!(flow_id = %flow_id, trace_id = %trace_id, node_id = %node_id, error = %egress::describe(&error), "Flyte CreateRun outcome is unknown");
                return Ok(run_result(&record, FlyteRunOutcome::Indeterminate));
            }
        };
        let create_response: Value = match self.client.read_json(response).await {
            Ok(response) => response,
            Err(_) => {
                self.update_run_state(
                    &record,
                    FlyteRunState::Indeterminate,
                    "CREATE_RUN_RESPONSE_UNKNOWN",
                    None,
                )
                .await;
                return Ok(run_result(&record, FlyteRunOutcome::Indeterminate));
            }
        };
        let phase = create_response
            .pointer("/run/action/status/phase")
            .and_then(Value::as_str)
            .unwrap_or("ACTION_PHASE_QUEUED");
        let (status, outcome) = phase_state(phase);
        self.update_run_state(&record, status, phase, None).await;
        if outcome == FlyteRunOutcome::Pending {
            match self.get_details(workspace_id, &record).await {
                Ok(result) => Ok(result),
                Err(_) => Ok(FlyteRunResult {
                    run_id: record.run_id,
                    phase: phase.to_string(),
                    outcome: FlyteRunOutcome::Pending,
                    output_uri: None,
                    poll_seconds: record.poll_seconds,
                    max_wait_at: record.max_wait_at,
                }),
            }
        } else {
            Ok(FlyteRunResult {
                run_id: record.run_id,
                phase: phase.to_string(),
                outcome,
                output_uri: None,
                poll_seconds: record.poll_seconds,
                max_wait_at: record.max_wait_at,
            })
        }
    }

    async fn get_run_details(
        &self,
        workspace_id: Uuid,
        run_id: &str,
    ) -> Result<FlyteRunResult, String> {
        let record = self
            .storage
            .flyte_run_in_workspace(workspace_id, run_id)
            .await
            .map_err(|_| "Could not load Flyte run".to_string())?
            .ok_or_else(|| "Flyte run not found in this workspace".to_string())?;
        self.get_details(workspace_id, &record).await
    }
}

impl ApiFlyte2Gateway {
    async fn update_run_state(
        &self,
        record: &FlyteRunRecord,
        status: FlyteRunState,
        phase: &str,
        output_uri: Option<&str>,
    ) {
        if self
            .storage
            .update_flyte_run(FlyteRunUpdate {
                workspace_id: record.workspace_id,
                flow_id: record.flow_id,
                trace_id: record.trace_id,
                node_id: record.node_id,
                status,
                phase,
                output_uri,
            })
            .await
            .is_err()
        {
            tracing::error!(flow_id = %record.flow_id, trace_id = %record.trace_id, node_id = %record.node_id, "Could not persist Flyte run status");
        }
    }
}

fn run_result(record: &FlyteRunRecord, outcome: FlyteRunOutcome) -> FlyteRunResult {
    FlyteRunResult {
        run_id: record.run_id.clone(),
        phase: record
            .phase
            .clone()
            .unwrap_or_else(|| record.status.as_str().to_ascii_uppercase()),
        outcome,
        output_uri: record.output_uri.clone(),
        poll_seconds: record.poll_seconds,
        max_wait_at: record.max_wait_at,
    }
}

fn phase_state(phase: &str) -> (FlyteRunState, FlyteRunOutcome) {
    if phase.ends_with("SUCCEEDED") || phase.ends_with("RECOVERED") {
        (FlyteRunState::Succeeded, FlyteRunOutcome::Succeeded)
    } else if phase.ends_with("TIMED_OUT") {
        (FlyteRunState::TimedOut, FlyteRunOutcome::Failed)
    } else if phase.ends_with("ABORTED") {
        (FlyteRunState::Aborted, FlyteRunOutcome::Failed)
    } else if phase.ends_with("FAILED") {
        (FlyteRunState::Failed, FlyteRunOutcome::Failed)
    } else {
        (FlyteRunState::Running, FlyteRunOutcome::Pending)
    }
}

fn validate_server_url(raw: &str) -> Result<url::Url, String> {
    let url = url::Url::parse(raw)
        .map_err(|_| "Flyte server URL must be an absolute HTTP(S) origin".to_string())?;
    if !matches!(url.scheme(), "https" | "http")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
    {
        return Err("Flyte server URL must be an absolute HTTP(S) origin".into());
    }
    Ok(url)
}

fn rpc_url(server_url: &str, method: &str) -> Result<url::Url, String> {
    let mut url = validate_server_url(server_url)?;
    url.set_path(&format!("/flyteidl2.workflow.RunService/{method}"));
    Ok(url)
}
