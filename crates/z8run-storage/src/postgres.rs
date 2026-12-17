//! PostgreSQL implementation of the storage repositories.

use sqlx::postgres::{PgPool, PgPoolOptions};
use uuid::Uuid;

use z8run_core::flow::Flow;

use crate::repository::{
    personal_workspace_id, plan_group_memberships, EncryptedFlowCheckpoint, ExecutionRecord,
    ExecutionRepository, FlowJobClaim, FlowJobState, FlowRepository, FlowSchedule,
    FlowWithRevision, FlyteRunCreateOutcome, FlyteRunRecord, FlyteRunState, FlyteRunUpdate,
    GroupMembershipChange, HookRoute, IntegrationIngressContext, IntegrationKeyState,
    IntegrationReceiptOutcome, IntegrationRunClaim, IntegrationRunState, IntegrationRunStatus,
    InviteAcceptOutcome, InvitePreview, MembershipSource, NewFlowContinuation, NewFlowJob,
    NewFlyteRun, NewInvite, NewOpenApiSpec, OpenApiSpecSummary, ResonatePromiseBinding, UserRecord,
    UserRepository, Workspace, WorkspaceGroupMapping, WorkspaceHookMatch, WorkspaceInvite,
    WorkspaceMember, WorkspaceMembership, WorkspaceRepository, WorkspaceRole,
};
use crate::{conflict_or_db, oidc_username, StorageError};

#[derive(sqlx::FromRow)]
struct PgExecutionHistoryRow {
    id: String,
    flow_id: String,
    trace_id: String,
    status: String,
    started_at: chrono::DateTime<chrono::Utc>,
    completed_at: Option<chrono::DateTime<chrono::Utc>>,
    duration_ms: Option<i64>,
    error: Option<String>,
    node_logs: serde_json::Value,
}

#[derive(sqlx::FromRow)]
struct PgFlyteRunRow {
    workspace_id: String,
    flow_id: String,
    trace_id: String,
    node_id: String,
    run_id: String,
    server_url: String,
    vault_key: String,
    org: String,
    project: String,
    domain: String,
    task_name: String,
    task_version: String,
    input_hash: String,
    status: String,
    phase: Option<String>,
    output_uri: Option<String>,
    poll_seconds: i32,
    max_wait_at: chrono::DateTime<chrono::Utc>,
    created_at: chrono::DateTime<chrono::Utc>,
}

impl PgFlyteRunRow {
    fn into_record(self) -> Result<FlyteRunRecord, StorageError> {
        Ok(FlyteRunRecord {
            workspace_id: parse_uuid(&self.workspace_id)?,
            flow_id: parse_uuid(&self.flow_id)?,
            trace_id: parse_uuid(&self.trace_id)?,
            node_id: parse_uuid(&self.node_id)?,
            run_id: self.run_id,
            server_url: self.server_url,
            vault_key: self.vault_key,
            org: self.org,
            project: self.project,
            domain: self.domain,
            task_name: self.task_name,
            task_version: self.task_version,
            input_hash: self.input_hash,
            status: FlyteRunState::parse(&self.status)?,
            phase: self.phase,
            output_uri: self.output_uri,
            poll_seconds: u32::try_from(self.poll_seconds)
                .map_err(|error| StorageError::Serialization(error.to_string()))?,
            max_wait_at: self.max_wait_at,
            created_at: self.created_at,
        })
    }
}

/// PostgreSQL-backed storage for flows and executions.
#[derive(Clone)]
pub struct PgStorage {
    pool: PgPool,
}

impl PgStorage {
    /// Creates a new PostgreSQL storage.
    /// Example URL: `postgres://user:pass@localhost:5432/z8run`
    pub async fn new(database_url: &str) -> Result<Self, StorageError> {
        let pool = PgPoolOptions::new()
            .max_connections(10)
            .connect(database_url)
            .await
            .map_err(|e| {
                StorageError::Database(format!("Failed to connect to PostgreSQL: {}", e))
            })?;

        Ok(Self { pool })
    }

    /// Returns a reference to the underlying connection pool.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Runs migrations on this pool.
    pub async fn migrate(&self) -> Result<(), StorageError> {
        crate::migration::run_pg_migrations(&self.pool).await
    }
    async fn history_rows(
        &self,
        flow_id: Uuid,
        limit: usize,
    ) -> Result<Vec<ExecutionRecord>, StorageError> {
        let flow_id_str = flow_id.to_string();
        let limit_i64 = limit as i64;

        let rows: Vec<PgExecutionHistoryRow> = sqlx::query_as(
            r#"
                SELECT id, flow_id, trace_id, status, started_at, completed_at, duration_ms, error, node_logs
                FROM executions
                WHERE flow_id = $1
                ORDER BY started_at DESC
                LIMIT $2
                "#,
        )
        .bind(&flow_id_str)
        .bind(limit_i64)
        .fetch_all(&self.pool)
        .await?;

        let mut records = Vec::with_capacity(rows.len());
        for row in rows {
            let record = ExecutionRecord {
                id: Uuid::parse_str(&row.id)
                    .map_err(|e| StorageError::Serialization(e.to_string()))?,
                flow_id: Uuid::parse_str(&row.flow_id)
                    .map_err(|e| StorageError::Serialization(e.to_string()))?,
                trace_id: Uuid::parse_str(&row.trace_id)
                    .map_err(|e| StorageError::Serialization(e.to_string()))?,
                status: row.status,
                started_at: row.started_at,
                completed_at: row.completed_at,
                duration_ms: row.duration_ms.map(|v| v as u64),
                error: row.error,
                node_logs: row.node_logs,
            };
            records.push(record);
        }

        Ok(records)
    }
}

#[async_trait::async_trait]
impl FlowRepository for PgStorage {
    async fn ping(&self) -> Result<(), StorageError> {
        sqlx::query("SELECT 1")
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(|e| StorageError::Database(e.to_string()))
    }

    async fn save_flow_in_workspace(
        &self,
        workspace_id: Uuid,
        flow: &Flow,
        created_by: Option<Uuid>,
    ) -> Result<(), StorageError> {
        let data =
            serde_json::to_value(flow).map_err(|e| StorageError::Serialization(e.to_string()))?;
        let created_by = created_by.map(|user_id| user_id.to_string());

        // The conflict branch only fires for the same workspace, so an id that
        // exists elsewhere is neither overwritten nor reassigned.
        let result = sqlx::query(
            r#"
            INSERT INTO flows (id, name, description, version, data, status, user_id, workspace_id, created_at, updated_at, updated_by)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NOW(), $10)
            ON CONFLICT(id) DO UPDATE SET
                name = EXCLUDED.name,
                description = EXCLUDED.description,
                version = EXCLUDED.version,
                data = EXCLUDED.data,
                status = EXCLUDED.status,
                updated_at = NOW(),
                revision = flows.revision + 1
            WHERE flows.workspace_id = EXCLUDED.workspace_id
            "#,
        )
        .bind(flow.id.to_string())
        .bind(&flow.name)
        .bind(&flow.description)
        .bind(&flow.version)
        .bind(&data)
        .bind(flow.status.to_string())
        .bind(created_by.as_deref())
        .bind(workspace_id.to_string())
        .bind(flow.created_at)
        .bind(created_by.as_deref())
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(StorageError::FlowNotFound(flow.id));
        }
        Ok(())
    }

    async fn update_flow_in_workspace(
        &self,
        workspace_id: Uuid,
        flow: &Flow,
        expected_revision: i64,
        updated_by: Uuid,
    ) -> Result<i64, StorageError> {
        let data =
            serde_json::to_value(flow).map_err(|e| StorageError::Serialization(e.to_string()))?;
        let updated: Option<(i64,)> = sqlx::query_as(
            r#"
            UPDATE flows
            SET name = $1, description = $2, version = $3, data = $4, status = $5,
                updated_at = $6, updated_by = $7, revision = revision + 1
            WHERE id = $8 AND workspace_id = $9 AND revision = $10
            RETURNING revision
            "#,
        )
        .bind(&flow.name)
        .bind(&flow.description)
        .bind(&flow.version)
        .bind(data)
        .bind(flow.status.to_string())
        .bind(flow.updated_at)
        .bind(updated_by.to_string())
        .bind(flow.id.to_string())
        .bind(workspace_id.to_string())
        .bind(expected_revision)
        .fetch_optional(&self.pool)
        .await?;

        if let Some((revision,)) = updated {
            return Ok(revision);
        }
        let exists: Option<(i32,)> =
            sqlx::query_as("SELECT 1 FROM flows WHERE id = $1 AND workspace_id = $2")
                .bind(flow.id.to_string())
                .bind(workspace_id.to_string())
                .fetch_optional(&self.pool)
                .await?;
        if exists.is_some() {
            Err(StorageError::Conflict("flow revision changed".to_string()))
        } else {
            Err(StorageError::FlowNotFound(flow.id))
        }
    }

    async fn get_flow_with_revision_in_workspace(
        &self,
        workspace_id: Uuid,
        id: Uuid,
    ) -> Result<FlowWithRevision, StorageError> {
        let (data, revision, updated_by): (serde_json::Value, i64, Option<String>) =
            sqlx::query_as(
                "SELECT data, revision, updated_by FROM flows WHERE id = $1 AND workspace_id = $2",
            )
            .bind(id.to_string())
            .bind(workspace_id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or(StorageError::FlowNotFound(id))?;

        Ok(FlowWithRevision {
            flow: serde_json::from_value(data)
                .map_err(|e| StorageError::Serialization(e.to_string()))?,
            revision,
            updated_by: updated_by.map(|value| parse_uuid(&value)).transpose()?,
        })
    }

    async fn get_flow_revision_in_workspace(
        &self,
        workspace_id: Uuid,
        id: Uuid,
    ) -> Result<(i64, Option<Uuid>), StorageError> {
        let (revision, updated_by): (i64, Option<String>) = sqlx::query_as(
            "SELECT revision, updated_by FROM flows WHERE id = $1 AND workspace_id = $2",
        )
        .bind(id.to_string())
        .bind(workspace_id.to_string())
        .fetch_optional(&self.pool)
        .await?
        .ok_or(StorageError::FlowNotFound(id))?;

        Ok((
            revision,
            updated_by.map(|value| parse_uuid(&value)).transpose()?,
        ))
    }

    async fn get_flow_in_workspace(
        &self,
        workspace_id: Uuid,
        id: Uuid,
    ) -> Result<Flow, StorageError> {
        let row: (serde_json::Value,) =
            sqlx::query_as("SELECT data FROM flows WHERE id = $1 AND workspace_id = $2")
                .bind(id.to_string())
                .bind(workspace_id.to_string())
                .fetch_optional(&self.pool)
                .await?
                .ok_or(StorageError::FlowNotFound(id))?;

        serde_json::from_value(row.0).map_err(|e| StorageError::Serialization(e.to_string()))
    }

    async fn list_flows_in_workspace(
        &self,
        workspace_id: Uuid,
    ) -> Result<Vec<FlowWithRevision>, StorageError> {
        let rows: Vec<(serde_json::Value, i64, Option<String>)> = sqlx::query_as(
            "SELECT data, revision, updated_by FROM flows WHERE workspace_id = $1 ORDER BY updated_at DESC",
        )
        .bind(workspace_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        parse_flows(rows)
    }

    async fn delete_flow_in_workspace(
        &self,
        workspace_id: Uuid,
        id: Uuid,
    ) -> Result<(), StorageError> {
        let id_str = id.to_string();
        let mut tx = self.pool.begin().await?;

        let bound: Option<(i32,)> = sqlx::query_as(
            "SELECT 1 FROM integration_bindings WHERE workspace_id = $1 AND flow_id = $2",
        )
        .bind(workspace_id.to_string())
        .bind(&id_str)
        .fetch_optional(&mut *tx)
        .await?;
        if bound.is_some() {
            return Err(StorageError::Conflict(
                "flow is retained by an integration binding".to_string(),
            ));
        }
        let result = sqlx::query("DELETE FROM flows WHERE id = $1 AND workspace_id = $2")
            .bind(&id_str)
            .bind(workspace_id.to_string())
            .execute(&mut *tx)
            .await?;
        if result.rows_affected() == 0 {
            return Err(StorageError::FlowNotFound(id));
        }
        sqlx::query("DELETE FROM hook_routes WHERE flow_id = $1")
            .bind(&id_str)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM flow_deployments WHERE flow_id = $1")
            .bind(&id_str)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM deployment_revisions WHERE flow_id = $1 AND workspace_id = $2")
            .bind(&id_str)
            .bind(workspace_id.to_string())
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;
        Ok(())
    }

    async fn get_flow_workspace(&self, id: Uuid) -> Result<Uuid, StorageError> {
        let row: (String,) = sqlx::query_as("SELECT workspace_id FROM flows WHERE id = $1")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or(StorageError::FlowNotFound(id))?;
        parse_uuid(&row.0)
    }

    async fn deploy_flow_in_workspace(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        deployed_by: Option<Uuid>,
        snapshot: &Flow,
        routes: &[HookRoute],
    ) -> Result<Uuid, StorageError> {
        let flow_id_str = flow_id.to_string();
        let workspace_str = workspace_id.to_string();
        let user_id_str = deployed_by.map(|u| u.to_string());
        let snapshot_json = serde_json::to_value(snapshot)
            .map_err(|e| StorageError::Serialization(e.to_string()))?;

        // Snapshot and routes change together or not at all, so a hook can
        // never match a route whose snapshot is missing or stale.
        let mut tx = self.pool.begin().await?;

        let owned: Option<(i32,)> =
            sqlx::query_as("SELECT 1 FROM flows WHERE id = $1 AND workspace_id = $2 FOR UPDATE")
                .bind(&flow_id_str)
                .bind(&workspace_str)
                .fetch_optional(&mut *tx)
                .await?;
        if owned.is_none() {
            return Err(StorageError::FlowNotFound(flow_id));
        }
        let revision_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO deployment_revisions (revision_id, flow_id, workspace_id, snapshot, created_at) VALUES ($1, $2, $3, $4, NOW())",
        )
        .bind(revision_id.to_string())
        .bind(&flow_id_str)
        .bind(&workspace_str)
        .bind(&snapshot_json)
        .execute(&mut *tx)
        .await?;

        sqlx::query("DELETE FROM hook_routes WHERE flow_id = $1")
            .bind(&flow_id_str)
            .execute(&mut *tx)
            .await?;

        sqlx::query(
            r#"INSERT INTO flow_deployments (flow_id, workspace_id, user_id, snapshot, deployed_at, revision_id)
               VALUES ($1, $2, $3, $4, NOW(), $5)
               ON CONFLICT(flow_id) DO UPDATE SET
                   workspace_id = EXCLUDED.workspace_id,
                   user_id = EXCLUDED.user_id,
                   snapshot = EXCLUDED.snapshot,
                   deployed_at = NOW(),
                   revision_id = EXCLUDED.revision_id"#,
        )
        .bind(&flow_id_str)
        .bind(&workspace_str)
        .bind(&user_id_str)
        .bind(&snapshot_json)
        .bind(revision_id.to_string())
        .execute(&mut *tx)
        .await?;

        for route in routes {
            sqlx::query(
                r#"INSERT INTO hook_routes (flow_id, workspace_id, user_id, method, path, node_id, node_type, created_at)
                   VALUES ($1, $2, $3, $4, $5, $6, $7, NOW())"#,
            )
            .bind(&flow_id_str)
            .bind(&workspace_str)
            .bind(&user_id_str)
            .bind(&route.method)
            .bind(&route.path)
            .bind(&route.node_id)
            .bind(&route.node_type)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(revision_id)
    }
    async fn deploy_flow_with_schedules_in_workspace(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        deployed_by: Option<Uuid>,
        snapshot: &Flow,
        routes: &[HookRoute],
        schedules: &[FlowSchedule],
    ) -> Result<Uuid, StorageError> {
        let flow_id_str = flow_id.to_string();
        let workspace_str = workspace_id.to_string();
        let user_id_str = deployed_by.map(|u| u.to_string());
        let snapshot_json = serde_json::to_value(snapshot)
            .map_err(|e| StorageError::Serialization(e.to_string()))?;
        let mut tx = self.pool.begin().await?;
        let owned: Option<(i32,)> =
            sqlx::query_as("SELECT 1 FROM flows WHERE id = $1 AND workspace_id = $2 FOR UPDATE")
                .bind(&flow_id_str)
                .bind(&workspace_str)
                .fetch_optional(&mut *tx)
                .await?;
        if owned.is_none() {
            return Err(StorageError::FlowNotFound(flow_id));
        }
        let revision_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO deployment_revisions (revision_id, flow_id, workspace_id, snapshot, created_at) VALUES ($1, $2, $3, $4, NOW())",
        )
        .bind(revision_id.to_string())
        .bind(&flow_id_str)
        .bind(&workspace_str)
        .bind(&snapshot_json)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM hook_routes WHERE flow_id = $1")
            .bind(&flow_id_str)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM flow_schedules WHERE workspace_id = $1 AND flow_id = $2")
            .bind(&workspace_str)
            .bind(&flow_id_str)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            r#"INSERT INTO flow_deployments (flow_id, workspace_id, user_id, snapshot, deployed_at, revision_id)
               VALUES ($1, $2, $3, $4, NOW(), $5)
               ON CONFLICT(flow_id) DO UPDATE SET
                   workspace_id = EXCLUDED.workspace_id,
                   user_id = EXCLUDED.user_id,
                   snapshot = EXCLUDED.snapshot,
                   deployed_at = NOW(),
                   revision_id = EXCLUDED.revision_id"#,
        )
        .bind(&flow_id_str)
        .bind(&workspace_str)
        .bind(&user_id_str)
        .bind(&snapshot_json)
        .bind(revision_id.to_string())
        .execute(&mut *tx)
        .await?;
        for route in routes {
            sqlx::query(
                r#"INSERT INTO hook_routes (flow_id, workspace_id, user_id, method, path, node_id, node_type, created_at)
                   VALUES ($1, $2, $3, $4, $5, $6, $7, NOW())"#,
            )
            .bind(&flow_id_str)
            .bind(&workspace_str)
            .bind(&user_id_str)
            .bind(&route.method)
            .bind(&route.path)
            .bind(&route.node_id)
            .bind(&route.node_type)
            .execute(&mut *tx)
            .await?;
        }
        for schedule in schedules {
            if schedule.workspace_id != workspace_id || schedule.flow_id != flow_id {
                return Err(StorageError::Conflict(
                    "schedule scope does not match deployment".into(),
                ));
            }
            let schedule_snapshot = serde_json::to_value(&schedule.snapshot)
                .map_err(|e| StorageError::Serialization(e.to_string()))?;
            sqlx::query(
                "INSERT INTO flow_schedules (workspace_id, flow_id, trigger_node_id, trigger_type, flow_snapshot, config, next_fire_at) VALUES ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(&workspace_str)
            .bind(&flow_id_str)
            .bind(&schedule.trigger_node_id)
            .bind(&schedule.trigger_type)
            .bind(schedule_snapshot)
            .bind(&schedule.config)
            .bind(schedule.next_fire_at)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(revision_id)
    }

    async fn find_hook_route_scoped(
        &self,
        flow_id: Uuid,
        method: &str,
        path: &str,
    ) -> Result<Option<WorkspaceHookMatch>, StorageError> {
        let row: Option<(String, Option<String>, String)> = sqlx::query_as(
            r#"SELECT r.workspace_id, r.user_id, r.node_id FROM hook_routes r
               JOIN flow_deployments d ON d.flow_id = r.flow_id AND d.workspace_id = r.workspace_id AND d.revision_id IS NOT NULL
               JOIN flows f ON f.id = r.flow_id AND f.workspace_id = r.workspace_id
               WHERE r.flow_id = $1 AND r.method = $2 AND r.path = $3"#,
        )
        .bind(flow_id.to_string())
        .bind(method)
        .bind(path)
        .fetch_optional(&self.pool)
        .await?;

        row.map(|(ws, uid, node_id)| {
            Ok(WorkspaceHookMatch {
                workspace_id: parse_uuid(&ws)?,
                user_id: uid.as_deref().map(parse_uuid).transpose()?,
                node_id,
            })
        })
        .transpose()
    }

    async fn get_deployment_in_workspace(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
    ) -> Result<Option<Flow>, StorageError> {
        let row: Option<(serde_json::Value,)> = sqlx::query_as(
            r#"SELECT r.snapshot FROM flow_deployments d
               JOIN deployment_revisions r ON r.revision_id = d.revision_id AND r.flow_id = d.flow_id AND r.workspace_id = d.workspace_id
               JOIN flows f ON f.id = d.flow_id AND f.workspace_id = d.workspace_id
               WHERE d.flow_id = $1 AND d.workspace_id = $2 AND d.revision_id IS NOT NULL"#,
        )
        .bind(flow_id.to_string())
        .bind(workspace_id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        row.map(|(json,)| {
            serde_json::from_value(json).map_err(|e| StorageError::Serialization(e.to_string()))
        })
        .transpose()
    }

    async fn undeploy_flow_in_workspace(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
    ) -> Result<(), StorageError> {
        let flow_id_str = flow_id.to_string();
        let mut tx = self.pool.begin().await?;
        let owned: Option<(i32,)> =
            sqlx::query_as("SELECT 1 FROM flows WHERE id = $1 AND workspace_id = $2 FOR UPDATE")
                .bind(&flow_id_str)
                .bind(workspace_id.to_string())
                .fetch_optional(&mut *tx)
                .await?;
        if owned.is_none() {
            return Err(StorageError::FlowNotFound(flow_id));
        }
        sqlx::query("DELETE FROM hook_routes WHERE flow_id = $1")
            .bind(&flow_id_str)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM flow_schedules WHERE workspace_id = $1 AND flow_id = $2")
            .bind(workspace_id.to_string())
            .bind(&flow_id_str)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE flow_deployments SET revision_id = NULL WHERE flow_id = $1")
            .bind(&flow_id_str)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
    async fn get_deployment_revision_in_workspace(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        revision_id: Uuid,
    ) -> Result<Option<Flow>, StorageError> {
        let row: Option<(serde_json::Value,)> = sqlx::query_as(
            "SELECT snapshot FROM deployment_revisions WHERE revision_id = $1 AND flow_id = $2 AND workspace_id = $3",
        )
        .bind(revision_id.to_string())
        .bind(flow_id.to_string())
        .bind(workspace_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.map(|(json,)| {
            serde_json::from_value(json).map_err(|e| StorageError::Serialization(e.to_string()))
        })
        .transpose()
    }

    async fn create_integration_binding(
        &self,
        workspace_id: Uuid,
        connector: &str,
        external_account_id: &str,
        source_kind: &str,
        source_ref: &str,
        flow_id: Uuid,
        revision_id: Uuid,
        binding_id: Uuid,
        key_id: Uuid,
    ) -> Result<(), StorageError> {
        let mut tx = self.pool.begin().await?;
        let account_workspace: Option<(String,)> = sqlx::query_as(
            "SELECT workspace_id FROM integration_accounts WHERE connector = $1 AND external_account_id = $2 FOR UPDATE",
        )
        .bind(connector)
        .bind(external_account_id)
        .fetch_optional(&mut *tx)
        .await?;
        let workspace_account: Option<(String,)> = sqlx::query_as(
            "SELECT external_account_id FROM integration_accounts WHERE connector = $1 AND workspace_id = $2 FOR UPDATE",
        )
        .bind(connector)
        .bind(workspace_id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        match (account_workspace, workspace_account) {
            (Some((mapped_workspace,)), Some((mapped_account,)))
                if mapped_workspace == workspace_id.to_string()
                    && mapped_account == external_account_id => {}
            (None, None) => {
                sqlx::query("INSERT INTO integration_accounts (connector, external_account_id, workspace_id) VALUES ($1, $2, $3)")
                    .bind(connector)
                    .bind(external_account_id)
                    .bind(workspace_id.to_string())
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| conflict_or_db(e, "integration account already linked"))?;
            }
            _ => {
                return Err(StorageError::Conflict(
                    "connector account is already linked to another workspace".to_string(),
                ))
            }
        }
        sqlx::query(
            "INSERT INTO integration_bindings (z8_binding_id, workspace_id, connector, external_account_id, source_kind, source_ref, flow_id, deployment_revision_id, status, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'active', NOW())",
        )
        .bind(binding_id.to_string())
        .bind(workspace_id.to_string())
        .bind(connector)
        .bind(external_account_id)
        .bind(source_kind)
        .bind(source_ref)
        .bind(flow_id.to_string())
        .bind(revision_id.to_string())
        .execute(&mut *tx)
        .await
        .map_err(|e| conflict_or_db(e, "integration binding already exists or references a foreign revision"))?;
        sqlx::query("INSERT INTO integration_keys (key_id, binding_id, state, created_at) VALUES ($1, $2, 'active', NOW())")
            .bind(key_id.to_string())
            .bind(binding_id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(|e| conflict_or_db(e, "integration key already exists"))?;
        tx.commit().await?;
        Ok(())
    }
    async fn rotate_integration_binding_key(
        &self,
        workspace_id: Uuid,
        connector: &str,
        binding_id: Uuid,
        new_key_id: Uuid,
    ) -> Result<Uuid, StorageError> {
        let mut tx = self.pool.begin().await?;
        let status: Option<(String,)> = sqlx::query_as(
            "SELECT status FROM integration_bindings WHERE workspace_id = $1 AND connector = $2 AND z8_binding_id = $3 FOR UPDATE",
        )
        .bind(workspace_id.to_string())
        .bind(connector)
        .bind(binding_id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        match status {
            None => return Err(StorageError::IntegrationBindingNotFound(binding_id)),
            Some((status,)) if status != "active" => {
                return Err(StorageError::Conflict(
                    "integration binding is disabled".to_string(),
                ))
            }
            _ => {}
        }
        let retiring: Option<(String,)> = sqlx::query_as(
            "SELECT key_id FROM integration_keys WHERE binding_id = $1 AND state = 'retiring' FOR UPDATE",
        )
        .bind(binding_id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        if retiring.is_some() {
            return Err(StorageError::Conflict(
                "retire the existing integration key before rotating again".to_string(),
            ));
        }
        let old_key: (String,) = sqlx::query_as(
            "SELECT key_id FROM integration_keys WHERE binding_id = $1 AND state = 'active' FOR UPDATE",
        )
        .bind(binding_id.to_string())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| StorageError::Conflict("integration binding has no active key".to_string()))?;
        sqlx::query("UPDATE integration_keys SET state = 'retiring' WHERE key_id = $1")
            .bind(&old_key.0)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO integration_keys (key_id, binding_id, state, created_at) VALUES ($1, $2, 'active', NOW())")
            .bind(new_key_id.to_string())
            .bind(binding_id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(|e| conflict_or_db(e, "integration key already exists"))?;
        tx.commit().await?;
        Uuid::parse_str(&old_key.0).map_err(|e| StorageError::Serialization(e.to_string()))
    }
    async fn retire_integration_binding_key(
        &self,
        workspace_id: Uuid,
        connector: &str,
        binding_id: Uuid,
        key_id: Uuid,
    ) -> Result<(), StorageError> {
        let result = sqlx::query(
            "UPDATE integration_keys SET state = 'disabled' WHERE key_id = $1 AND binding_id = $2 AND state IN ('retiring', 'disabled') AND binding_id IN (SELECT z8_binding_id FROM integration_bindings WHERE workspace_id = $3 AND connector = $4)",
        )
        .bind(key_id.to_string())
        .bind(binding_id.to_string())
        .bind(workspace_id.to_string())
        .bind(connector)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(StorageError::IntegrationKeyNotFound(key_id));
        }
        Ok(())
    }
    async fn disable_integration_binding(
        &self,
        workspace_id: Uuid,
        connector: &str,
        binding_id: Uuid,
    ) -> Result<Vec<Uuid>, StorageError> {
        let mut tx = self.pool.begin().await?;
        let exists: Option<(i32,)> = sqlx::query_as(
            "SELECT 1 FROM integration_bindings WHERE workspace_id = $1 AND connector = $2 AND z8_binding_id = $3 FOR UPDATE",
        )
        .bind(workspace_id.to_string())
        .bind(connector)
        .bind(binding_id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        if exists.is_none() {
            return Err(StorageError::IntegrationBindingNotFound(binding_id));
        }
        let keys: Vec<(String,)> =
            sqlx::query_as("SELECT key_id FROM integration_keys WHERE binding_id = $1")
                .bind(binding_id.to_string())
                .fetch_all(&mut *tx)
                .await?;
        sqlx::query("UPDATE integration_bindings SET status = 'disabled' WHERE z8_binding_id = $1")
            .bind(binding_id.to_string())
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE integration_keys SET state = 'disabled' WHERE binding_id = $1")
            .bind(binding_id.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        keys.into_iter()
            .map(|(id,)| {
                Uuid::parse_str(&id).map_err(|e| StorageError::Serialization(e.to_string()))
            })
            .collect()
    }
    async fn integration_ingress_context(
        &self,
        binding_id: Uuid,
        key_id: Uuid,
    ) -> Result<Option<IntegrationIngressContext>, StorageError> {
        let row: Option<(String, String, String, String, String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT b.workspace_id, b.connector, b.external_account_id, b.source_kind, b.source_ref, b.flow_id, b.deployment_revision_id, k.state
             FROM integration_bindings b
             LEFT JOIN integration_keys k ON k.binding_id = b.z8_binding_id AND k.key_id = $2
             WHERE b.z8_binding_id = $1 AND b.status = 'active'",
        )
        .bind(binding_id.to_string())
        .bind(key_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.map(
            |(workspace, connector, account, source_kind, source_ref, flow, revision, key)| {
                Ok(IntegrationIngressContext {
                    workspace_id: parse_uuid(&workspace)?,
                    connector,
                    external_account_id: account,
                    source_kind,
                    source_ref,
                    flow_id: parse_uuid(&flow)?,
                    revision_id: parse_uuid(&revision)?,
                    key_state: key.as_deref().map(IntegrationKeyState::parse).transpose()?,
                })
            },
        )
        .transpose()
    }
    async fn record_integration_event(
        &self,
        binding_id: Uuid,
        key_id: Uuid,
        nonce: &str,
        nonce_expires_at: chrono::DateTime<chrono::Utc>,
        event_id: &str,
        raw_body_sha256: &[u8],
        event_source_kind: &str,
        event_source_ref: &str,
        event_body: &serde_json::Value,
        run_id: Uuid,
        now: chrono::DateTime<chrono::Utc>,
        max_pending: usize,
    ) -> Result<IntegrationReceiptOutcome, StorageError> {
        use IntegrationReceiptOutcome as O;
        let binding = binding_id.to_string();
        let mut tx = self.pool.begin().await?;
        let workspace: Option<(String,)> = sqlx::query_as(
            "SELECT workspace_id FROM integration_bindings WHERE z8_binding_id = $1",
        )
        .bind(&binding)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((workspace_id,)) = workspace else {
            return Ok(O::BindingNotFound);
        };
        // Lock order: workspace (serializes capacity decisions), binding, key.
        // NO KEY UPDATE does not block foreign-key checks on the workspace row.
        sqlx::query("SELECT id FROM workspaces WHERE id = $1 FOR NO KEY UPDATE")
            .bind(&workspace_id)
            .fetch_one(&mut *tx)
            .await?;
        let current: Option<(String, String, String, String)> = sqlx::query_as(
            "SELECT source_kind, source_ref, deployment_revision_id, status FROM integration_bindings WHERE z8_binding_id = $1 FOR SHARE",
        )
        .bind(&binding)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((source_kind, source_ref, revision_id, status)) = current else {
            return Ok(O::BindingNotFound);
        };
        if status != "active" {
            return Ok(O::BindingNotFound);
        }
        let key: Option<(String,)> = sqlx::query_as(
            "SELECT state FROM integration_keys WHERE key_id = $1 AND binding_id = $2 FOR SHARE",
        )
        .bind(key_id.to_string())
        .bind(&binding)
        .fetch_optional(&mut *tx)
        .await?;
        if !matches!(&key, Some((state,)) if state == "active" || state == "retiring") {
            return Ok(O::KeyUnavailable);
        }
        if source_kind != event_source_kind || source_ref != event_source_ref {
            return Ok(O::SourceMismatch);
        }
        sqlx::query("DELETE FROM integration_nonces WHERE binding_id = $1 AND expires_at <= $2")
            .bind(&binding)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        let inserted = sqlx::query(
            "INSERT INTO integration_nonces (binding_id, nonce, expires_at) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
        )
        .bind(&binding)
        .bind(nonce)
        .bind(nonce_expires_at)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if inserted == 0 {
            return Ok(O::NonceReplay);
        }
        let receipt: Option<(Vec<u8>, String)> = sqlx::query_as(
            "SELECT raw_body_sha256, run_id FROM integration_receipts WHERE workspace_id = $1 AND binding_id = $2 AND event_id = $3",
        )
        .bind(&workspace_id)
        .bind(&binding)
        .bind(event_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((hash, existing)) = receipt {
            let outcome = if hash == raw_body_sha256 {
                O::Duplicate(parse_uuid(&existing)?)
            } else {
                O::Conflict
            };
            tx.commit().await?;
            return Ok(outcome);
        }
        let (queued,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM integration_runs WHERE workspace_id = $1 AND status = 'queued'",
        )
        .bind(&workspace_id)
        .fetch_one(&mut *tx)
        .await?;
        if usize::try_from(queued).unwrap_or(usize::MAX) >= max_pending {
            return Ok(O::QueueFull);
        }
        sqlx::query(
            "INSERT INTO integration_runs (run_id, workspace_id, binding_id, revision_id, event_body, status, created_at) VALUES ($1, $2, $3, $4, $5, 'queued', $6)",
        )
        .bind(run_id.to_string())
        .bind(&workspace_id)
        .bind(&binding)
        .bind(&revision_id)
        .bind(event_body)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO integration_receipts (workspace_id, binding_id, event_id, raw_body_sha256, run_id) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(&workspace_id)
        .bind(&binding)
        .bind(event_id)
        .bind(raw_body_sha256)
        .bind(run_id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(O::Queued(run_id))
    }
    async fn claim_integration_run(
        &self,
        worker_id: &str,
        now: chrono::DateTime<chrono::Utc>,
        lease_until: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<IntegrationRunClaim>, StorageError> {
        let row: Option<(String, String, String, String, serde_json::Value)> = sqlx::query_as(
            "UPDATE integration_runs
             SET status = 'running', worker_id = $1, started_at = $2, lease_until = $3
             WHERE status = 'queued' AND run_id = (
                 SELECT run_id FROM integration_runs WHERE status = 'queued'
                 ORDER BY created_at, run_id LIMIT 1 FOR UPDATE SKIP LOCKED)
             RETURNING run_id, workspace_id, binding_id, revision_id, event_body",
        )
        .bind(worker_id)
        .bind(now)
        .bind(lease_until)
        .fetch_optional(&self.pool)
        .await?;
        let Some((run, workspace, binding, revision, event_body)) = row else {
            return Ok(None);
        };
        let (connector, source_kind, source_ref, flow_id): (String, String, String, String) =
            sqlx::query_as(
                "SELECT connector, source_kind, source_ref, flow_id FROM integration_bindings WHERE z8_binding_id = $1 AND workspace_id = $2",
            )
            .bind(&binding)
            .bind(&workspace)
            .fetch_one(&self.pool)
            .await?;
        Ok(Some(IntegrationRunClaim {
            run_id: parse_uuid(&run)?,
            workspace_id: parse_uuid(&workspace)?,
            binding_id: parse_uuid(&binding)?,
            connector,
            source_kind,
            source_ref,
            flow_id: parse_uuid(&flow_id)?,
            revision_id: parse_uuid(&revision)?,
            event_body,
        }))
    }

    async fn refresh_integration_run_lease(
        &self,
        run_id: Uuid,
        worker_id: &str,
        now: chrono::DateTime<chrono::Utc>,
        lease_until: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError> {
        Ok(sqlx::query(
            "UPDATE integration_runs SET lease_until = $4
             WHERE run_id = $1 AND worker_id = $2 AND status = 'running' AND lease_until > $3",
        )
        .bind(run_id.to_string())
        .bind(worker_id)
        .bind(now)
        .bind(lease_until)
        .execute(&self.pool)
        .await?
        .rows_affected()
            == 1)
    }

    async fn complete_integration_run(
        &self,
        run_id: Uuid,
        worker_id: &str,
        status: IntegrationRunState,
        finished_at: chrono::DateTime<chrono::Utc>,
        error: Option<&str>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError> {
        if !matches!(
            status,
            IntegrationRunState::Completed | IntegrationRunState::Failed
        ) {
            return Ok(false);
        }
        Ok(sqlx::query(
            "UPDATE integration_runs SET status = $3, finished_at = $4, error = $5
             WHERE run_id = $1 AND worker_id = $2 AND status = 'running' AND lease_until > $6",
        )
        .bind(run_id.to_string())
        .bind(worker_id)
        .bind(status.as_str())
        .bind(finished_at)
        .bind(error)
        .bind(now)
        .execute(&self.pool)
        .await?
        .rows_affected()
            == 1)
    }

    async fn recover_expired_integration_runs(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, StorageError> {
        Ok(sqlx::query(
            "UPDATE integration_runs
             SET status = 'indeterminate', finished_at = $1, error = 'lease expired while running'
             WHERE status = 'running' AND (lease_until IS NULL OR lease_until <= $1)",
        )
        .bind(now)
        .execute(&self.pool)
        .await?
        .rows_affected())
    }

    async fn enqueue_flow_job(&self, job: NewFlowJob) -> Result<(), StorageError> {
        let snapshot = serde_json::to_value(&job.snapshot)
            .map_err(|e| StorageError::Serialization(e.to_string()))?;
        let mut tx = self.pool.begin().await?;
        let owned: Option<(i32,)> =
            sqlx::query_as("SELECT 1 FROM flows WHERE id = $1 AND workspace_id = $2 FOR UPDATE")
                .bind(job.flow_id.to_string())
                .bind(job.workspace_id.to_string())
                .fetch_optional(&mut *tx)
                .await?;
        if owned.is_none() {
            return Err(StorageError::FlowNotFound(job.flow_id));
        }
        sqlx::query("DELETE FROM hook_routes WHERE flow_id = $1")
            .bind(job.flow_id.to_string())
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM flow_schedules WHERE workspace_id = $1 AND flow_id = $2")
            .bind(job.workspace_id.to_string())
            .bind(job.flow_id.to_string())
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE flow_deployments SET revision_id = NULL WHERE flow_id = $1")
            .bind(job.flow_id.to_string())
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO flow_jobs (job_id, trace_id, workspace_id, flow_id, flow_snapshot, trigger_node_id, trigger_payload, scheduled_at, status) VALUES ($1, $1, $2, $3, $4, $5, $6, $7, 'queued')",
        )
        .bind(job.job_id.to_string())
        .bind(job.workspace_id.to_string())
        .bind(job.flow_id.to_string())
        .bind(snapshot)
        .bind(job.trigger_node_id)
        .bind(job.trigger_payload)
        .bind(job.scheduled_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn claim_flow_job(
        &self,
        worker_id: &str,
        now: chrono::DateTime<chrono::Utc>,
        lease_until: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<FlowJobClaim>, StorageError> {
        type Row = (
            String,
            String,
            String,
            String,
            serde_json::Value,
            Option<String>,
            Option<serde_json::Value>,
            Option<Vec<u8>>,
            Option<Vec<u8>>,
            Option<String>,
        );
        let row: Option<Row> = sqlx::query_as(
            "UPDATE flow_jobs SET status = 'running', worker_id = $1, started_at = $2, lease_until = $3
             WHERE status = 'queued' AND job_id = (
                 SELECT job_id FROM flow_jobs WHERE status = 'queued'
                 ORDER BY created_at, job_id LIMIT 1 FOR UPDATE SKIP LOCKED)
             RETURNING job_id, trace_id, workspace_id, flow_id, flow_snapshot, trigger_node_id, trigger_payload, checkpoint_ciphertext, checkpoint_nonce, integration_run_id",
        )
        .bind(worker_id)
        .bind(now)
        .bind(lease_until)
        .fetch_optional(&self.pool)
        .await?;
        row.map(
            |(
                job,
                trace,
                workspace,
                flow,
                snapshot,
                trigger,
                payload,
                ciphertext,
                nonce,
                integration_run,
            )| {
                Ok(FlowJobClaim {
                    job_id: parse_uuid(&job)?,
                    trace_id: parse_uuid(&trace)?,
                    workspace_id: parse_uuid(&workspace)?,
                    flow_id: parse_uuid(&flow)?,
                    snapshot: serde_json::from_value(snapshot)
                        .map_err(|error| StorageError::Serialization(error.to_string()))?,
                    trigger_node_id: trigger,
                    trigger_payload: payload,
                    checkpoint: parse_checkpoint(ciphertext, nonce)?,
                    integration_run_id: integration_run.map(|id| parse_uuid(&id)).transpose()?,
                })
            },
        )
        .transpose()
    }

    async fn refresh_flow_job_lease(
        &self,
        job_id: Uuid,
        worker_id: &str,
        now: chrono::DateTime<chrono::Utc>,
        lease_until: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError> {
        Ok(sqlx::query(
            "UPDATE flow_jobs SET lease_until = $4 WHERE job_id = $1 AND worker_id = $2 AND status = 'running' AND lease_until > $3",
        )
        .bind(job_id.to_string())
        .bind(worker_id)
        .bind(now)
        .bind(lease_until)
        .execute(&self.pool)
        .await?
        .rows_affected() == 1)
    }

    async fn flow_job_cancel_requested(
        &self,
        job_id: Uuid,
        worker_id: &str,
    ) -> Result<bool, StorageError> {
        Ok(sqlx::query_scalar::<_, bool>(
            "SELECT cancel_requested FROM flow_jobs WHERE job_id = $1 AND worker_id = $2 AND status = 'running'",
        )
        .bind(job_id.to_string())
        .bind(worker_id)
        .fetch_optional(&self.pool)
        .await?
        .unwrap_or(false))
    }

    async fn complete_flow_job(
        &self,
        job_id: Uuid,
        worker_id: &str,
        status: FlowJobState,
        finished_at: chrono::DateTime<chrono::Utc>,
        error: Option<&str>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError> {
        if !matches!(
            status,
            FlowJobState::Completed | FlowJobState::Failed | FlowJobState::Stopped
        ) {
            return Ok(false);
        }
        Ok(sqlx::query(
            "UPDATE flow_jobs SET status = CASE WHEN cancel_requested THEN 'stopped' ELSE $3 END, finished_at = $4, error = CASE WHEN cancel_requested THEN 'flow execution stopped' ELSE $5 END, checkpoint_ciphertext = NULL, checkpoint_nonce = NULL, next_poll_at = NULL, external_worker_id = NULL, external_lease_until = NULL WHERE job_id = $1 AND worker_id = $2 AND status = 'running' AND lease_until > $6",
        )
        .bind(job_id.to_string())
        .bind(worker_id)
        .bind(status.as_str())
        .bind(finished_at)
        .bind(error)
        .bind(now)
        .execute(&self.pool)
        .await?
        .rows_affected() == 1)
    }

    async fn suspend_flow_job(
        &self,
        job_id: Uuid,
        worker_id: &str,
        checkpoint: EncryptedFlowCheckpoint,
        next_poll_at: chrono::DateTime<chrono::Utc>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError> {
        Ok(sqlx::query(
            "UPDATE flow_jobs SET status = 'waiting_external', checkpoint_ciphertext = $3, checkpoint_nonce = $4, next_poll_at = $5, worker_id = NULL, lease_until = NULL WHERE job_id = $1 AND worker_id = $2 AND status = 'running' AND cancel_requested = FALSE AND lease_until > $6",
        )
        .bind(job_id.to_string())
        .bind(worker_id)
        .bind(checkpoint.ciphertext)
        .bind(checkpoint.nonce)
        .bind(next_poll_at)
        .bind(now)
        .execute(&self.pool)
        .await?
        .rows_affected() == 1)
    }

    async fn claim_waiting_external_flow_job(
        &self,
        worker_id: &str,
        now: chrono::DateTime<chrono::Utc>,
        lease_until: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<FlowJobClaim>, StorageError> {
        type Row = (
            String,
            String,
            String,
            String,
            serde_json::Value,
            Option<String>,
            Option<serde_json::Value>,
            Option<Vec<u8>>,
            Option<Vec<u8>>,
            Option<String>,
        );
        let row: Option<Row> = sqlx::query_as(
            "UPDATE flow_jobs SET external_worker_id = $1, external_lease_until = $3
             WHERE job_id = (
                 SELECT job_id FROM flow_jobs WHERE status = 'waiting_external' AND next_poll_at <= $2
                   AND (external_lease_until IS NULL OR external_lease_until <= $2)
                 ORDER BY next_poll_at, job_id LIMIT 1 FOR UPDATE SKIP LOCKED)
               AND status = 'waiting_external'
             RETURNING job_id, trace_id, workspace_id, flow_id, flow_snapshot, trigger_node_id, trigger_payload, checkpoint_ciphertext, checkpoint_nonce, integration_run_id",
        )
        .bind(worker_id)
        .bind(now)
        .bind(lease_until)
        .fetch_optional(&self.pool)
        .await?;
        row.map(
            |(
                job,
                trace,
                workspace,
                flow,
                snapshot,
                trigger,
                payload,
                ciphertext,
                nonce,
                integration_run,
            )| {
                Ok(FlowJobClaim {
                    job_id: parse_uuid(&job)?,
                    trace_id: parse_uuid(&trace)?,
                    workspace_id: parse_uuid(&workspace)?,
                    flow_id: parse_uuid(&flow)?,
                    snapshot: serde_json::from_value(snapshot)
                        .map_err(|error| StorageError::Serialization(error.to_string()))?,
                    trigger_node_id: trigger,
                    trigger_payload: payload,
                    checkpoint: parse_checkpoint(ciphertext, nonce)?,
                    integration_run_id: integration_run.map(|id| parse_uuid(&id)).transpose()?,
                })
            },
        )
        .transpose()
    }

    async fn defer_waiting_external_flow_job(
        &self,
        job_id: Uuid,
        worker_id: &str,
        checkpoint: EncryptedFlowCheckpoint,
        next_poll_at: chrono::DateTime<chrono::Utc>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError> {
        Ok(sqlx::query(
            "UPDATE flow_jobs SET checkpoint_ciphertext = $3, checkpoint_nonce = $4, next_poll_at = $5, external_worker_id = NULL, external_lease_until = NULL WHERE job_id = $1 AND external_worker_id = $2 AND status = 'waiting_external' AND external_lease_until > $6",
        )
        .bind(job_id.to_string())
        .bind(worker_id)
        .bind(checkpoint.ciphertext)
        .bind(checkpoint.nonce)
        .bind(next_poll_at)
        .bind(now)
        .execute(&self.pool)
        .await?
        .rows_affected() == 1)
    }

    async fn queue_flow_job_resume(
        &self,
        job_id: Uuid,
        worker_id: &str,
        checkpoint: EncryptedFlowCheckpoint,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError> {
        Ok(sqlx::query(
            "UPDATE flow_jobs SET status = 'queued', checkpoint_ciphertext = $3, checkpoint_nonce = $4, next_poll_at = NULL, external_worker_id = NULL, external_lease_until = NULL, error = NULL WHERE job_id = $1 AND external_worker_id = $2 AND status = 'waiting_external' AND cancel_requested = FALSE AND external_lease_until > $5",
        )
        .bind(job_id.to_string())
        .bind(worker_id)
        .bind(checkpoint.ciphertext)
        .bind(checkpoint.nonce)
        .bind(now)
        .execute(&self.pool)
        .await?
        .rows_affected() == 1)
    }

    async fn finish_waiting_external_flow_job(
        &self,
        job_id: Uuid,
        worker_id: &str,
        status: FlowJobState,
        finished_at: chrono::DateTime<chrono::Utc>,
        error: Option<&str>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError> {
        if !matches!(
            status,
            FlowJobState::Failed | FlowJobState::Stopped | FlowJobState::Indeterminate
        ) {
            return Ok(false);
        }
        Ok(sqlx::query(
            "UPDATE flow_jobs SET status = CASE WHEN cancel_requested THEN 'stopped' ELSE $3 END, finished_at = $4, error = CASE WHEN cancel_requested THEN 'flow execution stopped' ELSE $5 END, checkpoint_ciphertext = NULL, checkpoint_nonce = NULL, next_poll_at = NULL, external_worker_id = NULL, external_lease_until = NULL WHERE job_id = $1 AND external_worker_id = $2 AND status = 'waiting_external' AND external_lease_until > $6",
        )
        .bind(job_id.to_string())
        .bind(worker_id)
        .bind(status.as_str())
        .bind(finished_at)
        .bind(error)
        .bind(now)
        .execute(&self.pool)
        .await?
        .rows_affected() == 1)
    }

    async fn recover_expired_flow_jobs(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, StorageError> {
        Ok(sqlx::query(
            "UPDATE flow_jobs SET status = 'indeterminate', finished_at = $1, error = 'lease expired while running' WHERE status = 'running' AND (lease_until IS NULL OR lease_until <= $1)",
        )
        .bind(now)
        .execute(&self.pool)
        .await?
        .rows_affected())
    }

    async fn stop_flow_jobs_in_workspace(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        finished_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, StorageError> {
        let mut tx = self.pool.begin().await?;
        let flow_exists: Option<(i32,)> =
            sqlx::query_as("SELECT 1 FROM flows WHERE id = $1 AND workspace_id = $2 FOR UPDATE")
                .bind(flow_id.to_string())
                .bind(workspace_id.to_string())
                .fetch_optional(&mut *tx)
                .await?;
        if flow_exists.is_none() {
            return Err(StorageError::FlowNotFound(flow_id));
        }
        let queued = sqlx::query(
            "UPDATE flow_jobs SET status = 'stopped', finished_at = $3, error = 'stopped before execution' WHERE workspace_id = $1 AND flow_id = $2 AND status = 'queued'",
        )
        .bind(workspace_id.to_string())
        .bind(flow_id.to_string())
        .bind(finished_at)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let waiting = sqlx::query(
            "UPDATE flow_jobs SET status = 'stopped', finished_at = $3, error = 'external wait stopped locally', checkpoint_ciphertext = NULL, checkpoint_nonce = NULL, next_poll_at = NULL, external_worker_id = NULL, external_lease_until = NULL WHERE workspace_id = $1 AND flow_id = $2 AND status = 'waiting_external'",
        )
        .bind(workspace_id.to_string())
        .bind(flow_id.to_string())
        .bind(finished_at)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let running = sqlx::query(
            "UPDATE flow_jobs SET cancel_requested = TRUE WHERE workspace_id = $1 AND flow_id = $2 AND status = 'running'",
        )
        .bind(workspace_id.to_string())
        .bind(flow_id.to_string())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        sqlx::query("DELETE FROM flow_schedules WHERE workspace_id = $1 AND flow_id = $2")
            .bind(workspace_id.to_string())
            .bind(flow_id.to_string())
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM hook_routes WHERE flow_id = $1")
            .bind(flow_id.to_string())
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE flow_deployments SET revision_id = NULL WHERE flow_id = $1")
            .bind(flow_id.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(queued + waiting + running)
    }
    async fn flow_scheduler_now(&self) -> Result<chrono::DateTime<chrono::Utc>, StorageError> {
        Ok(
            sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>("SELECT NOW()")
                .fetch_one(&self.pool)
                .await?,
        )
    }

    async fn due_flow_schedules(
        &self,
        _now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<FlowSchedule>, StorageError> {
        type Row = (
            String,
            String,
            String,
            String,
            serde_json::Value,
            serde_json::Value,
            chrono::DateTime<chrono::Utc>,
        );
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT workspace_id, flow_id, trigger_node_id, trigger_type, flow_snapshot, config, next_fire_at FROM flow_schedules WHERE next_fire_at <= NOW() ORDER BY next_fire_at LIMIT 100",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(
                |(workspace, flow, trigger, kind, snapshot, config, next_fire_at)| {
                    Ok(FlowSchedule {
                        workspace_id: parse_uuid(&workspace)?,
                        flow_id: parse_uuid(&flow)?,
                        trigger_node_id: trigger,
                        trigger_type: kind,
                        snapshot: serde_json::from_value(snapshot)
                            .map_err(|e| StorageError::Serialization(e.to_string()))?,
                        config,
                        next_fire_at,
                    })
                },
            )
            .collect()
    }

    async fn skip_missed_flow_schedule(
        &self,
        schedule: &FlowSchedule,
        next_fire_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError> {
        if next_fire_at <= schedule.next_fire_at {
            return Err(StorageError::Serialization(
                "next schedule time must advance".into(),
            ));
        }
        Ok(sqlx::query(
            "UPDATE flow_schedules SET next_fire_at = $1 WHERE workspace_id = $2 AND flow_id = $3 AND trigger_node_id = $4 AND next_fire_at = $5 AND next_fire_at <= NOW()",
        )
        .bind(next_fire_at)
        .bind(schedule.workspace_id.to_string())
        .bind(schedule.flow_id.to_string())
        .bind(&schedule.trigger_node_id)
        .bind(schedule.next_fire_at)
        .execute(&self.pool)
        .await?
        .rows_affected() == 1)
    }
    async fn enqueue_scheduled_flow_job(
        &self,
        schedule: &FlowSchedule,
        expected_fire_at: chrono::DateTime<chrono::Utc>,
        next_fire_at: chrono::DateTime<chrono::Utc>,
        job: NewFlowJob,
    ) -> Result<bool, StorageError> {
        if job.workspace_id != schedule.workspace_id
            || job.flow_id != schedule.flow_id
            || job.trigger_node_id.as_deref() != Some(&schedule.trigger_node_id)
            || job.scheduled_at != Some(expected_fire_at)
            || next_fire_at <= expected_fire_at
        {
            return Err(StorageError::Serialization(
                "scheduled job does not match schedule".into(),
            ));
        }
        let mut tx = self.pool.begin().await?;
        let got_lock: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
            .bind(0x7a38_7363_6864_i64)
            .fetch_one(&mut *tx)
            .await?;
        if !got_lock {
            tx.rollback().await?;
            return Ok(false);
        }
        let advanced = sqlx::query(
            "UPDATE flow_schedules SET next_fire_at = $1 WHERE workspace_id = $2 AND flow_id = $3 AND trigger_node_id = $4 AND next_fire_at = $5 AND next_fire_at <= NOW()",
        )
        .bind(next_fire_at)
        .bind(schedule.workspace_id.to_string())
        .bind(schedule.flow_id.to_string())
        .bind(&schedule.trigger_node_id)
        .bind(expected_fire_at)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if advanced != 1 {
            tx.rollback().await?;
            return Ok(false);
        }
        let snapshot = serde_json::to_value(job.snapshot)
            .map_err(|e| StorageError::Serialization(e.to_string()))?;
        sqlx::query(
            "INSERT INTO flow_jobs (job_id, trace_id, workspace_id, flow_id, flow_snapshot, trigger_node_id, trigger_payload, scheduled_at, status) VALUES ($1, $1, $2, $3, $4, $5, $6, $7, 'queued')",
        )
        .bind(job.job_id.to_string())
        .bind(job.workspace_id.to_string())
        .bind(job.flow_id.to_string())
        .bind(snapshot)
        .bind(job.trigger_node_id)
        .bind(job.trigger_payload)
        .bind(job.scheduled_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }
    async fn enqueue_flow_continuation(
        &self,
        continuation: NewFlowContinuation,
    ) -> Result<(), StorageError> {
        let snapshot = serde_json::to_value(&continuation.snapshot)
            .map_err(|error| StorageError::Serialization(error.to_string()))?;
        sqlx::query(
            "INSERT INTO flow_jobs (job_id, trace_id, workspace_id, flow_id, flow_snapshot, trigger_node_id, status, checkpoint_ciphertext, checkpoint_nonce, next_poll_at, integration_run_id) VALUES ($1, $2, $3, $4, $5, $6, 'waiting_external', $7, $8, $9, $10)",
        )
        .bind(continuation.job_id.to_string())
        .bind(continuation.trace_id.to_string())
        .bind(continuation.workspace_id.to_string())
        .bind(continuation.flow_id.to_string())
        .bind(snapshot)
        .bind(continuation.trigger_node_id)
        .bind(continuation.checkpoint.ciphertext)
        .bind(continuation.checkpoint.nonce)
        .bind(continuation.next_poll_at)
        .bind(continuation.integration_run_id.map(|id| id.to_string()))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn enqueue_integration_flow_continuation(
        &self,
        continuation: NewFlowContinuation,
        worker_id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError> {
        let integration_run_id = continuation.integration_run_id.ok_or_else(|| {
            StorageError::Serialization("connector continuation needs its ingress run id".into())
        })?;
        let snapshot = serde_json::to_value(&continuation.snapshot)
            .map_err(|error| StorageError::Serialization(error.to_string()))?;
        let mut tx = self.pool.begin().await?;
        let released = sqlx::query(
            "UPDATE integration_runs SET status = 'completed', finished_at = $3, error = NULL WHERE run_id = $1 AND worker_id = $2 AND status = 'running' AND lease_until > $4",
        )
        .bind(integration_run_id.to_string())
        .bind(worker_id)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if released != 1 {
            tx.rollback().await?;
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO flow_jobs (job_id, trace_id, workspace_id, flow_id, flow_snapshot, trigger_node_id, status, checkpoint_ciphertext, checkpoint_nonce, next_poll_at, integration_run_id) VALUES ($1, $2, $3, $4, $5, $6, 'waiting_external', $7, $8, $9, $10)",
        )
        .bind(continuation.job_id.to_string())
        .bind(continuation.trace_id.to_string())
        .bind(continuation.workspace_id.to_string())
        .bind(continuation.flow_id.to_string())
        .bind(snapshot)
        .bind(continuation.trigger_node_id)
        .bind(continuation.checkpoint.ciphertext)
        .bind(continuation.checkpoint.nonce)
        .bind(continuation.next_poll_at)
        .bind(integration_run_id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn begin_flyte_run(
        &self,
        run: NewFlyteRun,
    ) -> Result<FlyteRunCreateOutcome, StorageError> {
        let mut tx = self.pool.begin().await?;
        let owned: Option<(i32,)> =
            sqlx::query_as("SELECT 1 FROM flows WHERE id = $1 AND workspace_id = $2 FOR UPDATE")
                .bind(run.flow_id.to_string())
                .bind(run.workspace_id.to_string())
                .fetch_optional(&mut *tx)
                .await?;
        if owned.is_none() {
            return Err(StorageError::FlowNotFound(run.flow_id));
        }
        let poll_seconds = i32::try_from(run.poll_seconds)
            .map_err(|error| StorageError::Serialization(error.to_string()))?;
        let inserted = sqlx::query(
            "INSERT INTO flyte_runs (workspace_id, flow_id, trace_id, node_id, run_id, server_url, vault_key, org, project, domain, task_name, task_version, input_hash, status, poll_seconds, max_wait_at, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, 'creating', $14, $15, $16) ON CONFLICT DO NOTHING",
        )
        .bind(run.workspace_id.to_string())
        .bind(run.flow_id.to_string())
        .bind(run.trace_id.to_string())
        .bind(run.node_id.to_string())
        .bind(&run.run_id)
        .bind(&run.server_url)
        .bind(&run.vault_key)
        .bind(&run.org)
        .bind(&run.project)
        .bind(&run.domain)
        .bind(&run.task_name)
        .bind(&run.task_version)
        .bind(&run.input_hash)
        .bind(poll_seconds)
        .bind(run.max_wait_at)
        .bind(run.created_at)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if inserted == 1 {
            tx.commit().await?;
            return Ok(FlyteRunCreateOutcome::Created);
        }
        let existing: Option<PgFlyteRunRow> = sqlx::query_as(
            "SELECT workspace_id, flow_id, trace_id, node_id, run_id, server_url, vault_key, org, project, domain, task_name, task_version, input_hash, status, phase, output_uri, poll_seconds, max_wait_at, created_at FROM flyte_runs WHERE workspace_id = $1 AND (run_id = $2 OR (flow_id = $3 AND trace_id = $4 AND node_id = $5)) LIMIT 1",
        )
        .bind(run.workspace_id.to_string())
        .bind(&run.run_id)
        .bind(run.flow_id.to_string())
        .bind(run.trace_id.to_string())
        .bind(run.node_id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        tx.rollback().await?;
        let Some(existing) = existing.map(PgFlyteRunRow::into_record).transpose()? else {
            return Ok(FlyteRunCreateOutcome::Conflict);
        };
        let matches = existing.run_id == run.run_id
            && existing.flow_id == run.flow_id
            && existing.trace_id == run.trace_id
            && existing.node_id == run.node_id
            && existing.server_url == run.server_url
            && existing.vault_key == run.vault_key
            && existing.org == run.org
            && existing.project == run.project
            && existing.domain == run.domain
            && existing.task_name == run.task_name
            && existing.task_version == run.task_version
            && existing.input_hash == run.input_hash
            && existing.poll_seconds == run.poll_seconds;
        if matches {
            Ok(FlyteRunCreateOutcome::Existing(Box::new(existing)))
        } else {
            Ok(FlyteRunCreateOutcome::Conflict)
        }
    }

    async fn flyte_run_in_workspace(
        &self,
        workspace_id: Uuid,
        run_id: &str,
    ) -> Result<Option<FlyteRunRecord>, StorageError> {
        let row: Option<PgFlyteRunRow> = sqlx::query_as(
            "SELECT workspace_id, flow_id, trace_id, node_id, run_id, server_url, vault_key, org, project, domain, task_name, task_version, input_hash, status, phase, output_uri, poll_seconds, max_wait_at, created_at FROM flyte_runs WHERE workspace_id = $1 AND run_id = $2",
        )
        .bind(workspace_id.to_string())
        .bind(run_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(PgFlyteRunRow::into_record).transpose()
    }

    async fn update_flyte_run(&self, update: FlyteRunUpdate<'_>) -> Result<bool, StorageError> {
        let FlyteRunUpdate {
            workspace_id,
            flow_id,
            trace_id,
            node_id,
            status,
            phase,
            output_uri,
        } = update;
        Ok(sqlx::query(
            "UPDATE flyte_runs SET status = CASE WHEN status IN ('succeeded', 'failed', 'aborted', 'timed_out') THEN status ELSE $5 END, phase = CASE WHEN status IN ('succeeded', 'failed', 'aborted', 'timed_out') THEN phase ELSE $6 END, output_uri = COALESCE($7, output_uri) WHERE workspace_id = $1 AND flow_id = $2 AND trace_id = $3 AND node_id = $4",
        )
        .bind(workspace_id.to_string())
        .bind(flow_id.to_string())
        .bind(trace_id.to_string())
        .bind(node_id.to_string())
        .bind(status.as_str())
        .bind(phase)
        .bind(output_uri)
        .execute(&self.pool)
        .await?
        .rows_affected() == 1)
    }
    async fn bind_resonate_promise(
        &self,
        binding: ResonatePromiseBinding,
    ) -> Result<bool, StorageError> {
        let inserted = sqlx::query(
            "INSERT INTO resonate_promises (workspace_id, promise_id, server_url, vault_key, flow_id, parent_promise_id, function_name, target_group, request_hash, settlement_state, settlement_hash) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) ON CONFLICT (workspace_id, promise_id) DO NOTHING",
        )
        .bind(binding.workspace_id.to_string())
        .bind(&binding.promise_id)
        .bind(&binding.server_url)
        .bind(&binding.vault_key)
        .bind(binding.flow_id.to_string())
        .bind(&binding.parent_promise_id)
        .bind(&binding.function)
        .bind(&binding.group)
        .bind(&binding.request_hash)
        .bind(&binding.settlement_state)
        .bind(&binding.settlement_hash)
        .execute(&self.pool)
        .await?
        .rows_affected()
            == 1;
        if inserted {
            return Ok(true);
        }
        let existing = self
            .get_resonate_promise_in_workspace(binding.workspace_id, &binding.promise_id)
            .await?
            .ok_or_else(|| StorageError::ResonatePromiseNotFound(binding.promise_id.clone()))?;
        if existing.server_url == binding.server_url
            && existing.vault_key == binding.vault_key
            && existing.flow_id == binding.flow_id
            && existing.parent_promise_id == binding.parent_promise_id
            && existing.function == binding.function
            && existing.group == binding.group
            && existing.request_hash == binding.request_hash
        {
            Ok(false)
        } else {
            Err(StorageError::Conflict(
                "Resonate promise is bound to different execution data".into(),
            ))
        }
    }

    async fn get_resonate_promise_in_workspace(
        &self,
        workspace_id: Uuid,
        promise_id: &str,
    ) -> Result<Option<ResonatePromiseBinding>, StorageError> {
        type Row = (
            String,
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let row: Option<Row> = sqlx::query_as(
            "SELECT workspace_id, promise_id, server_url, vault_key, flow_id, parent_promise_id, function_name, target_group, request_hash, settlement_state, settlement_hash FROM resonate_promises WHERE workspace_id = $1 AND promise_id = $2",
        )
        .bind(workspace_id.to_string())
        .bind(promise_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(
            |(
                workspace,
                promise,
                server_url,
                vault_key,
                flow,
                parent,
                function,
                group,
                request_hash,
                settlement_state,
                settlement_hash,
            )| {
                Ok(ResonatePromiseBinding {
                    workspace_id: parse_uuid(&workspace)?,
                    promise_id: promise,
                    server_url,
                    vault_key,
                    flow_id: parse_uuid(&flow)?,
                    parent_promise_id: parent,
                    function,
                    group,
                    request_hash,
                    settlement_state,
                    settlement_hash,
                })
            },
        )
        .transpose()
    }

    async fn reserve_resonate_settlement(
        &self,
        workspace_id: Uuid,
        promise_id: &str,
        state: &str,
        result_hash: &str,
    ) -> Result<(), StorageError> {
        if !matches!(state, "resolved" | "rejected") {
            return Err(StorageError::Conflict(
                "Invalid Resonate settlement state".into(),
            ));
        }
        let changed = sqlx::query(
            "UPDATE resonate_promises SET settlement_state = $1, settlement_hash = $2 WHERE workspace_id = $3 AND promise_id = $4 AND settlement_state IS NULL",
        )
        .bind(state)
        .bind(result_hash)
        .bind(workspace_id.to_string())
        .bind(promise_id)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if changed == 1 {
            return Ok(());
        }
        let existing = self
            .get_resonate_promise_in_workspace(workspace_id, promise_id)
            .await?
            .ok_or_else(|| StorageError::ResonatePromiseNotFound(promise_id.to_string()))?;
        if existing.settlement_state.as_deref() == Some(state)
            && existing.settlement_hash.as_deref() == Some(result_hash)
        {
            Ok(())
        } else {
            Err(StorageError::Conflict(
                "Resonate promise has a conflicting settlement".into(),
            ))
        }
    }

    async fn consume_resonate_callback_nonce(
        &self,
        workspace_id: Uuid,
        nonce: &str,
        expires_at: chrono::DateTime<chrono::Utc>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM resonate_callback_nonces WHERE expires_at <= $1")
            .bind(now)
            .execute(&mut *tx)
            .await?;
        let inserted = sqlx::query(
            "INSERT INTO resonate_callback_nonces (workspace_id, nonce, expires_at, created_at) VALUES ($1, $2, $3, $4) ON CONFLICT (workspace_id, nonce) DO NOTHING",
        )
        .bind(workspace_id.to_string())
        .bind(nonce)
        .bind(expires_at)
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(inserted)
    }

    async fn integration_run_status_in_workspace(
        &self,
        workspace_id: Uuid,
        run_id: Uuid,
    ) -> Result<Option<IntegrationRunStatus>, StorageError> {
        type Row = (
            String,
            String,
            String,
            Option<chrono::DateTime<chrono::Utc>>,
            Option<chrono::DateTime<chrono::Utc>>,
            Option<String>,
        );
        let row: Option<Row> = sqlx::query_as(
            "SELECT binding_id, revision_id, status, started_at, finished_at, error
             FROM integration_runs WHERE workspace_id = $1 AND run_id = $2",
        )
        .bind(workspace_id.to_string())
        .bind(run_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.map(
            |(binding, revision, status, started_at, finished_at, error)| {
                Ok(IntegrationRunStatus {
                    run_id,
                    binding_id: parse_uuid(&binding)?,
                    revision_id: parse_uuid(&revision)?,
                    status: IntegrationRunState::parse(&status)?,
                    started_at,
                    finished_at,
                    error,
                })
            },
        )
        .transpose()
    }
}

fn parse_uuid(s: &str) -> Result<Uuid, StorageError> {
    Uuid::parse_str(s).map_err(|e| StorageError::Serialization(e.to_string()))
}

fn parse_checkpoint(
    ciphertext: Option<Vec<u8>>,
    nonce: Option<Vec<u8>>,
) -> Result<Option<EncryptedFlowCheckpoint>, StorageError> {
    match (ciphertext, nonce) {
        (Some(ciphertext), Some(nonce)) => Ok(Some(EncryptedFlowCheckpoint { ciphertext, nonce })),
        (None, None) => Ok(None),
        _ => Err(StorageError::Serialization(
            "incomplete encrypted checkpoint".into(),
        )),
    }
}

fn parse_flows(
    rows: Vec<(serde_json::Value, i64, Option<String>)>,
) -> Result<Vec<FlowWithRevision>, StorageError> {
    rows.into_iter()
        .map(|(data, revision, updated_by)| {
            Ok(FlowWithRevision {
                flow: serde_json::from_value(data)
                    .map_err(|e| StorageError::Serialization(e.to_string()))?,
                revision,
                updated_by: updated_by.map(|value| parse_uuid(&value)).transpose()?,
            })
        })
        .collect()
}

#[async_trait::async_trait]
impl WorkspaceRepository for PgStorage {
    async fn create_workspace(
        &self,
        owner_id: Uuid,
        name: &str,
    ) -> Result<Workspace, StorageError> {
        let id = Uuid::now_v7();
        let now = chrono::Utc::now();
        let mut tx = self.pool.begin().await?;
        sqlx::query("INSERT INTO workspaces (id, name, created_at) VALUES ($1, $2, $3)")
            .bind(id.to_string())
            .bind(name)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO workspace_members (workspace_id, user_id, role, created_at) VALUES ($1, $2, 'owner', $3)",
        )
        .bind(id.to_string())
        .bind(owner_id.to_string())
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Workspace {
            id,
            name: name.to_string(),
            created_at: now,
        })
    }

    async fn list_workspaces_for_user(
        &self,
        user_id: Uuid,
    ) -> Result<Vec<WorkspaceMembership>, StorageError> {
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            r#"SELECT w.id, w.name, m.role FROM workspace_members m
               JOIN workspaces w ON w.id = m.workspace_id
               WHERE m.user_id = $1 ORDER BY w.created_at, w.id"#,
        )
        .bind(user_id.to_string())
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter()
            .map(|(id, name, role)| {
                Ok(WorkspaceMembership {
                    id: parse_uuid(&id)?,
                    name,
                    role: WorkspaceRole::parse(&role)?,
                })
            })
            .collect()
    }

    async fn get_workspace_role(
        &self,
        workspace_id: Uuid,
        user_id: Uuid,
    ) -> Result<Option<WorkspaceRole>, StorageError> {
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT role FROM workspace_members WHERE workspace_id = $1 AND user_id = $2",
        )
        .bind(workspace_id.to_string())
        .bind(user_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.map(|(r,)| WorkspaceRole::parse(&r)).transpose()
    }

    async fn add_workspace_member(
        &self,
        workspace_id: Uuid,
        user_id: Uuid,
        role: WorkspaceRole,
    ) -> Result<(), StorageError> {
        sqlx::query(
            "INSERT INTO workspace_members (workspace_id, user_id, role, created_at) VALUES ($1, $2, $3, $4)",
        )
        .bind(workspace_id.to_string())
        .bind(user_id.to_string())
        .bind(role.as_str())
        .bind(chrono::Utc::now())
        .execute(&self.pool)
        .await
        .map_err(|e| conflict_or_db(e, "already a workspace member"))?;
        Ok(())
    }

    async fn remove_workspace_member(
        &self,
        workspace_id: Uuid,
        user_id: Uuid,
    ) -> Result<(), StorageError> {
        // The workspace row lock serializes concurrent removals, so the owner
        // count seen by the delete is current.
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT id FROM workspaces WHERE id = $1 FOR UPDATE")
            .bind(workspace_id.to_string())
            .fetch_optional(&mut *tx)
            .await?;
        let result = sqlx::query(
            r#"DELETE FROM workspace_members WHERE workspace_id = $1 AND user_id = $2
               AND (role <> 'owner' OR (SELECT COUNT(*) FROM workspace_members
                    WHERE workspace_id = $1 AND role = 'owner') > 1)"#,
        )
        .bind(workspace_id.to_string())
        .bind(user_id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        if result.rows_affected() == 1 {
            return Ok(());
        }
        match self.get_workspace_role(workspace_id, user_id).await? {
            Some(_) => Err(StorageError::Conflict(
                "cannot remove the final owner".to_string(),
            )),
            None => Err(StorageError::UserNotFound(user_id.to_string())),
        }
    }

    async fn list_workspace_members(
        &self,
        workspace_id: Uuid,
    ) -> Result<Vec<WorkspaceMember>, StorageError> {
        let rows: Vec<(String, String, String, String, String)> = sqlx::query_as(
            r#"SELECT u.id, u.email, u.username, m.role, m.source
               FROM workspace_members m JOIN users u ON u.id = m.user_id
               WHERE m.workspace_id = $1
               ORDER BY CASE m.role WHEN 'owner' THEN 0 ELSE 1 END, u.username"#,
        )
        .bind(workspace_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|(id, email, username, role, source)| {
                Ok(WorkspaceMember {
                    user_id: parse_uuid(&id)?,
                    email,
                    username,
                    role: WorkspaceRole::parse(&role)?,
                    source: MembershipSource::parse(&source)?,
                })
            })
            .collect()
    }

    async fn create_workspace_invite(
        &self,
        invite: NewInvite,
    ) -> Result<WorkspaceInvite, StorageError> {
        let now = chrono::Utc::now();
        sqlx::query(
            "INSERT INTO workspace_invites (id, workspace_id, token_hash, invited_email, role, created_by, max_uses, expires_at, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(invite.id.to_string())
        .bind(invite.workspace_id.to_string())
        .bind(&invite.token_hash)
        .bind(&invite.invited_email)
        .bind(invite.role.as_str())
        .bind(invite.created_by.to_string())
        .bind(invite.max_uses)
        .bind(invite.expires_at)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| conflict_or_db(e, "invite token collision"))?;
        Ok(WorkspaceInvite {
            id: invite.id,
            workspace_id: invite.workspace_id,
            invited_email: invite.invited_email,
            role: invite.role,
            created_by: invite.created_by,
            max_uses: invite.max_uses,
            uses_count: 0,
            expires_at: invite.expires_at,
            revoked_at: None,
            created_at: now,
        })
    }

    async fn list_workspace_invites(
        &self,
        workspace_id: Uuid,
    ) -> Result<Vec<WorkspaceInvite>, StorageError> {
        type Row = (
            String,
            Option<String>,
            String,
            String,
            Option<i64>,
            i64,
            chrono::DateTime<chrono::Utc>,
            Option<chrono::DateTime<chrono::Utc>>,
            chrono::DateTime<chrono::Utc>,
        );
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, invited_email, role, created_by, max_uses::BIGINT, uses_count::BIGINT, expires_at, revoked_at, created_at FROM workspace_invites WHERE workspace_id = $1 ORDER BY created_at DESC, id DESC",
        )
        .bind(workspace_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|r| {
                Ok(WorkspaceInvite {
                    id: parse_uuid(&r.0)?,
                    workspace_id,
                    invited_email: r.1,
                    role: WorkspaceRole::parse(&r.2)?,
                    created_by: parse_uuid(&r.3)?,
                    max_uses: r.4,
                    uses_count: r.5,
                    expires_at: r.6,
                    revoked_at: r.7,
                    created_at: r.8,
                })
            })
            .collect()
    }

    async fn revoke_workspace_invite(
        &self,
        workspace_id: Uuid,
        invite_id: Uuid,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError> {
        let result = sqlx::query(
            "UPDATE workspace_invites SET revoked_at = $3 WHERE id = $1 AND workspace_id = $2 AND revoked_at IS NULL",
        )
        .bind(invite_id.to_string())
        .bind(workspace_id.to_string())
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    async fn get_invite_preview(
        &self,
        token_hash: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<InvitePreview>, StorageError> {
        let row: Option<(
            String,
            String,
            String,
            chrono::DateTime<chrono::Utc>,
            Option<String>,
        )> = sqlx::query_as(
            r#"SELECT i.workspace_id, w.name, i.role, i.expires_at, i.invited_email
               FROM workspace_invites i JOIN workspaces w ON w.id = i.workspace_id
               WHERE i.token_hash = $1 AND i.revoked_at IS NULL
                 AND (i.max_uses IS NULL OR i.uses_count < i.max_uses)"#,
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await?;
        let Some((workspace_id, workspace_name, role, expires_at, invited_email)) = row else {
            return Ok(None);
        };
        if expires_at <= now {
            return Ok(None);
        }
        Ok(Some(InvitePreview {
            workspace_id: parse_uuid(&workspace_id)?,
            workspace_name,
            role: WorkspaceRole::parse(&role)?,
            expires_at,
            invited_email,
        }))
    }

    async fn accept_workspace_invite(
        &self,
        token_hash: &str,
        user_id: Uuid,
        user_email: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<InviteAcceptOutcome, StorageError> {
        let mut tx = self.pool.begin().await?;
        let outcome = pg_accept_invite(&mut tx, token_hash, user_id, user_email, now).await?;
        if matches!(outcome, InviteAcceptOutcome::Accepted { .. }) {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        Ok(outcome)
    }

    async fn list_group_mappings(
        &self,
        workspace_id: Uuid,
    ) -> Result<Vec<WorkspaceGroupMapping>, StorageError> {
        let rows: Vec<(String, String, String, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
            "SELECT id, oidc_group, role, created_at FROM workspace_group_mappings WHERE workspace_id = $1 ORDER BY created_at, id",
        )
        .bind(workspace_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|(id, oidc_group, role, created_at)| {
                Ok(WorkspaceGroupMapping {
                    id: parse_uuid(&id)?,
                    workspace_id,
                    oidc_group,
                    role: WorkspaceRole::parse(&role)?,
                    created_at,
                })
            })
            .collect()
    }

    async fn create_group_mapping(
        &self,
        workspace_id: Uuid,
        oidc_group: &str,
        role: WorkspaceRole,
        created_by: Option<Uuid>,
    ) -> Result<WorkspaceGroupMapping, StorageError> {
        let id = Uuid::now_v7();
        let now = chrono::Utc::now();
        sqlx::query(
            "INSERT INTO workspace_group_mappings (id, workspace_id, oidc_group, role, created_by, created_at) VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(id.to_string())
        .bind(workspace_id.to_string())
        .bind(oidc_group)
        .bind(role.as_str())
        .bind(created_by.map(|u| u.to_string()))
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| conflict_or_db(e, "group is already mapped in this workspace"))?;
        Ok(WorkspaceGroupMapping {
            id,
            workspace_id,
            oidc_group: oidc_group.to_string(),
            role,
            created_at: now,
        })
    }

    async fn delete_group_mapping(
        &self,
        workspace_id: Uuid,
        mapping_id: Uuid,
    ) -> Result<(), StorageError> {
        let result =
            sqlx::query("DELETE FROM workspace_group_mappings WHERE id = $1 AND workspace_id = $2")
                .bind(mapping_id.to_string())
                .bind(workspace_id.to_string())
                .execute(&self.pool)
                .await?;
        if result.rows_affected() == 0 {
            return Err(StorageError::UserNotFound(mapping_id.to_string()));
        }
        Ok(())
    }

    async fn reconcile_user_group_memberships(
        &self,
        user_id: Uuid,
        groups: &[String],
    ) -> Result<(), StorageError> {
        let mut tx = self.pool.begin().await?;
        let existing = pg_user_memberships(&mut tx, user_id).await?;
        let mappings = pg_mappings(&mut tx, None).await?;
        let changes = plan_group_memberships(&existing, &mappings, groups);
        pg_apply_changes(&mut tx, user_id, changes).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn reconcile_workspace_group_memberships(
        &self,
        workspace_id: Uuid,
    ) -> Result<(), StorageError> {
        let mut tx = self.pool.begin().await?;
        let mappings = pg_mappings(&mut tx, Some(workspace_id)).await?;
        let identities: Vec<(String, String)> =
            sqlx::query_as("SELECT user_id, groups_json FROM oidc_identities")
                .fetch_all(&mut *tx)
                .await?;
        let mut groups_by_user: std::collections::HashMap<Uuid, Vec<String>> = Default::default();
        for (user_id, json) in identities {
            let groups: Vec<String> = serde_json::from_str(&json)
                .map_err(|e| StorageError::Serialization(e.to_string()))?;
            groups_by_user
                .entry(parse_uuid(&user_id)?)
                .or_default()
                .extend(groups);
        }
        let group_members: Vec<(String,)> = sqlx::query_as(
            "SELECT user_id FROM workspace_members WHERE workspace_id = $1 AND source = 'oidc_group'",
        )
        .bind(workspace_id.to_string())
        .fetch_all(&mut *tx)
        .await?;
        for (user_id,) in group_members {
            groups_by_user.entry(parse_uuid(&user_id)?).or_default();
        }
        for (user_id, groups) in groups_by_user {
            let existing: Vec<_> = pg_user_memberships(&mut tx, user_id)
                .await?
                .into_iter()
                .filter(|(ws, _, _)| *ws == workspace_id)
                .collect();
            let changes = plan_group_memberships(&existing, &mappings, &groups);
            pg_apply_changes(&mut tx, user_id, changes).await?;
        }
        tx.commit().await?;
        Ok(())
    }
    async fn create_openapi_spec(
        &self,
        new_spec: NewOpenApiSpec,
    ) -> Result<OpenApiSpecSummary, StorageError> {
        let id = Uuid::now_v7();
        let created_at = chrono::Utc::now();
        sqlx::query(
            "INSERT INTO workspace_openapi_specs (id, workspace_id, name, title, spec_version, spec, sha256, created_by, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(id.to_string())
        .bind(new_spec.workspace_id.to_string())
        .bind(&new_spec.name)
        .bind(&new_spec.title)
        .bind(&new_spec.spec_version)
        .bind(&new_spec.spec)
        .bind(&new_spec.sha256)
        .bind(new_spec.created_by.map(|user_id| user_id.to_string()))
        .bind(created_at)
        .execute(&self.pool)
        .await
        .map_err(|error| conflict_or_db(error, "OpenAPI spec name already exists in this workspace"))?;
        Ok(OpenApiSpecSummary {
            id,
            name: new_spec.name,
            title: new_spec.title,
            spec_version: new_spec.spec_version,
            created_at,
        })
    }

    async fn list_openapi_specs(
        &self,
        workspace_id: Uuid,
    ) -> Result<Vec<OpenApiSpecSummary>, StorageError> {
        let rows: Vec<(
            String,
            String,
            String,
            String,
            chrono::DateTime<chrono::Utc>,
        )> = sqlx::query_as(
            "SELECT id, name, title, spec_version, created_at FROM workspace_openapi_specs WHERE workspace_id = $1 ORDER BY created_at DESC, id DESC",
        )
        .bind(workspace_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|(id, name, title, spec_version, created_at)| {
                Ok(OpenApiSpecSummary {
                    id: parse_uuid(&id)?,
                    name,
                    title,
                    spec_version,
                    created_at,
                })
            })
            .collect()
    }

    async fn get_openapi_spec(
        &self,
        workspace_id: Uuid,
        spec_id: Uuid,
    ) -> Result<Option<serde_json::Value>, StorageError> {
        let spec: Option<serde_json::Value> = sqlx::query_scalar(
            "SELECT spec FROM workspace_openapi_specs WHERE workspace_id = $1 AND id = $2",
        )
        .bind(workspace_id.to_string())
        .bind(spec_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        Ok(spec)
    }

    async fn delete_openapi_spec(
        &self,
        workspace_id: Uuid,
        spec_id: Uuid,
    ) -> Result<bool, StorageError> {
        let result =
            sqlx::query("DELETE FROM workspace_openapi_specs WHERE workspace_id = $1 AND id = $2")
                .bind(workspace_id.to_string())
                .bind(spec_id.to_string())
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() == 1)
    }
}

async fn pg_user_memberships(
    tx: &mut sqlx::PgConnection,
    user_id: Uuid,
) -> Result<Vec<(Uuid, WorkspaceRole, MembershipSource)>, StorageError> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT workspace_id, role, source FROM workspace_members WHERE user_id = $1",
    )
    .bind(user_id.to_string())
    .fetch_all(&mut *tx)
    .await?;
    rows.into_iter()
        .map(|(ws, role, source)| {
            Ok((
                parse_uuid(&ws)?,
                WorkspaceRole::parse(&role)?,
                MembershipSource::parse(&source)?,
            ))
        })
        .collect()
}

async fn pg_mappings(
    tx: &mut sqlx::PgConnection,
    workspace_id: Option<Uuid>,
) -> Result<Vec<(Uuid, String, WorkspaceRole)>, StorageError> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT workspace_id, oidc_group, role FROM workspace_group_mappings WHERE $1::text IS NULL OR workspace_id = $1::text",
    )
    .bind(workspace_id.map(|w| w.to_string()))
    .fetch_all(&mut *tx)
    .await?;
    rows.into_iter()
        .map(|(ws, group, role)| Ok((parse_uuid(&ws)?, group, WorkspaceRole::parse(&role)?)))
        .collect()
}

async fn pg_apply_changes(
    tx: &mut sqlx::PgConnection,
    user_id: Uuid,
    changes: Vec<GroupMembershipChange>,
) -> Result<(), StorageError> {
    for change in changes {
        match change {
            GroupMembershipChange::Insert(ws, role) => {
                sqlx::query(
                    "INSERT INTO workspace_members (workspace_id, user_id, role, created_at, source) VALUES ($1, $2, $3, $4, 'oidc_group') ON CONFLICT DO NOTHING",
                )
                .bind(ws.to_string())
                .bind(user_id.to_string())
                .bind(role.as_str())
                .bind(chrono::Utc::now())
                .execute(&mut *tx)
                .await?;
            }
            GroupMembershipChange::SetRole(ws, role) => {
                sqlx::query(
                    "UPDATE workspace_members SET role = $3 WHERE workspace_id = $1 AND user_id = $2 AND source = 'oidc_group'",
                )
                .bind(ws.to_string())
                .bind(user_id.to_string())
                .bind(role.as_str())
                .execute(&mut *tx)
                .await?;
            }
            GroupMembershipChange::Delete(ws) => {
                sqlx::query(
                    "DELETE FROM workspace_members WHERE workspace_id = $1 AND user_id = $2 AND source = 'oidc_group'",
                )
                .bind(ws.to_string())
                .bind(user_id.to_string())
                .execute(&mut *tx)
                .await?;
            }
        }
    }
    Ok(())
}

#[async_trait::async_trait]
impl ExecutionRepository for PgStorage {
    async fn record_start(
        &self,
        flow_id: Uuid,
        trace_id: Uuid,
        owner_id: Uuid,
    ) -> Result<Uuid, StorageError> {
        let id = Uuid::now_v7();

        sqlx::query(
            r#"
            INSERT INTO executions
                (id, flow_id, trace_id, status, started_at, node_logs, owner_id, owner_heartbeat_at)
            VALUES ($1, $2, $3, 'running', NOW(), '{}', $4, NOW())
            "#,
        )
        .bind(id.to_string())
        .bind(flow_id.to_string())
        .bind(trace_id.to_string())
        .bind(owner_id.to_string())
        .execute(&self.pool)
        .await?;

        Ok(id)
    }

    async fn record_completion(
        &self,
        execution_id: Uuid,
        owner_id: Uuid,
        status: &str,
        duration_ms: u64,
        error: Option<&str>,
    ) -> Result<(), StorageError> {
        let dur = duration_ms as i64;

        sqlx::query(
            r#"
            UPDATE executions
            SET status = $1, completed_at = NOW(), duration_ms = $2, error = $3
            WHERE id = $4 AND status = 'running' AND owner_id = $5
            "#,
        )
        .bind(status)
        .bind(dur)
        .bind(error)
        .bind(execution_id.to_string())
        .bind(owner_id.to_string())
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    async fn heartbeat_running(&self, owner_id: Uuid) -> Result<u64, StorageError> {
        let result = sqlx::query(
            "UPDATE executions SET owner_heartbeat_at = NOW() WHERE owner_id = $1 AND status = 'running'",
        )
        .bind(owner_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    async fn interrupt_stale_running(
        &self,
        heartbeat_before: chrono::DateTime<chrono::Utc>,
        reason: &str,
    ) -> Result<u64, StorageError> {
        let result = sqlx::query(
            r#"
            UPDATE executions
            SET status = 'interrupted', completed_at = NOW(), error = $1
            WHERE status = 'running'
              AND owner_id IS NOT NULL
              AND (owner_heartbeat_at IS NULL OR owner_heartbeat_at < $2)
            "#,
        )
        .bind(reason)
        .bind(heartbeat_before)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    async fn interrupt_running(
        &self,
        started_before: chrono::DateTime<chrono::Utc>,
        reason: &str,
    ) -> Result<u64, StorageError> {
        let result = sqlx::query(
            r#"
            UPDATE executions
            SET status = 'stopped', completed_at = NOW(), error = $1
            WHERE status = 'running' AND started_at < $2
            "#,
        )
        .bind(reason)
        .bind(started_before)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    async fn get_history_in_workspace(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        limit: usize,
    ) -> Result<Vec<ExecutionRecord>, StorageError> {
        if FlowRepository::get_flow_workspace(self, flow_id).await? != workspace_id {
            return Err(StorageError::FlowNotFound(flow_id));
        }
        self.history_rows(flow_id, limit).await
    }
}

type UserRow = (
    String,
    String,
    String,
    String,
    String,
    chrono::DateTime<chrono::Utc>,
    chrono::DateTime<chrono::Utc>,
);

// The projection is a compile-time constant; callers only add fixed table filters.
const USER_COLUMNS: &str =
    "id, email, username, COALESCE(password_hash, ''), roles, created_at, updated_at";

fn user_record(row: UserRow) -> Result<UserRecord, StorageError> {
    Ok(UserRecord {
        id: parse_uuid(&row.0)?,
        email: row.1,
        username: row.2,
        password_hash: row.3,
        roles: row
            .4
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        created_at: row.5,
        updated_at: row.6,
    })
}

/// Inserts a user, their personal workspace and owner membership.
/// `password_hash` is `None` for OIDC-only users.
async fn insert_user_with_workspace(
    tx: &mut sqlx::PgConnection,
    user: &UserRecord,
    password_hash: Option<&str>,
) -> Result<(), sqlx::Error> {
    let workspace_id = personal_workspace_id(user.id).to_string();
    sqlx::query(
        r#"INSERT INTO users (id, email, username, password_hash, roles, created_at, updated_at)
           VALUES ($1, $2, $3, $4, $5, $6, $7)"#,
    )
    .bind(user.id.to_string())
    .bind(&user.email)
    .bind(&user.username)
    .bind(password_hash)
    .bind(user.roles.join(","))
    .bind(user.created_at)
    .bind(user.updated_at)
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO workspaces (id, name, created_at) VALUES ($1, 'Personal', $2)")
        .bind(&workspace_id)
        .bind(user.created_at)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO workspace_members (workspace_id, user_id, role, created_at) VALUES ($1, $2, 'owner', $3)",
    )
    .bind(&workspace_id)
    .bind(user.id.to_string())
    .bind(user.created_at)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

#[async_trait::async_trait]
impl UserRepository for PgStorage {
    async fn create_user(&self, user: &UserRecord) -> Result<(), StorageError> {
        let mut tx = self.pool.begin().await?;
        insert_user_with_workspace(&mut tx, user, Some(&user.password_hash)).await?;
        tx.commit().await?;

        tracing::debug!(user_id = %user.id, "User created in SQLite");
        Ok(())
    }

    async fn create_oidc_user(
        &self,
        issuer: &str,
        subject: &str,
        email: &str,
    ) -> Result<UserRecord, StorageError> {
        let now = chrono::Utc::now();
        let user = UserRecord {
            id: Uuid::now_v7(),
            email: email.to_string(),
            username: oidc_username(issuer, subject),
            password_hash: String::new(),
            roles: vec!["user".to_string()],
            created_at: now,
            updated_at: now,
        };
        let mut tx = self.pool.begin().await?;
        insert_user_with_workspace(&mut tx, &user, None)
            .await
            .map_err(|e| conflict_or_db(e, "email or OIDC identity already exists"))?;
        sqlx::query(
            "INSERT INTO oidc_identities (issuer, subject, user_id, created_at) VALUES ($1, $2, $3, $4)",
        )
        .bind(issuer)
        .bind(subject)
        .bind(user.id.to_string())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| conflict_or_db(e, "OIDC identity already linked"))?;
        tx.commit().await?;
        Ok(user)
    }

    async fn link_oidc_identity(
        &self,
        user_id: Uuid,
        issuer: &str,
        subject: &str,
    ) -> Result<(), StorageError> {
        sqlx::query(
            "INSERT INTO oidc_identities (issuer, subject, user_id, created_at) VALUES ($1, $2, $3, $4)",
        )
        .bind(issuer)
        .bind(subject)
        .bind(user_id.to_string())
        .bind(chrono::Utc::now())
        .execute(&self.pool)
        .await
        .map_err(|e| conflict_or_db(e, "OIDC identity already linked"))?;
        Ok(())
    }

    async fn record_oidc_groups(
        &self,
        issuer: &str,
        subject: &str,
        groups: &[String],
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), StorageError> {
        let json = serde_json::to_string(groups)
            .map_err(|e| StorageError::Serialization(e.to_string()))?;
        sqlx::query(
            "UPDATE oidc_identities SET groups_json = $3, groups_updated_at = $4 WHERE issuer = $1 AND subject = $2",
        )
        .bind(issuer)
        .bind(subject)
        .bind(json)
        .bind(at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get_oidc_groups(
        &self,
        issuer: &str,
        subject: &str,
    ) -> Result<Option<Vec<String>>, StorageError> {
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT groups_json FROM oidc_identities WHERE issuer = $1 AND subject = $2",
        )
        .bind(issuer)
        .bind(subject)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|(json,)| {
            serde_json::from_str(&json).map_err(|e| StorageError::Serialization(e.to_string()))
        })
        .transpose()
    }

    async fn get_user_by_oidc_identity(
        &self,
        issuer: &str,
        subject: &str,
    ) -> Result<Option<UserRecord>, StorageError> {
        let row: Option<UserRow> = sqlx::query_as(
            "SELECT u.id, u.email, u.username, COALESCE(u.password_hash, ''), u.roles, u.created_at, u.updated_at \
             FROM oidc_identities i JOIN users u ON u.id = i.user_id WHERE i.issuer = $1 AND i.subject = $2",
        )
        .bind(issuer)
        .bind(subject)
        .fetch_optional(&self.pool)
        .await?;
        row.map(user_record).transpose()
    }
    async fn create_oidc_attempt(
        &self,
        state_hash: &str,
        nonce: &str,
        pkce_verifier: &str,
        link_user_id: Option<Uuid>,
        return_to: &str,
        expires_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), StorageError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM oidc_attempts WHERE expires_at <= $1")
            .bind(chrono::Utc::now())
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO oidc_attempts (state_hash, nonce, pkce_verifier, link_user_id, return_to, expires_at) \
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(state_hash)
        .bind(nonce)
        .bind(pkce_verifier)
        .bind(link_user_id.map(|id| id.to_string()))
        .bind(return_to)
        .bind(expires_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| conflict_or_db(e, "OIDC state already exists"))?;
        tx.commit().await?;
        Ok(())
    }

    async fn consume_oidc_attempt(
        &self,
        state_hash: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<crate::repository::OidcAttempt>, StorageError> {
        let mut tx = self.pool.begin().await?;
        let row: Option<(String, String, Option<String>, String)> = sqlx::query_as(
            "DELETE FROM oidc_attempts WHERE state_hash = $1 AND expires_at > $2 \
             RETURNING nonce, pkce_verifier, link_user_id, return_to",
        )
        .bind(state_hash)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let attempt = row
            .map(|(nonce, pkce_verifier, user_id, return_to)| -> Result<
                crate::repository::OidcAttempt,
                StorageError,
            > {
                Ok(crate::repository::OidcAttempt {
                    nonce,
                    pkce_verifier,
                    link_user_id: user_id
                        .map(|id| {
                            Uuid::parse_str(&id).map_err(|e| {
                                StorageError::Serialization(format!("invalid OIDC user id: {e}"))
                            })
                        })
                        .transpose()?,
                    return_to,
                })
            })
            .transpose()?;
        tx.commit().await?;
        Ok(attempt)
    }

    async fn get_user_by_id(&self, id: Uuid) -> Result<UserRecord, StorageError> {
        let row: UserRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {USER_COLUMNS} FROM users WHERE id = $1"
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?
        .ok_or(StorageError::UserNotFound(id.to_string()))?;
        user_record(row)
    }

    async fn email_exists_case_insensitive(&self, email: &str) -> Result<bool, StorageError> {
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE LOWER(email) = LOWER($1))")
            .bind(email)
            .fetch_one(&self.pool)
            .await
            .map_err(Into::into)
    }

    async fn get_user_by_email(&self, email: &str) -> Result<UserRecord, StorageError> {
        let row: UserRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {USER_COLUMNS} FROM users WHERE email = $1"
        )))
        .bind(email)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(StorageError::UserNotFound(email.to_string()))?;
        user_record(row)
    }

    async fn get_user_by_username(&self, username: &str) -> Result<UserRecord, StorageError> {
        let row: UserRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {USER_COLUMNS} FROM users WHERE username = $1"
        )))
        .bind(username)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(StorageError::UserNotFound(username.to_string()))?;
        user_record(row)
    }
}

#[derive(sqlx::FromRow)]
struct PgInviteAcceptRow {
    id: String,
    workspace_id: String,
    invited_email: Option<String>,
    role: String,
    expires_at: chrono::DateTime<chrono::Utc>,
    usable: bool,
}

async fn pg_accept_invite(
    conn: &mut sqlx::PgConnection,
    token_hash: &str,
    user_id: Uuid,
    user_email: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<InviteAcceptOutcome, StorageError> {
    let row: Option<PgInviteAcceptRow> = sqlx::query_as(
        r#"SELECT id, workspace_id, invited_email, role, expires_at,
                  (revoked_at IS NULL AND (max_uses IS NULL OR uses_count < max_uses)) AS usable
           FROM workspace_invites WHERE token_hash = $1 FOR UPDATE"#,
    )
    .bind(token_hash)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(InviteAcceptOutcome::Invalid);
    };
    if !row.usable || row.expires_at <= now {
        return Ok(InviteAcceptOutcome::Invalid);
    }
    if row
        .invited_email
        .as_ref()
        .is_some_and(|email| !email.eq_ignore_ascii_case(user_email))
    {
        return Ok(InviteAcceptOutcome::EmailMismatch);
    }
    let role = WorkspaceRole::parse(&row.role)?;
    let inserted = sqlx::query(
        "INSERT INTO workspace_members (workspace_id, user_id, role, created_at, source) VALUES ($1, $2, $3, $4, 'manual') ON CONFLICT DO NOTHING",
    )
    .bind(&row.workspace_id)
    .bind(user_id.to_string())
    .bind(role.as_str())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    if inserted.rows_affected() == 0 {
        return Ok(InviteAcceptOutcome::AlreadyMember);
    }
    sqlx::query("UPDATE workspace_invites SET uses_count = uses_count + 1 WHERE id = $1")
        .bind(&row.id)
        .execute(&mut *conn)
        .await?;
    Ok(InviteAcceptOutcome::Accepted {
        workspace_id: parse_uuid(&row.workspace_id)?,
        role,
    })
}
