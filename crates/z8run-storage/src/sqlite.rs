//! SQLite implementation of the storage repositories.

use sqlx::sqlite::{SqlitePool, SqlitePoolOptions};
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
struct SqliteExecutionHistoryRow {
    id: String,
    flow_id: String,
    trace_id: String,
    status: String,
    started_at: String,
    completed_at: Option<String>,
    duration_ms: Option<i64>,
    error: Option<String>,
    node_logs: String,
}

#[derive(sqlx::FromRow)]
struct SqliteFlyteRunRow {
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
    poll_seconds: i64,
    max_wait_at: String,
    created_at: String,
}

impl SqliteFlyteRunRow {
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
            max_wait_at: parse_time(&self.max_wait_at)?,
            created_at: parse_time(&self.created_at)?,
        })
    }
}

/// SQLite-backed storage for flows and executions.
#[derive(Clone)]
pub struct SqliteStorage {
    pool: SqlitePool,
}

impl SqliteStorage {
    /// Creates a new SQLite storage with the given connection URL.
    /// Example URL: `sqlite://./data/z8run.db?mode=rwc`
    pub async fn new(database_url: &str) -> Result<Self, StorageError> {
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect(database_url)
            .await
            .map_err(|e| StorageError::Database(format!("Failed to connect: {}", e)))?;

        Ok(Self { pool })
    }

    /// Builds storage from an existing pool (used for embedding and tests).
    pub fn from_pool(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Returns a reference to the underlying connection pool.
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Runs migrations on this pool.
    pub async fn migrate(&self) -> Result<(), StorageError> {
        crate::migration::run_sqlite_migrations(&self.pool).await
    }
    async fn history_rows(
        &self,
        flow_id: Uuid,
        limit: usize,
    ) -> Result<Vec<ExecutionRecord>, StorageError> {
        let flow_id_str = flow_id.to_string();
        let limit_i64 = limit as i64;

        let rows: Vec<SqliteExecutionHistoryRow> = sqlx::query_as(
            r#"
                SELECT id, flow_id, trace_id, status, started_at, completed_at, duration_ms, error, node_logs
                FROM executions
                WHERE flow_id = ?1
                ORDER BY started_at DESC
                LIMIT ?2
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
                started_at: chrono::DateTime::parse_from_rfc3339(&row.started_at)
                    .map_err(|e| StorageError::Serialization(e.to_string()))?
                    .with_timezone(&chrono::Utc),
                completed_at: row.completed_at.as_ref().and_then(|s| {
                    chrono::DateTime::parse_from_rfc3339(s)
                        .ok()
                        .map(|dt| dt.with_timezone(&chrono::Utc))
                }),
                duration_ms: row.duration_ms.map(|v| v as u64),
                error: row.error,
                node_logs: serde_json::from_str(&row.node_logs).unwrap_or_default(),
            };
            records.push(record);
        }

        Ok(records)
    }
}

#[async_trait::async_trait]
impl FlowRepository for SqliteStorage {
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
            serde_json::to_string(flow).map_err(|e| StorageError::Serialization(e.to_string()))?;

        let created_by = created_by.map(|user_id| user_id.to_string());
        // The conflict branch only fires for the same workspace, so an id that
        // exists elsewhere is neither overwritten nor reassigned.
        let result = sqlx::query(
            r#"
            INSERT INTO flows (id, name, description, version, data, status, user_id, workspace_id, created_at, updated_at, updated_by)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
            ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                description = excluded.description,
                version = excluded.version,
                data = excluded.data,
                status = excluded.status,
                updated_at = excluded.updated_at,
                revision = flows.revision + 1
            WHERE flows.workspace_id = excluded.workspace_id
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
        .bind(flow.created_at.to_rfc3339())
        .bind(chrono::Utc::now().to_rfc3339())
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
            serde_json::to_string(flow).map_err(|e| StorageError::Serialization(e.to_string()))?;
        let updated: Option<(i64,)> = sqlx::query_as(
            r#"
            UPDATE flows
            SET name = ?1, description = ?2, version = ?3, data = ?4, status = ?5,
                updated_at = ?6, updated_by = ?7, revision = revision + 1
            WHERE id = ?8 AND workspace_id = ?9 AND revision = ?10
            RETURNING revision
            "#,
        )
        .bind(&flow.name)
        .bind(&flow.description)
        .bind(&flow.version)
        .bind(data)
        .bind(flow.status.to_string())
        .bind(flow.updated_at.to_rfc3339())
        .bind(updated_by.to_string())
        .bind(flow.id.to_string())
        .bind(workspace_id.to_string())
        .bind(expected_revision)
        .fetch_optional(&self.pool)
        .await?;

        if let Some((revision,)) = updated {
            return Ok(revision);
        }
        let exists: Option<(i64,)> =
            sqlx::query_as("SELECT 1 FROM flows WHERE id = ?1 AND workspace_id = ?2")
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
        let (data, revision, updated_by): (String, i64, Option<String>) = sqlx::query_as(
            "SELECT data, revision, updated_by FROM flows WHERE id = ?1 AND workspace_id = ?2",
        )
        .bind(id.to_string())
        .bind(workspace_id.to_string())
        .fetch_optional(&self.pool)
        .await?
        .ok_or(StorageError::FlowNotFound(id))?;

        Ok(FlowWithRevision {
            flow: serde_json::from_str(&data)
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
            "SELECT revision, updated_by FROM flows WHERE id = ?1 AND workspace_id = ?2",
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
        let row: (String,) =
            sqlx::query_as("SELECT data FROM flows WHERE id = ?1 AND workspace_id = ?2")
                .bind(id.to_string())
                .bind(workspace_id.to_string())
                .fetch_optional(&self.pool)
                .await?
                .ok_or(StorageError::FlowNotFound(id))?;

        serde_json::from_str(&row.0).map_err(|e| StorageError::Serialization(e.to_string()))
    }

    async fn list_flows_in_workspace(
        &self,
        workspace_id: Uuid,
    ) -> Result<Vec<FlowWithRevision>, StorageError> {
        let rows: Vec<(String, i64, Option<String>)> = sqlx::query_as(
            "SELECT data, revision, updated_by FROM flows WHERE workspace_id = ?1 ORDER BY updated_at DESC",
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

        let bound: Option<(i64,)> = sqlx::query_as(
            "SELECT 1 FROM integration_bindings WHERE workspace_id = ?1 AND flow_id = ?2",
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
        let result = sqlx::query("DELETE FROM flows WHERE id = ?1 AND workspace_id = ?2")
            .bind(&id_str)
            .bind(workspace_id.to_string())
            .execute(&mut *tx)
            .await?;
        if result.rows_affected() == 0 {
            return Err(StorageError::FlowNotFound(id));
        }
        sqlx::query("DELETE FROM hook_routes WHERE flow_id = ?1")
            .bind(&id_str)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM flow_deployments WHERE flow_id = ?1")
            .bind(&id_str)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM deployment_revisions WHERE flow_id = ?1 AND workspace_id = ?2")
            .bind(&id_str)
            .bind(workspace_id.to_string())
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;
        Ok(())
    }

    async fn get_flow_workspace(&self, id: Uuid) -> Result<Uuid, StorageError> {
        let row: (String,) = sqlx::query_as("SELECT workspace_id FROM flows WHERE id = ?1")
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
        let now = chrono::Utc::now().to_rfc3339();
        let snapshot_json = serde_json::to_string(snapshot)
            .map_err(|e| StorageError::Serialization(e.to_string()))?;

        // Snapshot and routes change together or not at all, so a hook can
        // never match a route whose snapshot is missing or stale.
        let mut tx = self.pool.begin().await?;

        let owned: Option<(i64,)> =
            sqlx::query_as("SELECT 1 FROM flows WHERE id = ?1 AND workspace_id = ?2")
                .bind(&flow_id_str)
                .bind(&workspace_str)
                .fetch_optional(&mut *tx)
                .await?;
        if owned.is_none() {
            return Err(StorageError::FlowNotFound(flow_id));
        }
        let revision_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO deployment_revisions (revision_id, flow_id, workspace_id, snapshot, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(revision_id.to_string())
        .bind(&flow_id_str)
        .bind(&workspace_str)
        .bind(&snapshot_json)
        .bind(&now)
        .execute(&mut *tx)
        .await?;

        sqlx::query("DELETE FROM hook_routes WHERE flow_id = ?1")
            .bind(&flow_id_str)
            .execute(&mut *tx)
            .await?;

        sqlx::query(
            r#"INSERT INTO flow_deployments (flow_id, workspace_id, user_id, snapshot, deployed_at, revision_id)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6)
               ON CONFLICT(flow_id) DO UPDATE SET
                   workspace_id = excluded.workspace_id,
                   user_id = excluded.user_id,
                   snapshot = excluded.snapshot,
                   deployed_at = excluded.deployed_at,
                   revision_id = excluded.revision_id"#,
        )
        .bind(&flow_id_str)
        .bind(&workspace_str)
        .bind(&user_id_str)
        .bind(&snapshot_json)
        .bind(&now)
        .bind(revision_id.to_string())
        .execute(&mut *tx)
        .await?;

        for route in routes {
            sqlx::query(
                r#"INSERT INTO hook_routes (flow_id, workspace_id, user_id, method, path, node_id, node_type, created_at)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"#,
            )
            .bind(&flow_id_str)
            .bind(&workspace_str)
            .bind(&user_id_str)
            .bind(&route.method)
            .bind(&route.path)
            .bind(&route.node_id)
            .bind(&route.node_type)
            .bind(&now)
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
        let now = chrono::Utc::now().to_rfc3339();
        let snapshot_json = serde_json::to_string(snapshot)
            .map_err(|e| StorageError::Serialization(e.to_string()))?;
        let mut tx = self.pool.begin().await?;
        let owned: Option<(i64,)> =
            sqlx::query_as("SELECT 1 FROM flows WHERE id = ?1 AND workspace_id = ?2")
                .bind(&flow_id_str)
                .bind(&workspace_str)
                .fetch_optional(&mut *tx)
                .await?;
        if owned.is_none() {
            return Err(StorageError::FlowNotFound(flow_id));
        }
        let revision_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO deployment_revisions (revision_id, flow_id, workspace_id, snapshot, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(revision_id.to_string())
        .bind(&flow_id_str)
        .bind(&workspace_str)
        .bind(&snapshot_json)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM hook_routes WHERE flow_id = ?1")
            .bind(&flow_id_str)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM flow_schedules WHERE workspace_id = ?1 AND flow_id = ?2")
            .bind(&workspace_str)
            .bind(&flow_id_str)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            r#"INSERT INTO flow_deployments (flow_id, workspace_id, user_id, snapshot, deployed_at, revision_id)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6)
               ON CONFLICT(flow_id) DO UPDATE SET
                   workspace_id = excluded.workspace_id,
                   user_id = excluded.user_id,
                   snapshot = excluded.snapshot,
                   deployed_at = excluded.deployed_at,
                   revision_id = excluded.revision_id"#,
        )
        .bind(&flow_id_str)
        .bind(&workspace_str)
        .bind(&user_id_str)
        .bind(&snapshot_json)
        .bind(&now)
        .bind(revision_id.to_string())
        .execute(&mut *tx)
        .await?;
        for route in routes {
            sqlx::query(
                r#"INSERT INTO hook_routes (flow_id, workspace_id, user_id, method, path, node_id, node_type, created_at)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"#,
            )
            .bind(&flow_id_str)
            .bind(&workspace_str)
            .bind(&user_id_str)
            .bind(&route.method)
            .bind(&route.path)
            .bind(&route.node_id)
            .bind(&route.node_type)
            .bind(&now)
            .execute(&mut *tx)
            .await?;
        }
        for schedule in schedules {
            if schedule.workspace_id != workspace_id || schedule.flow_id != flow_id {
                return Err(StorageError::Conflict(
                    "schedule scope does not match deployment".into(),
                ));
            }
            let schedule_snapshot = serde_json::to_string(&schedule.snapshot)
                .map_err(|e| StorageError::Serialization(e.to_string()))?;
            sqlx::query(
                "INSERT INTO flow_schedules (workspace_id, flow_id, trigger_node_id, trigger_type, flow_snapshot, config, next_fire_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .bind(&workspace_str)
            .bind(&flow_id_str)
            .bind(&schedule.trigger_node_id)
            .bind(&schedule.trigger_type)
            .bind(schedule_snapshot)
            .bind(serde_json::to_string(&schedule.config).map_err(|e| StorageError::Serialization(e.to_string()))?)
            .bind(fmt_time(schedule.next_fire_at))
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
               WHERE r.flow_id = ?1 AND r.method = ?2 AND r.path = ?3"#,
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
        let row: Option<(String,)> = sqlx::query_as(
            r#"SELECT r.snapshot FROM flow_deployments d
               JOIN deployment_revisions r ON r.revision_id = d.revision_id AND r.flow_id = d.flow_id AND r.workspace_id = d.workspace_id
               JOIN flows f ON f.id = d.flow_id AND f.workspace_id = d.workspace_id
               WHERE d.flow_id = ?1 AND d.workspace_id = ?2 AND d.revision_id IS NOT NULL"#,
        )
        .bind(flow_id.to_string())
        .bind(workspace_id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        row.map(|(json,)| {
            serde_json::from_str(&json).map_err(|e| StorageError::Serialization(e.to_string()))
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
        let owned: Option<(i64,)> =
            sqlx::query_as("SELECT 1 FROM flows WHERE id = ?1 AND workspace_id = ?2")
                .bind(&flow_id_str)
                .bind(workspace_id.to_string())
                .fetch_optional(&mut *tx)
                .await?;
        if owned.is_none() {
            return Err(StorageError::FlowNotFound(flow_id));
        }
        sqlx::query("DELETE FROM hook_routes WHERE flow_id = ?1")
            .bind(&flow_id_str)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM flow_schedules WHERE workspace_id = ?1 AND flow_id = ?2")
            .bind(workspace_id.to_string())
            .bind(&flow_id_str)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE flow_deployments SET revision_id = NULL WHERE flow_id = ?1")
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
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT snapshot FROM deployment_revisions WHERE revision_id = ?1 AND flow_id = ?2 AND workspace_id = ?3",
        )
        .bind(revision_id.to_string())
        .bind(flow_id.to_string())
        .bind(workspace_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.map(|(json,)| {
            serde_json::from_str(&json).map_err(|e| StorageError::Serialization(e.to_string()))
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
            "SELECT workspace_id FROM integration_accounts WHERE connector = ?1 AND external_account_id = ?2",
        )
        .bind(connector)
        .bind(external_account_id)
        .fetch_optional(&mut *tx)
        .await?;
        let workspace_account: Option<(String,)> = sqlx::query_as(
            "SELECT external_account_id FROM integration_accounts WHERE connector = ?1 AND workspace_id = ?2",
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
                sqlx::query("INSERT INTO integration_accounts (connector, external_account_id, workspace_id) VALUES (?1, ?2, ?3)")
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
        let now = chrono::Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO integration_bindings (z8_binding_id, workspace_id, connector, external_account_id, source_kind, source_ref, flow_id, deployment_revision_id, status, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'active', ?9)",
        )
        .bind(binding_id.to_string())
        .bind(workspace_id.to_string())
        .bind(connector)
        .bind(external_account_id)
        .bind(source_kind)
        .bind(source_ref)
        .bind(flow_id.to_string())
        .bind(revision_id.to_string())
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(|e| conflict_or_db(e, "integration binding already exists or references a foreign revision"))?;
        sqlx::query("INSERT INTO integration_keys (key_id, binding_id, state, created_at) VALUES (?1, ?2, 'active', ?3)")
            .bind(key_id.to_string())
            .bind(binding_id.to_string())
            .bind(now)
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
            "SELECT status FROM integration_bindings WHERE workspace_id = ?1 AND connector = ?2 AND z8_binding_id = ?3",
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
            "SELECT key_id FROM integration_keys WHERE binding_id = ?1 AND state = 'retiring'",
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
            "SELECT key_id FROM integration_keys WHERE binding_id = ?1 AND state = 'active'",
        )
        .bind(binding_id.to_string())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| {
            StorageError::Conflict("integration binding has no active key".to_string())
        })?;
        let now = chrono::Utc::now().to_rfc3339();
        sqlx::query("UPDATE integration_keys SET state = 'retiring' WHERE key_id = ?1")
            .bind(&old_key.0)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO integration_keys (key_id, binding_id, state, created_at) VALUES (?1, ?2, 'active', ?3)")
            .bind(new_key_id.to_string())
            .bind(binding_id.to_string())
            .bind(now)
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
            "UPDATE integration_keys SET state = 'disabled' WHERE key_id = ?1 AND binding_id = ?2 AND state IN ('retiring', 'disabled') AND binding_id IN (SELECT z8_binding_id FROM integration_bindings WHERE workspace_id = ?3 AND connector = ?4)",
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
        let exists: Option<(i64,)> = sqlx::query_as(
            "SELECT 1 FROM integration_bindings WHERE workspace_id = ?1 AND connector = ?2 AND z8_binding_id = ?3",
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
            sqlx::query_as("SELECT key_id FROM integration_keys WHERE binding_id = ?1")
                .bind(binding_id.to_string())
                .fetch_all(&mut *tx)
                .await?;
        sqlx::query("UPDATE integration_bindings SET status = 'disabled' WHERE z8_binding_id = ?1")
            .bind(binding_id.to_string())
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE integration_keys SET state = 'disabled' WHERE binding_id = ?1")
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
             LEFT JOIN integration_keys k ON k.binding_id = b.z8_binding_id AND k.key_id = ?2
             WHERE b.z8_binding_id = ?1 AND b.status = 'active'", 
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
        let body = serde_json::to_string(event_body)
            .map_err(|e| StorageError::Serialization(e.to_string()))?;
        let mut conn = self.pool.acquire().await?;
        // IMMEDIATE takes the write lock up front: no read-to-write upgrade failure.
        sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
        let result: Result<(IntegrationReceiptOutcome, bool), StorageError> = async {
            use IntegrationReceiptOutcome as O;
            let binding: Option<(String, String, String, String, String)> = sqlx::query_as(
                "SELECT workspace_id, source_kind, source_ref, deployment_revision_id, status FROM integration_bindings WHERE z8_binding_id = ?1",
            )
            .bind(binding_id.to_string())
            .fetch_optional(&mut *conn)
            .await?;
            let Some((workspace_id, source_kind, source_ref, revision_id, status)) = binding else {
                return Ok((O::BindingNotFound, false));
            };
            if status != "active" {
                return Ok((O::BindingNotFound, false));
            }
            let key: Option<(String,)> = sqlx::query_as(
                "SELECT state FROM integration_keys WHERE key_id = ?1 AND binding_id = ?2",
            )
            .bind(key_id.to_string())
            .bind(binding_id.to_string())
            .fetch_optional(&mut *conn)
            .await?;
            if !matches!(&key, Some((state,)) if state == "active" || state == "retiring") {
                return Ok((O::KeyUnavailable, false));
            }
            if source_kind != event_source_kind || source_ref != event_source_ref {
                return Ok((O::SourceMismatch, false));
            }
            sqlx::query("DELETE FROM integration_nonces WHERE binding_id = ?1 AND expires_at <= ?2")
                .bind(binding_id.to_string())
                .bind(fmt_time(now))
                .execute(&mut *conn)
                .await?;
            let inserted = sqlx::query(
                "INSERT INTO integration_nonces (binding_id, nonce, expires_at) VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
            )
            .bind(binding_id.to_string())
            .bind(nonce)
            .bind(fmt_time(nonce_expires_at))
            .execute(&mut *conn)
            .await?
            .rows_affected();
            if inserted == 0 {
                return Ok((O::NonceReplay, false));
            }
            let receipt: Option<(Vec<u8>, String)> = sqlx::query_as(
                "SELECT raw_body_sha256, run_id FROM integration_receipts WHERE workspace_id = ?1 AND binding_id = ?2 AND event_id = ?3",
            )
            .bind(&workspace_id)
            .bind(binding_id.to_string())
            .bind(event_id)
            .fetch_optional(&mut *conn)
            .await?;
            if let Some((hash, existing)) = receipt {
                let outcome = if hash == raw_body_sha256 {
                    O::Duplicate(parse_uuid(&existing)?)
                } else {
                    O::Conflict
                };
                return Ok((outcome, true));
            }
            let (queued,): (i64,) = sqlx::query_as(
                "SELECT COUNT(*) FROM integration_runs WHERE workspace_id = ?1 AND status = 'queued'",
            )
            .bind(&workspace_id)
            .fetch_one(&mut *conn)
            .await?;
            if usize::try_from(queued).unwrap_or(usize::MAX) >= max_pending {
                return Ok((O::QueueFull, false));
            }
            sqlx::query(
                "INSERT INTO integration_runs (run_id, workspace_id, binding_id, revision_id, event_body, status, created_at) VALUES (?1, ?2, ?3, ?4, ?5, 'queued', ?6)",
            )
            .bind(run_id.to_string())
            .bind(&workspace_id)
            .bind(binding_id.to_string())
            .bind(&revision_id)
            .bind(&body)
            .bind(fmt_time(now))
            .execute(&mut *conn)
            .await?;
            sqlx::query(
                "INSERT INTO integration_receipts (workspace_id, binding_id, event_id, raw_body_sha256, run_id) VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .bind(&workspace_id)
            .bind(binding_id.to_string())
            .bind(event_id)
            .bind(raw_body_sha256)
            .bind(run_id.to_string())
            .execute(&mut *conn)
            .await?;
            Ok((O::Queued(run_id), true))
        }
        .await;
        let finish = if matches!(result, Ok((_, true))) {
            "COMMIT"
        } else {
            "ROLLBACK"
        };
        if let Err(e) = sqlx::query(finish).execute(&mut *conn).await {
            conn.close_on_drop();
            return Err(e.into());
        }
        result.map(|(outcome, _)| outcome)
    }
    async fn claim_integration_run(
        &self,
        worker_id: &str,
        now: chrono::DateTime<chrono::Utc>,
        lease_until: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<IntegrationRunClaim>, StorageError> {
        // One conditional UPDATE is its own write transaction: select-and-claim cannot interleave.
        let row: Option<(String, String, String, String, String)> = sqlx::query_as(
            "UPDATE integration_runs
             SET status = 'running', worker_id = ?1, started_at = ?2, lease_until = ?3
             WHERE status = 'queued' AND run_id = (
                 SELECT run_id FROM integration_runs WHERE status = 'queued'
                 ORDER BY created_at, run_id LIMIT 1)
             RETURNING run_id, workspace_id, binding_id, revision_id, event_body",
        )
        .bind(worker_id)
        .bind(fmt_time(now))
        .bind(fmt_time(lease_until))
        .fetch_optional(&self.pool)
        .await?;
        let Some((run, workspace, binding, revision, body)) = row else {
            return Ok(None);
        };
        let (connector, source_kind, source_ref, flow_id): (String, String, String, String) =
            sqlx::query_as(
                "SELECT connector, source_kind, source_ref, flow_id FROM integration_bindings WHERE z8_binding_id = ?1 AND workspace_id = ?2",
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
            event_body: serde_json::from_str(&body)
                .map_err(|e| StorageError::Serialization(e.to_string()))?,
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
            "UPDATE integration_runs SET lease_until = ?4
             WHERE run_id = ?1 AND worker_id = ?2 AND status = 'running' AND lease_until > ?3",
        )
        .bind(run_id.to_string())
        .bind(worker_id)
        .bind(fmt_time(now))
        .bind(fmt_time(lease_until))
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
            "UPDATE integration_runs SET status = ?3, finished_at = ?4, error = ?5
             WHERE run_id = ?1 AND worker_id = ?2 AND status = 'running' AND lease_until > ?6",
        )
        .bind(run_id.to_string())
        .bind(worker_id)
        .bind(status.as_str())
        .bind(fmt_time(finished_at))
        .bind(error)
        .bind(fmt_time(now))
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
             SET status = 'indeterminate', finished_at = ?1, error = 'lease expired while running'
             WHERE status = 'running' AND (lease_until IS NULL OR lease_until <= ?1)",
        )
        .bind(fmt_time(now))
        .execute(&self.pool)
        .await?
        .rows_affected())
    }

    async fn enqueue_flow_job(&self, job: NewFlowJob) -> Result<(), StorageError> {
        let snapshot = serde_json::to_string(&job.snapshot)
            .map_err(|e| StorageError::Serialization(e.to_string()))?;
        let payload = job
            .trigger_payload
            .map(|value| serde_json::to_string(&value))
            .transpose()
            .map_err(|e| StorageError::Serialization(e.to_string()))?;
        let mut tx = self.pool.begin().await?;
        let owned: Option<(i64,)> =
            sqlx::query_as("SELECT 1 FROM flows WHERE id = ?1 AND workspace_id = ?2")
                .bind(job.flow_id.to_string())
                .bind(job.workspace_id.to_string())
                .fetch_optional(&mut *tx)
                .await?;
        if owned.is_none() {
            return Err(StorageError::FlowNotFound(job.flow_id));
        }
        sqlx::query("DELETE FROM hook_routes WHERE flow_id = ?1")
            .bind(job.flow_id.to_string())
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM flow_schedules WHERE workspace_id = ?1 AND flow_id = ?2")
            .bind(job.workspace_id.to_string())
            .bind(job.flow_id.to_string())
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE flow_deployments SET revision_id = NULL WHERE flow_id = ?1")
            .bind(job.flow_id.to_string())
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO flow_jobs (job_id, trace_id, workspace_id, flow_id, flow_snapshot, trigger_node_id, trigger_payload, scheduled_at, status) VALUES (?1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, 'queued')",
        )
        .bind(job.job_id.to_string())
        .bind(job.workspace_id.to_string())
        .bind(job.flow_id.to_string())
        .bind(snapshot)
        .bind(job.trigger_node_id)
        .bind(payload)
        .bind(job.scheduled_at.map(fmt_time))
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
            String,
            Option<String>,
            Option<String>,
            Option<Vec<u8>>,
            Option<Vec<u8>>,
            Option<String>,
        );
        let row: Option<Row> = sqlx::query_as(
            "UPDATE flow_jobs SET status = 'running', worker_id = ?1, started_at = ?2, lease_until = ?3
             WHERE status = 'queued' AND job_id = (
                 SELECT job_id FROM flow_jobs WHERE status = 'queued' ORDER BY created_at, job_id LIMIT 1)
             RETURNING job_id, trace_id, workspace_id, flow_id, flow_snapshot, trigger_node_id, trigger_payload, checkpoint_ciphertext, checkpoint_nonce, integration_run_id",
        )
        .bind(worker_id)
        .bind(fmt_time(now))
        .bind(fmt_time(lease_until))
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
                    snapshot: serde_json::from_str(&snapshot)
                        .map_err(|error| StorageError::Serialization(error.to_string()))?,
                    trigger_node_id: trigger,
                    trigger_payload: payload
                        .map(|value| serde_json::from_str(&value))
                        .transpose()
                        .map_err(|error| StorageError::Serialization(error.to_string()))?,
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
            "UPDATE flow_jobs SET lease_until = ?4 WHERE job_id = ?1 AND worker_id = ?2 AND status = 'running' AND lease_until > ?3",
        )
        .bind(job_id.to_string())
        .bind(worker_id)
        .bind(fmt_time(now))
        .bind(fmt_time(lease_until))
        .execute(&self.pool)
        .await?
        .rows_affected() == 1)
    }

    async fn flow_job_cancel_requested(
        &self,
        job_id: Uuid,
        worker_id: &str,
    ) -> Result<bool, StorageError> {
        Ok(sqlx::query_scalar::<_, i64>(
            "SELECT cancel_requested FROM flow_jobs WHERE job_id = ?1 AND worker_id = ?2 AND status = 'running'",
        )
        .bind(job_id.to_string())
        .bind(worker_id)
        .fetch_optional(&self.pool)
        .await?
        .unwrap_or(0) != 0)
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
            "UPDATE flow_jobs SET status = CASE WHEN cancel_requested THEN 'stopped' ELSE ?3 END, finished_at = ?4, error = CASE WHEN cancel_requested THEN 'flow execution stopped' ELSE ?5 END, checkpoint_ciphertext = NULL, checkpoint_nonce = NULL, next_poll_at = NULL, external_worker_id = NULL, external_lease_until = NULL WHERE job_id = ?1 AND worker_id = ?2 AND status = 'running' AND lease_until > ?6",
        )
        .bind(job_id.to_string())
        .bind(worker_id)
        .bind(status.as_str())
        .bind(fmt_time(finished_at))
        .bind(error)
        .bind(fmt_time(now))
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
            "UPDATE flow_jobs SET status = 'waiting_external', checkpoint_ciphertext = ?3, checkpoint_nonce = ?4, next_poll_at = ?5, worker_id = NULL, lease_until = NULL WHERE job_id = ?1 AND worker_id = ?2 AND status = 'running' AND cancel_requested = 0 AND lease_until > ?6",
        )
        .bind(job_id.to_string())
        .bind(worker_id)
        .bind(checkpoint.ciphertext)
        .bind(checkpoint.nonce)
        .bind(fmt_time(next_poll_at))
        .bind(fmt_time(now))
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
            String,
            Option<String>,
            Option<String>,
            Option<Vec<u8>>,
            Option<Vec<u8>>,
            Option<String>,
        );
        let row: Option<Row> = sqlx::query_as(
            "UPDATE flow_jobs SET external_worker_id = ?1, external_lease_until = ?3
             WHERE job_id = (
                 SELECT job_id FROM flow_jobs WHERE status = 'waiting_external' AND next_poll_at <= ?2
                   AND (external_lease_until IS NULL OR external_lease_until <= ?2)
                 ORDER BY next_poll_at, job_id LIMIT 1)
               AND status = 'waiting_external'
             RETURNING job_id, trace_id, workspace_id, flow_id, flow_snapshot, trigger_node_id, trigger_payload, checkpoint_ciphertext, checkpoint_nonce, integration_run_id",
        )
        .bind(worker_id)
        .bind(fmt_time(now))
        .bind(fmt_time(lease_until))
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
                    snapshot: serde_json::from_str(&snapshot)
                        .map_err(|error| StorageError::Serialization(error.to_string()))?,
                    trigger_node_id: trigger,
                    trigger_payload: payload
                        .map(|value| serde_json::from_str(&value))
                        .transpose()
                        .map_err(|error| StorageError::Serialization(error.to_string()))?,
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
            "UPDATE flow_jobs SET checkpoint_ciphertext = ?3, checkpoint_nonce = ?4, next_poll_at = ?5, external_worker_id = NULL, external_lease_until = NULL WHERE job_id = ?1 AND external_worker_id = ?2 AND status = 'waiting_external' AND external_lease_until > ?6",
        )
        .bind(job_id.to_string())
        .bind(worker_id)
        .bind(checkpoint.ciphertext)
        .bind(checkpoint.nonce)
        .bind(fmt_time(next_poll_at))
        .bind(fmt_time(now))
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
            "UPDATE flow_jobs SET status = 'queued', checkpoint_ciphertext = ?3, checkpoint_nonce = ?4, next_poll_at = NULL, external_worker_id = NULL, external_lease_until = NULL, error = NULL WHERE job_id = ?1 AND external_worker_id = ?2 AND status = 'waiting_external' AND cancel_requested = 0 AND external_lease_until > ?5",
        )
        .bind(job_id.to_string())
        .bind(worker_id)
        .bind(checkpoint.ciphertext)
        .bind(checkpoint.nonce)
        .bind(fmt_time(now))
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
            "UPDATE flow_jobs SET status = CASE WHEN cancel_requested THEN 'stopped' ELSE ?3 END, finished_at = ?4, error = CASE WHEN cancel_requested THEN 'flow execution stopped' ELSE ?5 END, checkpoint_ciphertext = NULL, checkpoint_nonce = NULL, next_poll_at = NULL, external_worker_id = NULL, external_lease_until = NULL WHERE job_id = ?1 AND external_worker_id = ?2 AND status = 'waiting_external' AND external_lease_until > ?6",
        )
        .bind(job_id.to_string())
        .bind(worker_id)
        .bind(status.as_str())
        .bind(fmt_time(finished_at))
        .bind(error)
        .bind(fmt_time(now))
        .execute(&self.pool)
        .await?
        .rows_affected() == 1)
    }

    async fn recover_expired_flow_jobs(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, StorageError> {
        Ok(sqlx::query(
            "UPDATE flow_jobs SET status = 'indeterminate', finished_at = ?1, error = 'lease expired while running' WHERE status = 'running' AND (lease_until IS NULL OR lease_until <= ?1)",
        )
        .bind(fmt_time(now))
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
        let flow_exists: Option<(i64,)> =
            sqlx::query_as("SELECT 1 FROM flows WHERE id = ?1 AND workspace_id = ?2")
                .bind(flow_id.to_string())
                .bind(workspace_id.to_string())
                .fetch_optional(&mut *tx)
                .await?;
        if flow_exists.is_none() {
            return Err(StorageError::FlowNotFound(flow_id));
        }
        let queued = sqlx::query(
            "UPDATE flow_jobs SET status = 'stopped', finished_at = ?3, error = 'stopped before execution' WHERE workspace_id = ?1 AND flow_id = ?2 AND status = 'queued'",
        )
        .bind(workspace_id.to_string())
        .bind(flow_id.to_string())
        .bind(fmt_time(finished_at))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let waiting = sqlx::query(
            "UPDATE flow_jobs SET status = 'stopped', finished_at = ?3, error = 'external wait stopped locally', checkpoint_ciphertext = NULL, checkpoint_nonce = NULL, next_poll_at = NULL, external_worker_id = NULL, external_lease_until = NULL WHERE workspace_id = ?1 AND flow_id = ?2 AND status = 'waiting_external'",
        )
        .bind(workspace_id.to_string())
        .bind(flow_id.to_string())
        .bind(fmt_time(finished_at))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let running = sqlx::query(
            "UPDATE flow_jobs SET cancel_requested = 1 WHERE workspace_id = ?1 AND flow_id = ?2 AND status = 'running'",
        )
        .bind(workspace_id.to_string())
        .bind(flow_id.to_string())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        sqlx::query("DELETE FROM flow_schedules WHERE workspace_id = ?1 AND flow_id = ?2")
            .bind(workspace_id.to_string())
            .bind(flow_id.to_string())
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM hook_routes WHERE flow_id = ?1")
            .bind(flow_id.to_string())
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE flow_deployments SET revision_id = NULL WHERE flow_id = ?1")
            .bind(flow_id.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(queued + waiting + running)
    }
    async fn flow_scheduler_now(&self) -> Result<chrono::DateTime<chrono::Utc>, StorageError> {
        let now: String = sqlx::query_scalar("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now')")
            .fetch_one(&self.pool)
            .await?;
        parse_time(&now)
    }

    async fn due_flow_schedules(
        &self,
        _now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<FlowSchedule>, StorageError> {
        type Row = (String, String, String, String, String, String, String);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT workspace_id, flow_id, trigger_node_id, trigger_type, flow_snapshot, config, next_fire_at FROM flow_schedules WHERE julianday(next_fire_at) <= julianday('now') ORDER BY next_fire_at LIMIT 100",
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
                        snapshot: serde_json::from_str(&snapshot)
                            .map_err(|e| StorageError::Serialization(e.to_string()))?,
                        config: serde_json::from_str(&config)
                            .map_err(|e| StorageError::Serialization(e.to_string()))?,
                        next_fire_at: parse_time(&next_fire_at)?,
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
            "UPDATE flow_schedules SET next_fire_at = ?1 WHERE workspace_id = ?2 AND flow_id = ?3 AND trigger_node_id = ?4 AND next_fire_at = ?5 AND julianday(next_fire_at) <= julianday('now')",
        )
        .bind(fmt_time(next_fire_at))
        .bind(schedule.workspace_id.to_string())
        .bind(schedule.flow_id.to_string())
        .bind(&schedule.trigger_node_id)
        .bind(fmt_time(schedule.next_fire_at))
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
        let advanced = sqlx::query(
            "UPDATE flow_schedules SET next_fire_at = ?1 WHERE workspace_id = ?2 AND flow_id = ?3 AND trigger_node_id = ?4 AND next_fire_at = ?5 AND julianday(next_fire_at) <= julianday('now')",
        )
        .bind(fmt_time(next_fire_at))
        .bind(schedule.workspace_id.to_string())
        .bind(schedule.flow_id.to_string())
        .bind(&schedule.trigger_node_id)
        .bind(fmt_time(expected_fire_at))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if advanced != 1 {
            tx.rollback().await?;
            return Ok(false);
        }
        let snapshot = serde_json::to_string(&job.snapshot)
            .map_err(|e| StorageError::Serialization(e.to_string()))?;
        let payload = job
            .trigger_payload
            .map(|value| serde_json::to_string(&value))
            .transpose()
            .map_err(|e| StorageError::Serialization(e.to_string()))?;
        sqlx::query(
            "INSERT INTO flow_jobs (job_id, trace_id, workspace_id, flow_id, flow_snapshot, trigger_node_id, trigger_payload, scheduled_at, status) VALUES (?1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, 'queued')",
        )
        .bind(job.job_id.to_string())
        .bind(job.workspace_id.to_string())
        .bind(job.flow_id.to_string())
        .bind(snapshot)
        .bind(job.trigger_node_id)
        .bind(payload)
        .bind(job.scheduled_at.map(fmt_time))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }
    async fn enqueue_flow_continuation(
        &self,
        continuation: NewFlowContinuation,
    ) -> Result<(), StorageError> {
        let snapshot = serde_json::to_string(&continuation.snapshot)
            .map_err(|error| StorageError::Serialization(error.to_string()))?;
        sqlx::query(
            "INSERT INTO flow_jobs (job_id, trace_id, workspace_id, flow_id, flow_snapshot, trigger_node_id, status, checkpoint_ciphertext, checkpoint_nonce, next_poll_at, integration_run_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'waiting_external', ?7, ?8, ?9, ?10)",
        )
        .bind(continuation.job_id.to_string())
        .bind(continuation.trace_id.to_string())
        .bind(continuation.workspace_id.to_string())
        .bind(continuation.flow_id.to_string())
        .bind(snapshot)
        .bind(continuation.trigger_node_id)
        .bind(continuation.checkpoint.ciphertext)
        .bind(continuation.checkpoint.nonce)
        .bind(fmt_time(continuation.next_poll_at))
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
        let snapshot = serde_json::to_string(&continuation.snapshot)
            .map_err(|error| StorageError::Serialization(error.to_string()))?;
        let mut tx = self.pool.begin().await?;
        let released = sqlx::query(
            "UPDATE integration_runs SET status = 'completed', finished_at = ?3, error = NULL WHERE run_id = ?1 AND worker_id = ?2 AND status = 'running' AND lease_until > ?4",
        )
        .bind(integration_run_id.to_string())
        .bind(worker_id)
        .bind(fmt_time(now))
        .bind(fmt_time(now))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if released != 1 {
            tx.rollback().await?;
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO flow_jobs (job_id, trace_id, workspace_id, flow_id, flow_snapshot, trigger_node_id, status, checkpoint_ciphertext, checkpoint_nonce, next_poll_at, integration_run_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'waiting_external', ?7, ?8, ?9, ?10)",
        )
        .bind(continuation.job_id.to_string())
        .bind(continuation.trace_id.to_string())
        .bind(continuation.workspace_id.to_string())
        .bind(continuation.flow_id.to_string())
        .bind(snapshot)
        .bind(continuation.trigger_node_id)
        .bind(continuation.checkpoint.ciphertext)
        .bind(continuation.checkpoint.nonce)
        .bind(fmt_time(continuation.next_poll_at))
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
        let owned: Option<(i64,)> =
            sqlx::query_as("SELECT 1 FROM flows WHERE id = ?1 AND workspace_id = ?2")
                .bind(run.flow_id.to_string())
                .bind(run.workspace_id.to_string())
                .fetch_optional(&mut *tx)
                .await?;
        if owned.is_none() {
            return Err(StorageError::FlowNotFound(run.flow_id));
        }
        let inserted = sqlx::query(
            "INSERT INTO flyte_runs (workspace_id, flow_id, trace_id, node_id, run_id, server_url, vault_key, org, project, domain, task_name, task_version, input_hash, status, poll_seconds, max_wait_at, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 'creating', ?14, ?15, ?16) ON CONFLICT DO NOTHING",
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
        .bind(i64::from(run.poll_seconds))
        .bind(fmt_time(run.max_wait_at))
        .bind(fmt_time(run.created_at))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if inserted == 1 {
            tx.commit().await?;
            return Ok(FlyteRunCreateOutcome::Created);
        }
        let existing: Option<SqliteFlyteRunRow> = sqlx::query_as(
            "SELECT workspace_id, flow_id, trace_id, node_id, run_id, server_url, vault_key, org, project, domain, task_name, task_version, input_hash, status, phase, output_uri, poll_seconds, max_wait_at, created_at FROM flyte_runs WHERE workspace_id = ?1 AND (run_id = ?2 OR (flow_id = ?3 AND trace_id = ?4 AND node_id = ?5)) LIMIT 1",
        )
        .bind(run.workspace_id.to_string())
        .bind(&run.run_id)
        .bind(run.flow_id.to_string())
        .bind(run.trace_id.to_string())
        .bind(run.node_id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        tx.rollback().await?;
        let Some(existing) = existing.map(SqliteFlyteRunRow::into_record).transpose()? else {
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
        let row: Option<SqliteFlyteRunRow> = sqlx::query_as(
            "SELECT workspace_id, flow_id, trace_id, node_id, run_id, server_url, vault_key, org, project, domain, task_name, task_version, input_hash, status, phase, output_uri, poll_seconds, max_wait_at, created_at FROM flyte_runs WHERE workspace_id = ?1 AND run_id = ?2",
        )
        .bind(workspace_id.to_string())
        .bind(run_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(SqliteFlyteRunRow::into_record).transpose()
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
            "UPDATE flyte_runs SET status = CASE WHEN status IN ('succeeded', 'failed', 'aborted', 'timed_out') THEN status ELSE ?5 END, phase = CASE WHEN status IN ('succeeded', 'failed', 'aborted', 'timed_out') THEN phase ELSE ?6 END, output_uri = COALESCE(?7, output_uri) WHERE workspace_id = ?1 AND flow_id = ?2 AND trace_id = ?3 AND node_id = ?4",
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
            "INSERT INTO resonate_promises (workspace_id, promise_id, server_url, vault_key, flow_id, parent_promise_id, function_name, target_group, request_hash, settlement_state, settlement_hash) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) ON CONFLICT (workspace_id, promise_id) DO NOTHING",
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
            "SELECT workspace_id, promise_id, server_url, vault_key, flow_id, parent_promise_id, function_name, target_group, request_hash, settlement_state, settlement_hash FROM resonate_promises WHERE workspace_id = ?1 AND promise_id = ?2",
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
            "UPDATE resonate_promises SET settlement_state = ?1, settlement_hash = ?2 WHERE workspace_id = ?3 AND promise_id = ?4 AND settlement_state IS NULL",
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
        let mut conn = self.pool.acquire().await?;
        sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
        let outcome: Result<bool, StorageError> = async {
            sqlx::query("DELETE FROM resonate_callback_nonces WHERE expires_at <= ?1")
                .bind(fmt_time(now))
                .execute(&mut *conn)
                .await?;
            let inserted = sqlx::query(
                "INSERT INTO resonate_callback_nonces (workspace_id, nonce, expires_at, created_at) VALUES (?1, ?2, ?3, ?4) ON CONFLICT (workspace_id, nonce) DO NOTHING",
            )
            .bind(workspace_id.to_string())
            .bind(nonce)
            .bind(fmt_time(expires_at))
            .bind(fmt_time(now))
            .execute(&mut *conn)
            .await?
            .rows_affected()
                == 1;
            sqlx::query("COMMIT").execute(&mut *conn).await?;
            Ok(inserted)
        }
        .await;
        if outcome.is_err() && sqlx::query("ROLLBACK").execute(&mut *conn).await.is_err() {
            conn.close_on_drop();
        }
        outcome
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
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let row: Option<Row> = sqlx::query_as(
            "SELECT binding_id, revision_id, status, started_at, finished_at, error
             FROM integration_runs WHERE workspace_id = ?1 AND run_id = ?2",
        )
        .bind(workspace_id.to_string())
        .bind(run_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.map(|(binding, revision, status, started, finished, error)| {
            Ok(IntegrationRunStatus {
                run_id,
                binding_id: parse_uuid(&binding)?,
                revision_id: parse_uuid(&revision)?,
                status: IntegrationRunState::parse(&status)?,
                started_at: started.as_deref().map(parse_time).transpose()?,
                finished_at: finished.as_deref().map(parse_time).transpose()?,
                error,
            })
        })
        .transpose()
    }
}

/// Fixed-width UTC timestamp so TEXT comparison orders chronologically.
fn fmt_time(t: chrono::DateTime<chrono::Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

fn parse_uuid(s: &str) -> Result<Uuid, StorageError> {
    Uuid::parse_str(s).map_err(|e| StorageError::Serialization(e.to_string()))
}

fn parse_flows(
    rows: Vec<(String, i64, Option<String>)>,
) -> Result<Vec<FlowWithRevision>, StorageError> {
    rows.into_iter()
        .map(|(data, revision, updated_by)| {
            Ok(FlowWithRevision {
                flow: serde_json::from_str(&data)
                    .map_err(|e| StorageError::Serialization(e.to_string()))?,
                revision,
                updated_by: updated_by.map(|value| parse_uuid(&value)).transpose()?,
            })
        })
        .collect()
}

fn parse_time(s: &str) -> Result<chrono::DateTime<chrono::Utc>, StorageError> {
    Ok(chrono::DateTime::parse_from_rfc3339(s)
        .map_err(|e| StorageError::Serialization(e.to_string()))?
        .with_timezone(&chrono::Utc))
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
#[async_trait::async_trait]
impl WorkspaceRepository for SqliteStorage {
    async fn create_workspace(
        &self,
        owner_id: Uuid,
        name: &str,
    ) -> Result<Workspace, StorageError> {
        let id = Uuid::now_v7();
        let now = chrono::Utc::now();
        let mut tx = self.pool.begin().await?;
        sqlx::query("INSERT INTO workspaces (id, name, created_at) VALUES (?1, ?2, ?3)")
            .bind(id.to_string())
            .bind(name)
            .bind(now.to_rfc3339())
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO workspace_members (workspace_id, user_id, role, created_at) VALUES (?1, ?2, 'owner', ?3)",
        )
        .bind(id.to_string())
        .bind(owner_id.to_string())
        .bind(now.to_rfc3339())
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
               WHERE m.user_id = ?1 ORDER BY w.created_at, w.id"#,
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
            "SELECT role FROM workspace_members WHERE workspace_id = ?1 AND user_id = ?2",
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
            "INSERT INTO workspace_members (workspace_id, user_id, role, created_at) VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(workspace_id.to_string())
        .bind(user_id.to_string())
        .bind(role.as_str())
        .bind(chrono::Utc::now().to_rfc3339())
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
        // One statement, so the owner count and the delete cannot interleave
        // with another removal.
        let result = sqlx::query(
            r#"DELETE FROM workspace_members WHERE workspace_id = ?1 AND user_id = ?2
               AND (role <> 'owner' OR (SELECT COUNT(*) FROM workspace_members
                    WHERE workspace_id = ?1 AND role = 'owner') > 1)"#,
        )
        .bind(workspace_id.to_string())
        .bind(user_id.to_string())
        .execute(&self.pool)
        .await?;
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
               WHERE m.workspace_id = ?1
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
            "INSERT INTO workspace_invites (id, workspace_id, token_hash, invited_email, role, created_by, max_uses, expires_at, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )
        .bind(invite.id.to_string())
        .bind(invite.workspace_id.to_string())
        .bind(&invite.token_hash)
        .bind(&invite.invited_email)
        .bind(invite.role.as_str())
        .bind(invite.created_by.to_string())
        .bind(invite.max_uses)
        .bind(invite.expires_at.to_rfc3339())
        .bind(now.to_rfc3339())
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
            String,
            Option<String>,
            String,
        );
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, invited_email, role, created_by, max_uses, uses_count, expires_at, revoked_at, created_at FROM workspace_invites WHERE workspace_id = ?1 ORDER BY created_at DESC, id DESC",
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
                    expires_at: parse_ts(&r.6)?,
                    revoked_at: r.7.as_deref().map(parse_ts).transpose()?,
                    created_at: parse_ts(&r.8)?,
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
            "UPDATE workspace_invites SET revoked_at = ?3 WHERE id = ?1 AND workspace_id = ?2 AND revoked_at IS NULL",
        )
        .bind(invite_id.to_string())
        .bind(workspace_id.to_string())
        .bind(now.to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    async fn get_invite_preview(
        &self,
        token_hash: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<InvitePreview>, StorageError> {
        let row: Option<(String, String, String, String, Option<String>)> = sqlx::query_as(
            r#"SELECT i.workspace_id, w.name, i.role, i.expires_at, i.invited_email
               FROM workspace_invites i JOIN workspaces w ON w.id = i.workspace_id
               WHERE i.token_hash = ?1 AND i.revoked_at IS NULL
                 AND (i.max_uses IS NULL OR i.uses_count < i.max_uses)"#,
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await?;
        let Some((workspace_id, workspace_name, role, expires_at, invited_email)) = row else {
            return Ok(None);
        };
        let expires_at = parse_ts(&expires_at)?;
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
        let mut conn = self.pool.acquire().await?;
        sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
        match sqlite_accept_invite(&mut conn, token_hash, user_id, user_email, now).await {
            Ok(accepted @ InviteAcceptOutcome::Accepted { .. }) => {
                if let Err(error) = sqlx::query("COMMIT").execute(&mut *conn).await {
                    conn.close_on_drop();
                    return Err(error.into());
                }
                Ok(accepted)
            }
            Ok(outcome) => {
                if let Err(error) = sqlx::query("ROLLBACK").execute(&mut *conn).await {
                    conn.close_on_drop();
                    return Err(error.into());
                }
                Ok(outcome)
            }
            Err(error) => {
                if sqlx::query("ROLLBACK").execute(&mut *conn).await.is_err() {
                    conn.close_on_drop();
                }
                Err(error)
            }
        }
    }

    async fn list_group_mappings(
        &self,
        workspace_id: Uuid,
    ) -> Result<Vec<WorkspaceGroupMapping>, StorageError> {
        let rows: Vec<(String, String, String, String)> = sqlx::query_as(
            "SELECT id, oidc_group, role, created_at FROM workspace_group_mappings WHERE workspace_id = ?1 ORDER BY created_at, id",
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
                    created_at: parse_ts(&created_at)?,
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
            "INSERT INTO workspace_group_mappings (id, workspace_id, oidc_group, role, created_by, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .bind(id.to_string())
        .bind(workspace_id.to_string())
        .bind(oidc_group)
        .bind(role.as_str())
        .bind(created_by.map(|u| u.to_string()))
        .bind(now.to_rfc3339())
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
            sqlx::query("DELETE FROM workspace_group_mappings WHERE id = ?1 AND workspace_id = ?2")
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
        let existing = sqlite_user_memberships(&mut tx, user_id).await?;
        let mappings = sqlite_mappings(&mut tx, None).await?;
        let changes = plan_group_memberships(&existing, &mappings, groups);
        sqlite_apply_changes(&mut tx, user_id, changes).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn reconcile_workspace_group_memberships(
        &self,
        workspace_id: Uuid,
    ) -> Result<(), StorageError> {
        let mut tx = self.pool.begin().await?;
        let mappings = sqlite_mappings(&mut tx, Some(workspace_id)).await?;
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
            "SELECT user_id FROM workspace_members WHERE workspace_id = ?1 AND source = 'oidc_group'",
        )
        .bind(workspace_id.to_string())
        .fetch_all(&mut *tx)
        .await?;
        for (user_id,) in group_members {
            groups_by_user.entry(parse_uuid(&user_id)?).or_default();
        }
        for (user_id, groups) in groups_by_user {
            let existing: Vec<_> = sqlite_user_memberships(&mut tx, user_id)
                .await?
                .into_iter()
                .filter(|(ws, _, _)| *ws == workspace_id)
                .collect();
            let changes = plan_group_memberships(&existing, &mappings, &groups);
            sqlite_apply_changes(&mut tx, user_id, changes).await?;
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
            "INSERT INTO workspace_openapi_specs (id, workspace_id, name, title, spec_version, spec, sha256, created_by, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )
        .bind(id.to_string())
        .bind(new_spec.workspace_id.to_string())
        .bind(&new_spec.name)
        .bind(&new_spec.title)
        .bind(&new_spec.spec_version)
        .bind(new_spec.spec.to_string())
        .bind(&new_spec.sha256)
        .bind(new_spec.created_by.map(|user_id| user_id.to_string()))
        .bind(created_at.to_rfc3339())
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
        let rows: Vec<(String, String, String, String, String)> = sqlx::query_as(
            "SELECT id, name, title, spec_version, created_at FROM workspace_openapi_specs WHERE workspace_id = ?1 ORDER BY created_at DESC, id DESC",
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
                    created_at: parse_ts(&created_at)?,
                })
            })
            .collect()
    }

    async fn get_openapi_spec(
        &self,
        workspace_id: Uuid,
        spec_id: Uuid,
    ) -> Result<Option<serde_json::Value>, StorageError> {
        let spec: Option<String> = sqlx::query_scalar(
            "SELECT spec FROM workspace_openapi_specs WHERE workspace_id = ?1 AND id = ?2",
        )
        .bind(workspace_id.to_string())
        .bind(spec_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        spec.map(|spec| {
            serde_json::from_str(&spec)
                .map_err(|error| StorageError::Serialization(error.to_string()))
        })
        .transpose()
    }

    async fn delete_openapi_spec(
        &self,
        workspace_id: Uuid,
        spec_id: Uuid,
    ) -> Result<bool, StorageError> {
        let result =
            sqlx::query("DELETE FROM workspace_openapi_specs WHERE workspace_id = ?1 AND id = ?2")
                .bind(workspace_id.to_string())
                .bind(spec_id.to_string())
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() == 1)
    }
}

async fn sqlite_accept_invite(
    conn: &mut sqlx::SqliteConnection,
    token_hash: &str,
    user_id: Uuid,
    user_email: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<InviteAcceptOutcome, StorageError> {
    let row: Option<(String, String, Option<String>, String, String, bool)> = sqlx::query_as(
        r#"SELECT id, workspace_id, invited_email, role, expires_at,
                  (revoked_at IS NULL AND (max_uses IS NULL OR uses_count < max_uses))
           FROM workspace_invites WHERE token_hash = ?1"#,
    )
    .bind(token_hash)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((id, workspace_id, invited_email, role, expires_at, usable)) = row else {
        return Ok(InviteAcceptOutcome::Invalid);
    };
    if !usable || parse_ts(&expires_at)? <= now {
        return Ok(InviteAcceptOutcome::Invalid);
    }
    if invited_email.is_some_and(|e| !e.eq_ignore_ascii_case(user_email)) {
        return Ok(InviteAcceptOutcome::EmailMismatch);
    }
    let role = WorkspaceRole::parse(&role)?;
    let inserted = sqlx::query(
        "INSERT INTO workspace_members (workspace_id, user_id, role, created_at, source) VALUES (?1, ?2, ?3, ?4, 'manual') ON CONFLICT DO NOTHING",
    )
    .bind(&workspace_id)
    .bind(user_id.to_string())
    .bind(role.as_str())
    .bind(now.to_rfc3339())
    .execute(&mut *conn)
    .await?;
    if inserted.rows_affected() == 0 {
        return Ok(InviteAcceptOutcome::AlreadyMember);
    }
    sqlx::query("UPDATE workspace_invites SET uses_count = uses_count + 1 WHERE id = ?1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(InviteAcceptOutcome::Accepted {
        workspace_id: parse_uuid(&workspace_id)?,
        role,
    })
}

fn parse_ts(s: &str) -> Result<chrono::DateTime<chrono::Utc>, StorageError> {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&chrono::Utc))
        .map_err(|e| StorageError::Serialization(e.to_string()))
}

async fn sqlite_user_memberships(
    tx: &mut sqlx::SqliteConnection,
    user_id: Uuid,
) -> Result<Vec<(Uuid, WorkspaceRole, MembershipSource)>, StorageError> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT workspace_id, role, source FROM workspace_members WHERE user_id = ?1",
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

async fn sqlite_mappings(
    tx: &mut sqlx::SqliteConnection,
    workspace_id: Option<Uuid>,
) -> Result<Vec<(Uuid, String, WorkspaceRole)>, StorageError> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT workspace_id, oidc_group, role FROM workspace_group_mappings WHERE ?1 IS NULL OR workspace_id = ?1",
    )
    .bind(workspace_id.map(|w| w.to_string()))
    .fetch_all(&mut *tx)
    .await?;
    rows.into_iter()
        .map(|(ws, group, role)| Ok((parse_uuid(&ws)?, group, WorkspaceRole::parse(&role)?)))
        .collect()
}

async fn sqlite_apply_changes(
    tx: &mut sqlx::SqliteConnection,
    user_id: Uuid,
    changes: Vec<GroupMembershipChange>,
) -> Result<(), StorageError> {
    for change in changes {
        match change {
            GroupMembershipChange::Insert(ws, role) => {
                sqlx::query(
                    "INSERT INTO workspace_members (workspace_id, user_id, role, created_at, source) VALUES (?1, ?2, ?3, ?4, 'oidc_group') ON CONFLICT DO NOTHING",
                )
                .bind(ws.to_string())
                .bind(user_id.to_string())
                .bind(role.as_str())
                .bind(chrono::Utc::now().to_rfc3339())
                .execute(&mut *tx)
                .await?;
            }
            GroupMembershipChange::SetRole(ws, role) => {
                sqlx::query(
                    "UPDATE workspace_members SET role = ?3 WHERE workspace_id = ?1 AND user_id = ?2 AND source = 'oidc_group'",
                )
                .bind(ws.to_string())
                .bind(user_id.to_string())
                .bind(role.as_str())
                .execute(&mut *tx)
                .await?;
            }
            GroupMembershipChange::Delete(ws) => {
                sqlx::query(
                    "DELETE FROM workspace_members WHERE workspace_id = ?1 AND user_id = ?2 AND source = 'oidc_group'",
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
impl ExecutionRepository for SqliteStorage {
    async fn record_start(
        &self,
        flow_id: Uuid,
        trace_id: Uuid,
        owner_id: Uuid,
    ) -> Result<Uuid, StorageError> {
        let id = Uuid::now_v7();
        let id_str = id.to_string();
        let flow_id_str = flow_id.to_string();
        let trace_id_str = trace_id.to_string();
        let owner_id_str = owner_id.to_string();
        let started_at = chrono::Utc::now().to_rfc3339();

        sqlx::query(
            r#"
            INSERT INTO executions
                (id, flow_id, trace_id, status, started_at, node_logs, owner_id, owner_heartbeat_at)
            VALUES (?1, ?2, ?3, 'running', ?4, '{}', ?5, ?4)
            "#,
        )
        .bind(&id_str)
        .bind(&flow_id_str)
        .bind(&trace_id_str)
        .bind(&started_at)
        .bind(&owner_id_str)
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
        let id_str = execution_id.to_string();
        let owner_id_str = owner_id.to_string();
        let completed_at = chrono::Utc::now().to_rfc3339();
        let dur = duration_ms as i64;

        sqlx::query(
            r#"
            UPDATE executions
            SET status = ?1, completed_at = ?2, duration_ms = ?3, error = ?4
            WHERE id = ?5 AND status = 'running' AND owner_id = ?6
            "#,
        )
        .bind(status)
        .bind(&completed_at)
        .bind(dur)
        .bind(error)
        .bind(&id_str)
        .bind(&owner_id_str)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    async fn heartbeat_running(&self, owner_id: Uuid) -> Result<u64, StorageError> {
        let now = chrono::Utc::now().to_rfc3339();
        let result = sqlx::query(
            "UPDATE executions SET owner_heartbeat_at = ?1 WHERE owner_id = ?2 AND status = 'running'",
        )
        .bind(now)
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
        let now = chrono::Utc::now().to_rfc3339();
        let result = sqlx::query(
            r#"
            UPDATE executions
            SET status = 'interrupted', completed_at = ?1, error = ?2
            WHERE status = 'running'
              AND owner_id IS NOT NULL
              AND (owner_heartbeat_at IS NULL OR julianday(owner_heartbeat_at) < julianday(?3))
            "#,
        )
        .bind(&now)
        .bind(reason)
        .bind(heartbeat_before.to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    async fn interrupt_running(
        &self,
        started_before: chrono::DateTime<chrono::Utc>,
        reason: &str,
    ) -> Result<u64, StorageError> {
        let now = chrono::Utc::now().to_rfc3339();
        // julianday() compares instants; the stored RFC 3339 strings don't
        // all have the same number of fractional digits.
        let result = sqlx::query(
            r#"
            UPDATE executions
            SET status = 'stopped', completed_at = ?1, error = ?2
            WHERE status = 'running' AND julianday(started_at) < julianday(?3)
            "#,
        )
        .bind(&now)
        .bind(reason)
        .bind(started_before.to_rfc3339())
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

type UserRow = (String, String, String, String, String, String, String);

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
        created_at: parse_time(&row.5)?,
        updated_at: parse_time(&row.6)?,
    })
}

/// Inserts a user, their personal workspace and owner membership.
/// `password_hash` is `None` for OIDC-only users.
async fn insert_user_with_workspace(
    tx: &mut sqlx::SqliteConnection,
    user: &UserRecord,
    password_hash: Option<&str>,
) -> Result<(), sqlx::Error> {
    let created_at = user.created_at.to_rfc3339();
    let workspace_id = personal_workspace_id(user.id).to_string();
    sqlx::query(
        r#"INSERT INTO users (id, email, username, password_hash, roles, created_at, updated_at)
           VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"#,
    )
    .bind(user.id.to_string())
    .bind(&user.email)
    .bind(&user.username)
    .bind(password_hash)
    .bind(user.roles.join(","))
    .bind(&created_at)
    .bind(user.updated_at.to_rfc3339())
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO workspaces (id, name, created_at) VALUES (?1, 'Personal', ?2)")
        .bind(&workspace_id)
        .bind(&created_at)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO workspace_members (workspace_id, user_id, role, created_at) VALUES (?1, ?2, 'owner', ?3)",
    )
    .bind(&workspace_id)
    .bind(user.id.to_string())
    .bind(&created_at)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

#[async_trait::async_trait]
impl UserRepository for SqliteStorage {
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
            "INSERT INTO oidc_identities (issuer, subject, user_id, created_at) VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(issuer)
        .bind(subject)
        .bind(user.id.to_string())
        .bind(now.to_rfc3339())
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
            "INSERT INTO oidc_identities (issuer, subject, user_id, created_at) VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(issuer)
        .bind(subject)
        .bind(user_id.to_string())
        .bind(chrono::Utc::now().to_rfc3339())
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
            "UPDATE oidc_identities SET groups_json = ?3, groups_updated_at = ?4 WHERE issuer = ?1 AND subject = ?2",
        )
        .bind(issuer)
        .bind(subject)
        .bind(json)
        .bind(at.to_rfc3339())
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
            "SELECT groups_json FROM oidc_identities WHERE issuer = ?1 AND subject = ?2",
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
             FROM oidc_identities i JOIN users u ON u.id = i.user_id WHERE i.issuer = ?1 AND i.subject = ?2",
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
        sqlx::query("DELETE FROM oidc_attempts WHERE expires_at <= ?1")
            .bind(chrono::Utc::now().to_rfc3339())
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO oidc_attempts (state_hash, nonce, pkce_verifier, link_user_id, return_to, expires_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .bind(state_hash)
        .bind(nonce)
        .bind(pkce_verifier)
        .bind(link_user_id.map(|id| id.to_string()))
        .bind(return_to)
        .bind(expires_at.to_rfc3339())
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
            "DELETE FROM oidc_attempts WHERE state_hash = ?1 AND expires_at > ?2 \
             RETURNING nonce, pkce_verifier, link_user_id, return_to",
        )
        .bind(state_hash)
        .bind(now.to_rfc3339())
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
            "SELECT {USER_COLUMNS} FROM users WHERE id = ?1"
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?
        .ok_or(StorageError::UserNotFound(id.to_string()))?;
        user_record(row)
    }

    async fn email_exists_case_insensitive(&self, email: &str) -> Result<bool, StorageError> {
        let exists: i64 =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE LOWER(email) = LOWER(?1))")
                .bind(email)
                .fetch_one(&self.pool)
                .await?;
        Ok(exists != 0)
    }

    async fn get_user_by_email(&self, email: &str) -> Result<UserRecord, StorageError> {
        let row: UserRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {USER_COLUMNS} FROM users WHERE email = ?1"
        )))
        .bind(email)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(StorageError::UserNotFound(email.to_string()))?;
        user_record(row)
    }

    async fn get_user_by_username(&self, username: &str) -> Result<UserRecord, StorageError> {
        let row: UserRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {USER_COLUMNS} FROM users WHERE username = ?1"
        )))
        .bind(username)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(StorageError::UserNotFound(username.to_string()))?;
        user_record(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// In-memory SQLite storage with a single shared connection so the
    /// database survives across queries.
    async fn memory_storage() -> SqliteStorage {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        crate::migration::run_sqlite_migrations(&pool)
            .await
            .expect("run migrations");
        SqliteStorage::from_pool(pool)
    }

    #[tokio::test]
    async fn group_mapping_reconciliation_matrix() {
        let storage = memory_storage().await;
        let owner = user(&storage, "owner").await;
        let ws = personal_workspace_id(owner);
        let sso = storage
            .create_oidc_user("https://idp", "s1", "sso@example.com")
            .await
            .unwrap()
            .id;
        let role = |u: Uuid| storage.get_workspace_role(ws, u);
        let eng = vec!["eng".to_owned()];

        // (a) a new mapping adds a viewer.
        storage
            .create_group_mapping(ws, "eng", WorkspaceRole::Viewer, Some(owner))
            .await
            .unwrap();
        storage
            .reconcile_user_group_memberships(sso, &eng)
            .await
            .unwrap();
        assert_eq!(role(sso).await.unwrap(), Some(WorkspaceRole::Viewer));
        // Duplicate group in the same workspace conflicts.
        assert!(matches!(
            storage
                .create_group_mapping(ws, "eng", WorkspaceRole::Editor, None)
                .await,
            Err(StorageError::Conflict(_))
        ));

        // (b) a higher mapping upgrades to editor.
        let ops = storage
            .create_group_mapping(ws, "ops", WorkspaceRole::Editor, None)
            .await
            .unwrap();
        let both = vec!["eng".to_owned(), "ops".to_owned()];
        storage
            .reconcile_user_group_memberships(sso, &both)
            .await
            .unwrap();
        assert_eq!(role(sso).await.unwrap(), Some(WorkspaceRole::Editor));

        // (c) a manual owner is untouched, (d) a manual viewer is not upgraded.
        storage
            .reconcile_user_group_memberships(owner, &both)
            .await
            .unwrap();
        assert_eq!(role(owner).await.unwrap(), Some(WorkspaceRole::Owner));
        let manual = user(&storage, "manual").await;
        storage
            .add_workspace_member(ws, manual, WorkspaceRole::Viewer)
            .await
            .unwrap();
        storage
            .reconcile_user_group_memberships(manual, &both)
            .await
            .unwrap();
        assert_eq!(role(manual).await.unwrap(), Some(WorkspaceRole::Viewer));

        // (e) groups gone: the group-sourced membership is deleted, manual stays.
        storage
            .reconcile_user_group_memberships(sso, &[])
            .await
            .unwrap();
        storage
            .reconcile_user_group_memberships(manual, &[])
            .await
            .unwrap();
        assert_eq!(role(sso).await.unwrap(), None);
        assert_eq!(role(manual).await.unwrap(), Some(WorkspaceRole::Viewer));

        // Workspace-wide reconcile uses last-seen groups and follows mapping deletes.
        storage
            .record_oidc_groups("https://idp", "s1", &both, chrono::Utc::now())
            .await
            .unwrap();
        storage
            .reconcile_workspace_group_memberships(ws)
            .await
            .unwrap();
        assert_eq!(role(sso).await.unwrap(), Some(WorkspaceRole::Editor));
        storage.delete_group_mapping(ws, ops.id).await.unwrap();
        storage
            .reconcile_workspace_group_memberships(ws)
            .await
            .unwrap();
        assert_eq!(role(sso).await.unwrap(), Some(WorkspaceRole::Viewer));
        assert!(matches!(
            storage.delete_group_mapping(ws, ops.id).await,
            Err(StorageError::UserNotFound(_))
        ));
    }

    #[tokio::test]
    async fn ping_reflects_pool_state() {
        let storage = memory_storage().await;
        assert!(storage.ping().await.is_ok());
        storage.pool.close().await;
        assert!(storage.ping().await.is_err());
    }

    /// Registers a local user (with personal workspace) and returns its id.
    async fn user(storage: &SqliteStorage, name: &str) -> Uuid {
        let id = Uuid::now_v7();
        storage
            .create_user(&UserRecord {
                id,
                email: format!("{name}@example.com"),
                username: name.to_string(),
                password_hash: "x".to_string(),
                roles: vec!["user".to_string()],
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            })
            .await
            .unwrap();
        id
    }

    /// Concurrent claims are exclusive; expired leases never replay work.
    #[tokio::test]
    async fn flow_jobs_have_single_claimant_and_expired_leases_are_indeterminate() {
        let storage = memory_storage().await;
        let (owner, flow_id) = user_with_flow(&storage, "flow-job-lease").await;
        let workspace_id = personal_workspace_id(owner);
        let snapshot = storage
            .get_flow_in_workspace(workspace_id, flow_id)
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

        let now = chrono::Utc::now();
        let (first, second) = tokio::join!(
            storage.claim_flow_job("worker-a", now, now + chrono::Duration::seconds(60)),
            storage.claim_flow_job("worker-b", now, now + chrono::Duration::seconds(60)),
        );
        assert_eq!(
            u8::from(first.as_ref().unwrap().is_some())
                + u8::from(second.as_ref().unwrap().is_some()),
            1
        );
        let (claim, worker_id) = match (first.unwrap(), second.unwrap()) {
            (Some(claim), None) => (claim, "worker-a"),
            (None, Some(claim)) => (claim, "worker-b"),
            _ => unreachable!("exactly one claimant must win"),
        };
        assert_eq!(claim.job_id, job_id);
        assert_eq!(claim.trace_id, job_id);
        assert!(storage
            .refresh_flow_job_lease(
                job_id,
                worker_id,
                now + chrono::Duration::seconds(1),
                now + chrono::Duration::seconds(120)
            )
            .await
            .unwrap());
        let expired = now + chrono::Duration::seconds(121);
        assert_eq!(storage.recover_expired_flow_jobs(expired).await.unwrap(), 1);
        assert!(storage
            .claim_flow_job("worker-c", expired, expired + chrono::Duration::seconds(60))
            .await
            .unwrap()
            .is_none());
        assert!(!storage
            .complete_flow_job(
                job_id,
                worker_id,
                FlowJobState::Completed,
                expired,
                None,
                expired
            )
            .await
            .unwrap());
        let status: String = sqlx::query_scalar("SELECT status FROM flow_jobs WHERE job_id = ?1")
            .bind(job_id.to_string())
            .fetch_one(&storage.pool)
            .await
            .unwrap();
        assert_eq!(status, "indeterminate");
    }

    #[tokio::test]
    async fn flow_jobs_dedupe_schedule_ticks_and_stop_queue_atomically() {
        let storage = memory_storage().await;
        let (owner, flow_id) = user_with_flow(&storage, "flow-job-schedule").await;
        let workspace_id = personal_workspace_id(owner);
        let snapshot = storage
            .get_flow_in_workspace(workspace_id, flow_id)
            .await
            .unwrap();
        let fire_at = chrono::Utc::now() - chrono::Duration::seconds(2);
        let schedule = FlowSchedule {
            workspace_id,
            flow_id,
            trigger_node_id: "timer-node".into(),
            trigger_type: "timer".into(),
            snapshot: snapshot.clone(),
            config: serde_json::json!({"interval": 5000, "unit": "ms"}),
            next_fire_at: fire_at,
        };
        storage
            .deploy_flow_with_schedules_in_workspace(
                workspace_id,
                flow_id,
                Some(owner),
                &snapshot,
                &[],
                std::slice::from_ref(&schedule),
            )
            .await
            .unwrap();
        let due = storage
            .due_flow_schedules(chrono::Utc::now())
            .await
            .unwrap();
        assert_eq!(due.len(), 1);

        let next = chrono::Utc::now() + chrono::Duration::seconds(5);
        let make_job = |job_id| NewFlowJob {
            job_id,
            workspace_id,
            flow_id,
            snapshot: snapshot.clone(),
            trigger_node_id: Some("timer-node".into()),
            trigger_payload: Some(serde_json::json!({"trigger":"timer"})),
            scheduled_at: Some(fire_at),
        };
        let (first, second) = tokio::join!(
            storage.enqueue_scheduled_flow_job(&due[0], fire_at, next, make_job(Uuid::now_v7())),
            storage.enqueue_scheduled_flow_job(&due[0], fire_at, next, make_job(Uuid::now_v7())),
        );
        assert_eq!(u8::from(first.unwrap()) + u8::from(second.unwrap()), 1);
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM flow_jobs WHERE flow_id = ?1 AND scheduled_at IS NOT NULL",
        )
        .bind(flow_id.to_string())
        .fetch_one(&storage.pool)
        .await
        .unwrap();
        assert_eq!(count, 1);

        let claim = storage
            .claim_flow_job(
                "worker",
                chrono::Utc::now(),
                chrono::Utc::now() + chrono::Duration::seconds(60),
            )
            .await
            .unwrap()
            .unwrap();
        let waiting_id = Uuid::now_v7();
        storage
            .enqueue_flow_job(NewFlowJob {
                job_id: waiting_id,
                workspace_id,
                flow_id,
                snapshot: snapshot.clone(),
                trigger_node_id: None,
                trigger_payload: None,
                scheduled_at: None,
            })
            .await
            .unwrap();
        let now = chrono::Utc::now();
        let waiting_claim = storage
            .claim_flow_job("wait-worker", now, now + chrono::Duration::seconds(60))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(waiting_claim.job_id, waiting_id);
        assert!(storage
            .suspend_flow_job(
                waiting_id,
                "wait-worker",
                EncryptedFlowCheckpoint {
                    ciphertext: vec![1],
                    nonce: vec![2],
                },
                now + chrono::Duration::seconds(5),
                now,
            )
            .await
            .unwrap());

        let manual_id = Uuid::now_v7();
        storage
            .enqueue_flow_job(NewFlowJob {
                job_id: manual_id,
                workspace_id,
                flow_id,
                snapshot,
                trigger_node_id: None,
                trigger_payload: None,
                scheduled_at: None,
            })
            .await
            .unwrap();
        let schedule_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM flow_schedules WHERE flow_id = ?1")
                .bind(flow_id.to_string())
                .fetch_one(storage.pool())
                .await
                .unwrap();
        assert_eq!(schedule_count, 0);
        assert!(storage
            .get_deployment_in_workspace(workspace_id, flow_id)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            storage
                .stop_flow_jobs_in_workspace(workspace_id, flow_id, chrono::Utc::now())
                .await
                .unwrap(),
            3
        );
        assert!(storage
            .flow_job_cancel_requested(claim.job_id, "worker")
            .await
            .unwrap());
        assert!(storage
            .complete_flow_job(
                claim.job_id,
                "worker",
                FlowJobState::Completed,
                chrono::Utc::now(),
                None,
                chrono::Utc::now(),
            )
            .await
            .unwrap());
        let running_status: String =
            sqlx::query_scalar("SELECT status FROM flow_jobs WHERE job_id = ?1")
                .bind(claim.job_id.to_string())
                .fetch_one(storage.pool())
                .await
                .unwrap();
        assert_eq!(running_status, "stopped");
        let status: String = sqlx::query_scalar("SELECT status FROM flow_jobs WHERE job_id = ?1")
            .bind(manual_id.to_string())
            .fetch_one(&storage.pool)
            .await
            .unwrap();
        assert_eq!(status, "stopped");
        let (status, checkpoint): (String, Option<Vec<u8>>) =
            sqlx::query_as("SELECT status, checkpoint_ciphertext FROM flow_jobs WHERE job_id = ?1")
                .bind(waiting_id.to_string())
                .fetch_one(storage.pool())
                .await
                .unwrap();
        assert_eq!(status, "stopped");
        assert!(checkpoint.is_none());
        assert!(storage
            .due_flow_schedules(chrono::Utc::now())
            .await
            .unwrap()
            .is_empty());
        assert!(storage
            .get_deployment_in_workspace(workspace_id, flow_id)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn flyte_run_registry_is_idempotent_workspace_scoped_and_terminal() {
        let storage = memory_storage().await;
        let (owner, flow_id) = user_with_flow(&storage, "flyte-registry").await;
        let workspace_id = personal_workspace_id(owner);
        let other_workspace_id = personal_workspace_id(user(&storage, "other-flyte").await);
        let trace_id = Uuid::now_v7();
        let node_id = Uuid::now_v7();
        let run_id = format!("flyte-{}", Uuid::now_v7());
        let now = chrono::Utc::now();
        let run = NewFlyteRun {
            workspace_id,
            flow_id,
            trace_id,
            node_id,
            run_id: run_id.clone(),
            server_url: "https://flyte.example.test".into(),
            vault_key: "flyte-token".into(),
            org: "acme".into(),
            project: "analytics".into(),
            domain: "development".into(),
            task_name: "summarize".into(),
            task_version: "v3".into(),
            input_hash: "input-hash".into(),
            poll_seconds: 5,
            max_wait_at: now + chrono::Duration::hours(24),
            created_at: now,
        };
        assert_eq!(
            storage.begin_flyte_run(run.clone()).await.unwrap(),
            FlyteRunCreateOutcome::Created
        );
        assert!(matches!(
            storage.begin_flyte_run(run.clone()).await.unwrap(),
            FlyteRunCreateOutcome::Existing(_)
        ));
        let mut changed = run;
        changed.input_hash = "different-input".into();
        assert_eq!(
            storage.begin_flyte_run(changed).await.unwrap(),
            FlyteRunCreateOutcome::Conflict
        );
        assert!(storage
            .flyte_run_in_workspace(other_workspace_id, &run_id)
            .await
            .unwrap()
            .is_none());
        assert!(storage
            .update_flyte_run(FlyteRunUpdate {
                workspace_id,
                flow_id,
                trace_id,
                node_id,
                status: FlyteRunState::Succeeded,
                phase: "ACTION_PHASE_SUCCEEDED",
                output_uri: Some("s3://result"),
            })
            .await
            .unwrap());
        assert!(storage
            .update_flyte_run(FlyteRunUpdate {
                workspace_id,
                flow_id,
                trace_id,
                node_id,
                status: FlyteRunState::Running,
                phase: "ACTION_PHASE_RUNNING",
                output_uri: None,
            })
            .await
            .unwrap());
        let record = storage
            .flyte_run_in_workspace(workspace_id, &run_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.status, FlyteRunState::Succeeded);
        assert_eq!(record.phase.as_deref(), Some("ACTION_PHASE_SUCCEEDED"));
        assert_eq!(record.output_uri.as_deref(), Some("s3://result"));
    }

    #[tokio::test]
    async fn flow_schedule_skip_missed_occurrence_does_not_queue_work() {
        let storage = memory_storage().await;
        let (owner, flow_id) = user_with_flow(&storage, "flow-job-missed").await;
        let workspace_id = personal_workspace_id(owner);
        let snapshot = storage
            .get_flow_in_workspace(workspace_id, flow_id)
            .await
            .unwrap();
        let schedule = FlowSchedule {
            workspace_id,
            flow_id,
            trigger_node_id: "timer-node".into(),
            trigger_type: "timer".into(),
            snapshot: snapshot.clone(),
            config: serde_json::json!({"interval": 5000, "unit": "ms"}),
            next_fire_at: chrono::Utc::now() - chrono::Duration::seconds(2),
        };
        storage
            .deploy_flow_with_schedules_in_workspace(
                workspace_id,
                flow_id,
                Some(owner),
                &snapshot,
                &[],
                std::slice::from_ref(&schedule),
            )
            .await
            .unwrap();
        let due = storage
            .due_flow_schedules(chrono::Utc::now())
            .await
            .unwrap();
        assert_eq!(due.len(), 1);
        assert!(storage
            .skip_missed_flow_schedule(&due[0], chrono::Utc::now() + chrono::Duration::seconds(5),)
            .await
            .unwrap());
        assert!(storage
            .due_flow_schedules(chrono::Utc::now())
            .await
            .unwrap()
            .is_empty());
        let jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM flow_jobs WHERE flow_id = ?1")
            .bind(flow_id.to_string())
            .fetch_one(storage.pool())
            .await
            .unwrap();
        assert_eq!(jobs, 0);
    }
    async fn user_with_flow(storage: &SqliteStorage, name: &str) -> (Uuid, Uuid) {
        let owner = user(storage, name).await;
        let flow = Flow::new(name);
        storage
            .save_flow_in_workspace(personal_workspace_id(owner), &flow, Some(owner))
            .await
            .unwrap();
        (owner, flow.id)
    }
    #[tokio::test]
    async fn flow_revisions_compare_and_swap_and_track_the_last_editor() {
        let storage = memory_storage().await;
        let owner = user(&storage, "revision-owner").await;
        let editor = user(&storage, "revision-editor").await;
        let workspace_id = personal_workspace_id(owner);
        storage
            .add_workspace_member(workspace_id, editor, WorkspaceRole::Editor)
            .await
            .unwrap();
        let flow = Flow::new("revision");
        storage
            .save_flow_in_workspace(workspace_id, &flow, Some(owner))
            .await
            .unwrap();

        let initial = storage
            .get_flow_with_revision_in_workspace(workspace_id, flow.id)
            .await
            .unwrap();
        assert_eq!(initial.revision, 1);
        assert_eq!(initial.updated_by, Some(owner));
        let mut owner_edit = initial.flow.clone();
        owner_edit.name = "owner edit".to_string();
        owner_edit.updated_at = chrono::Utc::now();
        let mut editor_edit = initial.flow;
        editor_edit.name = "editor edit".to_string();
        editor_edit.updated_at = chrono::Utc::now();

        let (owner_result, editor_result) = tokio::join!(
            storage.update_flow_in_workspace(workspace_id, &owner_edit, 1, owner),
            storage.update_flow_in_workspace(workspace_id, &editor_edit, 1, editor),
        );
        match (owner_result, editor_result) {
            (Ok(2), Err(StorageError::Conflict(_))) | (Err(StorageError::Conflict(_)), Ok(2)) => {}
            (owner, editor) => panic!("unexpected CAS results: {owner:?}, {editor:?}"),
        }

        let (revision, updated_by) = storage
            .get_flow_revision_in_workspace(workspace_id, flow.id)
            .await
            .unwrap();
        assert_eq!(revision, 2);
        let last_editor = updated_by.unwrap();
        assert!(last_editor == owner || last_editor == editor);

        let mut saved = storage
            .get_flow_in_workspace(workspace_id, flow.id)
            .await
            .unwrap();
        saved.description = "upsert increments too".to_string();
        storage
            .save_flow_in_workspace(workspace_id, &saved, Some(owner))
            .await
            .unwrap();
        assert_eq!(
            storage
                .get_flow_revision_in_workspace(workspace_id, flow.id)
                .await
                .unwrap(),
            (3, Some(last_editor))
        );
        assert!(matches!(
            storage
                .update_flow_in_workspace(personal_workspace_id(editor), &saved, 3, editor)
                .await,
            Err(StorageError::FlowNotFound(_))
        ));
    }

    fn route(method: &str, path: &str, node_id: &str) -> HookRoute {
        HookRoute {
            method: method.to_string(),
            path: path.to_string(),
            node_id: node_id.to_string(),
            node_type: "http-in".to_string(),
        }
    }

    fn matched(
        workspace_id: Uuid,
        user_id: Option<Uuid>,
        node_id: &str,
    ) -> Option<WorkspaceHookMatch> {
        Some(WorkspaceHookMatch {
            workspace_id,
            user_id,
            node_id: node_id.to_string(),
        })
    }

    #[tokio::test]
    async fn test_hook_route_matches_method_and_path_and_binds_node() {
        let storage = memory_storage().await;
        let (owner, flow) = user_with_flow(&storage, "matcher").await;
        let workspace_id = personal_workspace_id(owner);
        let snapshot = Flow::new("deployed");

        storage
            .deploy_flow_in_workspace(
                workspace_id,
                flow,
                Some(owner),
                &snapshot,
                &[route("POST", "/branch", "n1"), route("GET", "/", "n2")],
            )
            .await
            .unwrap();

        // Exact matches resolve to the owner AND the trigger that declared them.
        assert_eq!(
            storage
                .find_hook_route_scoped(flow, "POST", "/branch")
                .await
                .unwrap(),
            matched(workspace_id, Some(owner), "n1")
        );
        assert_eq!(
            storage
                .find_hook_route_scoped(flow, "GET", "/")
                .await
                .unwrap(),
            matched(workspace_id, Some(owner), "n2")
        );

        // Wrong method, wrong path, and unknown flow are all rejected.
        assert_eq!(
            storage
                .find_hook_route_scoped(flow, "GET", "/branch")
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            storage
                .find_hook_route_scoped(flow, "POST", "/other")
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            storage
                .find_hook_route_scoped(Uuid::now_v7(), "POST", "/branch")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn test_redeploy_replaces_routes_and_snapshot() {
        let storage = memory_storage().await;
        let (owner, flow) = user_with_flow(&storage, "redeployer").await;
        let workspace_id = personal_workspace_id(owner);

        storage
            .deploy_flow_in_workspace(
                workspace_id,
                flow,
                Some(owner),
                &Flow::new("v1"),
                &[route("POST", "/branch", "n1")],
            )
            .await
            .unwrap();
        // Re-deploy with a different route set: the old route must disappear
        // and the snapshot must be the new version.
        storage
            .deploy_flow_in_workspace(
                workspace_id,
                flow,
                Some(owner),
                &Flow::new("v2"),
                &[route("POST", "/", "n9")],
            )
            .await
            .unwrap();

        assert_eq!(
            storage
                .find_hook_route_scoped(flow, "POST", "/branch")
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            storage
                .find_hook_route_scoped(flow, "POST", "/")
                .await
                .unwrap(),
            matched(workspace_id, Some(owner), "n9")
        );
        assert_eq!(
            storage
                .get_deployment_in_workspace(workspace_id, flow)
                .await
                .unwrap()
                .map(|f| f.name),
            Some("v2".to_string())
        );
    }

    #[tokio::test]
    async fn test_undeploy_removes_routes_and_snapshot() {
        let storage = memory_storage().await;
        let (owner, flow) = user_with_flow(&storage, "undeployer").await;
        let workspace_id = personal_workspace_id(owner);

        storage
            .deploy_flow_in_workspace(
                workspace_id,
                flow,
                Some(owner),
                &Flow::new("v1"),
                &[route("POST", "/", "n1")],
            )
            .await
            .unwrap();
        storage
            .undeploy_flow_in_workspace(workspace_id, flow)
            .await
            .unwrap();

        assert_eq!(
            storage
                .find_hook_route_scoped(flow, "POST", "/")
                .await
                .unwrap(),
            None
        );
        assert!(storage
            .get_deployment_in_workspace(workspace_id, flow)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn test_deployment_snapshot_is_independent_of_later_edits() {
        let storage = memory_storage().await;
        let owner = Uuid::now_v7();
        // flows.user_id references users(id), so the owner must exist.
        storage
            .create_user(&UserRecord {
                id: owner,
                email: "owner@example.com".to_string(),
                username: "owner".to_string(),
                password_hash: "x".to_string(),
                roles: vec!["user".to_string()],
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            })
            .await
            .unwrap();
        let mut flow = Flow::new("original");
        let workspace_id = personal_workspace_id(owner);
        storage
            .save_flow_in_workspace(workspace_id, &flow, Some(owner))
            .await
            .unwrap();

        storage
            .deploy_flow_in_workspace(
                workspace_id,
                flow.id,
                Some(owner),
                &flow,
                &[route("POST", "/", "n1")],
            )
            .await
            .unwrap();

        // Editing the live flow after deploy must not alter the snapshot (A-05).
        flow.name = "edited".to_string();
        storage
            .save_flow_in_workspace(workspace_id, &flow, Some(owner))
            .await
            .unwrap();

        assert_eq!(
            storage
                .get_deployment_in_workspace(workspace_id, flow.id)
                .await
                .unwrap()
                .map(|f| f.name),
            Some("original".to_string())
        );
    }

    #[tokio::test]
    async fn test_terminal_states_stick_and_stale_runs_are_closed() {
        let storage = memory_storage().await;
        let owner = Uuid::now_v7();
        storage
            .create_user(&UserRecord {
                id: owner,
                email: "runs@example.com".to_string(),
                username: "runs".to_string(),
                password_hash: "x".to_string(),
                roles: vec!["user".to_string()],
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            })
            .await
            .unwrap();
        let flow = Flow::new("runs");
        let workspace_id = personal_workspace_id(owner);
        storage
            .save_flow_in_workspace(workspace_id, &flow, Some(owner))
            .await
            .unwrap();
        let status = |id: Uuid| {
            let storage = &storage;
            async move {
                storage
                    .get_history_in_workspace(workspace_id, flow.id, 10)
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|e| e.id == id)
                    .map(|e| (e.status, e.error))
                    .unwrap()
            }
        };

        let owner_id = Uuid::now_v7();
        // A terminal state is not overwritten by a later event.
        let stopped = storage
            .record_start(flow.id, Uuid::now_v7(), owner_id)
            .await
            .unwrap();
        storage
            .record_completion(stopped, owner_id, "stopped", 5, None)
            .await
            .unwrap();
        storage
            .record_completion(stopped, owner_id, "completed", 9, None)
            .await
            .unwrap();
        assert_eq!(status(stopped).await.0, "stopped");

        // Startup reconciliation closes only runs started before the cutoff.
        let stale = storage
            .record_start(flow.id, Uuid::now_v7(), owner_id)
            .await
            .unwrap();
        assert_eq!(
            storage
                .interrupt_running(chrono::Utc::now() - chrono::Duration::hours(1), "x")
                .await
                .unwrap(),
            0,
            "nothing started an hour ago"
        );
        let closed = storage
            .interrupt_running(
                chrono::Utc::now() + chrono::Duration::seconds(1),
                "interrupted",
            )
            .await
            .unwrap();
        assert_eq!(
            closed, 1,
            "only the running one; the stopped one is untouched"
        );
        assert_eq!(
            status(stale).await,
            ("stopped".to_string(), Some("interrupted".to_string()))
        );

        let expired_owner = Uuid::now_v7();
        let live_owner = Uuid::now_v7();
        let expired = storage
            .record_start(flow.id, Uuid::now_v7(), expired_owner)
            .await
            .unwrap();
        let live = storage
            .record_start(flow.id, Uuid::now_v7(), live_owner)
            .await
            .unwrap();
        sqlx::query("UPDATE executions SET owner_heartbeat_at = ?1 WHERE id = ?2")
            .bind((chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339())
            .bind(expired.to_string())
            .execute(&storage.pool)
            .await
            .unwrap();
        assert_eq!(storage.heartbeat_running(live_owner).await.unwrap(), 1);
        assert_eq!(
            storage
                .interrupt_stale_running(
                    chrono::Utc::now() - chrono::Duration::seconds(15),
                    "owner expired",
                )
                .await
                .unwrap(),
            1
        );
        let legacy = storage
            .record_start(flow.id, Uuid::now_v7(), Uuid::now_v7())
            .await
            .unwrap();
        sqlx::query(
            "UPDATE executions SET owner_id = NULL, owner_heartbeat_at = NULL WHERE id = ?1",
        )
        .bind(legacy.to_string())
        .execute(&storage.pool)
        .await
        .unwrap();
        assert_eq!(
            storage
                .interrupt_stale_running(
                    chrono::Utc::now() - chrono::Duration::seconds(15),
                    "owner expired",
                )
                .await
                .unwrap(),
            0,
            "ownerless legacy runs are preserved during rolling upgrades"
        );
        assert_eq!(status(legacy).await.0, "running");
        assert_eq!(status(expired).await.0, "interrupted");
        assert_eq!(status(live).await.0, "running");
    }

    // ---- V6: workspaces -------------------------------------------------

    use crate::migration::{
        quarantine_workspace_id, SQLITE_MIGRATION_V1, SQLITE_MIGRATION_V2, SQLITE_MIGRATION_V3,
        SQLITE_MIGRATION_V4, SQLITE_MIGRATION_V5,
    };
    use crate::repository::{
        personal_workspace_id, InviteAcceptOutcome, NewInvite, WorkspaceRepository, WorkspaceRole,
    };
    use sqlx::sqlite::SqliteConnectOptions;
    use sqlx::SqlitePool;
    use std::str::FromStr;

    /// An in-memory database at schema V5 (what a pre-workspace install has),
    /// with foreign keys off so legacy rows with dangling owners can be
    /// inserted.
    async fn legacy_pool(foreign_keys: bool) -> SqlitePool {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")
            .unwrap()
            .foreign_keys(foreign_keys);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        for sql in [
            SQLITE_MIGRATION_V1,
            SQLITE_MIGRATION_V2,
            SQLITE_MIGRATION_V3,
            SQLITE_MIGRATION_V4,
            SQLITE_MIGRATION_V5,
        ] {
            sqlx::raw_sql(sql).execute(&pool).await.unwrap();
        }
        for v in 1..=5 {
            sqlx::query("INSERT INTO schema_migrations (version, applied_at) VALUES (?1, 'x')")
                .bind(v)
                .execute(&pool)
                .await
                .unwrap();
        }
        pool
    }

    async fn scalar(pool: &SqlitePool, sql: &str) -> String {
        use sqlx::Row;
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .fetch_one(pool)
            .await
            .unwrap();
        row.try_get::<Option<String>, _>(0)
            .or_else(|_| {
                row.try_get::<Option<i64>, _>(0)
                    .map(|v| v.map(|n| n.to_string()))
            })
            .unwrap()
            .unwrap_or_else(|| "<null>".to_string())
    }

    #[tokio::test]
    async fn migration_v6_backfill_assigns_workspaces_and_preserves_data() {
        let pool = legacy_pool(false).await;
        let (u1, u2) = (Uuid::now_v7().to_string(), Uuid::now_v7().to_string());
        let (f1, f2, f3, f4) = (
            Uuid::now_v7().to_string(),
            Uuid::now_v7().to_string(),
            Uuid::now_v7().to_string(),
            Uuid::now_v7().to_string(),
        );
        let missing_flow = Uuid::now_v7().to_string();
        let ghost = "ghost-owner";

        for (id, name) in [(&u1, "alice"), (&u2, "bob")] {
            sqlx::query(
                "INSERT INTO users (id, email, username, password_hash, roles, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 'user', 't', 't')",
            )
            .bind(id)
            .bind(format!("{name}@example.com"))
            .bind(name)
            .bind(format!("hash-{name}"))
            .execute(&pool)
            .await
            .unwrap();
        }
        for (id, owner) in [
            (&f1, Some(u1.as_str())),
            (&f2, Some(u2.as_str())),
            (&f3, None),
            (&f4, Some(ghost)),
        ] {
            sqlx::query(
                "INSERT INTO flows (id, name, data, created_at, updated_at, user_id)
                 VALUES (?1, 'n', ?2, 't', 't', ?3)",
            )
            .bind(id)
            .bind(format!(r#"{{"marker":"{id}"}}"#))
            .bind(owner)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO executions (id, flow_id, trace_id, status, started_at, node_logs)
             VALUES ('e1', ?1, 'tr', 'completed', 't', '{\"a\":1}')",
        )
        .bind(&f1)
        .execute(&pool)
        .await
        .unwrap();
        for (owner, bytes) in [(u1.as_str(), 1u8), (u2.as_str(), 2), (ghost, 3)] {
            sqlx::query(
                "INSERT INTO credentials (user_id, key, encrypted_value, nonce, created_at, updated_at)
                 VALUES (?1, 'k', ?2, ?3, 't', 't')",
            )
            .bind(owner)
            .bind(vec![bytes, 0xff, 0x00, bytes])
            .bind(vec![bytes; 12])
            .execute(&pool)
            .await
            .unwrap();
        }
        for (id, owner) in [("c1", u1.as_str()), ("c2", "ghost-conn")] {
            sqlx::query(
                "INSERT INTO connections (id, user_id, name, conn_type, encrypted_data, nonce, created_at, updated_at)
                 VALUES (?1, ?2, 'db', 'pg', ?3, ?4, 't', 't')",
            )
            .bind(id)
            .bind(owner)
            .bind(vec![9u8, 8, 7])
            .bind(vec![5u8; 12])
            .execute(&pool)
            .await
            .unwrap();
        }
        // (flow, route owner, method, path)
        for (flow, owner, method) in [
            (&f1, &u1, "POST"),                // consistent: survives
            (&f2, &u1, "POST"),                // route owner != flow owner
            (&f2, &u2, "GET"),                 // deployment owner != flow owner
            (&f3, &u1, "POST"),                // ownerless flow
            (&f4, &ghost.to_string(), "POST"), // dangling owner
            (&missing_flow, &u1, "POST"),      // no parent flow
        ] {
            sqlx::query(
                "INSERT INTO hook_routes (flow_id, user_id, method, path, node_id, node_type, created_at)
                 VALUES (?1, ?2, ?3, '/', 'n1', 'webhook-trigger', 't')",
            )
            .bind(flow)
            .bind(owner)
            .bind(method)
            .execute(&pool)
            .await
            .unwrap();
        }
        for (flow, owner) in [
            (&f1, u1.as_str()),
            (&f2, u1.as_str()),
            (&f3, u1.as_str()),
            (&f4, ghost),
            (&missing_flow, u2.as_str()),
        ] {
            sqlx::query(
                "INSERT INTO flow_deployments (flow_id, user_id, snapshot, deployed_at)
                 VALUES (?1, ?2, ?3, 't')",
            )
            .bind(flow)
            .bind(owner)
            .bind(format!(r#"{{"snapshot":"{flow}"}}"#))
            .execute(&pool)
            .await
            .unwrap();
        }
        let flows_before = scalar(
            &pool,
            "SELECT group_concat(data, '|') FROM (SELECT data FROM flows ORDER BY id)",
        )
        .await;
        let deployments_before = scalar(&pool, "SELECT group_concat(snapshot, '|') FROM (SELECT snapshot FROM flow_deployments ORDER BY flow_id)").await;

        crate::migration::run_sqlite_migrations(&pool)
            .await
            .unwrap();

        let ws = |table: &'static str, key: &'static str, id: String| {
            let pool = pool.clone();
            async move {
                scalar(
                    &pool,
                    &format!("SELECT workspace_id FROM {table} WHERE {key} = '{id}'"),
                )
                .await
            }
        };
        let p = |u: &str| personal_workspace_id(Uuid::parse_str(u).unwrap()).to_string();
        let q = |o: &str| quarantine_workspace_id(o).to_string();

        // Personal workspaces and owner memberships, and nothing else.
        assert_eq!(
            scalar(&pool, "SELECT COUNT(*) FROM workspace_members").await,
            "2"
        );
        assert_eq!(
            scalar(&pool, &format!("SELECT role FROM workspace_members WHERE workspace_id = '{}' AND user_id = '{u1}'", p(&u1))).await,
            "owner"
        );
        assert_eq!(
            scalar(
                &pool,
                &format!(
                    "SELECT COUNT(*) FROM workspace_members WHERE workspace_id = '{}'",
                    q("null")
                )
            )
            .await,
            "0",
            "quarantine workspaces never get members"
        );

        // Flows: owned -> personal, ownerless / dangling -> quarantine.
        assert_eq!(ws("flows", "id", f1.clone()).await, p(&u1));
        assert_eq!(ws("flows", "id", f2.clone()).await, p(&u2));
        assert_eq!(ws("flows", "id", f3.clone()).await, q("null"));
        assert_eq!(ws("flows", "id", f4.clone()).await, q(ghost));
        assert_eq!(
            scalar(
                &pool,
                &format!("SELECT user_id FROM flows WHERE id = '{f4}'")
            )
            .await,
            "<null>",
            "a dangling flow owner cannot keep its user FK"
        );
        assert_eq!(
            scalar(
                &pool,
                "SELECT group_concat(data, '|') FROM (SELECT data FROM flows ORDER BY id)"
            )
            .await,
            flows_before
        );
        assert_eq!(
            scalar(&pool, "SELECT node_logs FROM executions WHERE id = 'e1'").await,
            r#"{"a":1}"#
        );

        // Credentials: bytes untouched, scoped by the new key.
        assert_eq!(ws("credentials", "user_id", u1.clone()).await, p(&u1));
        assert_eq!(
            ws("credentials", "user_id", ghost.to_string()).await,
            q(ghost)
        );
        assert_eq!(
            scalar(&pool, &format!("SELECT hex(encrypted_value) || hex(nonce) FROM credentials WHERE workspace_id = '{}' AND key = 'k'", p(&u2))).await,
            format!("02FF0002{}", "02".repeat(12))
        );

        // Connections: dangling owner kept as plain attribution, quarantined.
        assert_eq!(ws("connections", "id", "c1".into()).await, p(&u1));
        assert_eq!(ws("connections", "id", "c2".into()).await, q("ghost-conn"));
        assert_eq!(
            scalar(&pool, "SELECT user_id FROM connections WHERE id = 'c2'").await,
            "ghost-conn"
        );
        assert_eq!(
            scalar(
                &pool,
                "SELECT hex(encrypted_data) FROM connections WHERE id = 'c2'"
            )
            .await,
            "090807"
        );

        // Hooks: only the fully consistent route survives; no snapshot is lost.
        assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM hook_routes").await, "1");
        assert_eq!(scalar(&pool, "SELECT flow_id FROM hook_routes").await, f1);
        assert_eq!(
            scalar(&pool, "SELECT workspace_id FROM hook_routes").await,
            p(&u1)
        );
        assert_eq!(
            scalar(&pool, "SELECT group_concat(snapshot, '|') FROM (SELECT snapshot FROM flow_deployments ORDER BY flow_id)").await,
            deployments_before
        );
        assert_eq!(ws("flow_deployments", "flow_id", f1.clone()).await, p(&u1));
        assert_eq!(
            ws("flow_deployments", "flow_id", f2.clone()).await,
            q(&u1),
            "deployer != flow owner"
        );
        assert_eq!(ws("flow_deployments", "flow_id", f3.clone()).await, q(&u1));
        assert_eq!(
            ws("flow_deployments", "flow_id", f4.clone()).await,
            q(ghost)
        );
        assert_eq!(
            ws("flow_deployments", "flow_id", missing_flow.clone()).await,
            q(&u2)
        );

        // Users keep their hashes; the column is nullable now.
        assert_eq!(
            scalar(
                &pool,
                "SELECT password_hash FROM users WHERE username = 'alice'"
            )
            .await,
            "hash-alice"
        );
        sqlx::query("INSERT INTO users (id, email, username, password_hash, roles, created_at, updated_at) VALUES ('o', 'o@x', 'o', NULL, 'user', 't', 't')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM users WHERE id = 'o'")
            .execute(&pool)
            .await
            .unwrap();

        // Version recorded, the original FK setting restored, integrity holds.
        assert_eq!(
            scalar(
                &pool,
                "SELECT COUNT(*) FROM schema_migrations WHERE version = 6"
            )
            .await,
            "1"
        );
        assert_eq!(
            scalar(
                &pool,
                "SELECT COUNT(*) FROM schema_migrations WHERE version = 7"
            )
            .await,
            "1"
        );
        assert_eq!(
            scalar(&pool, "SELECT COUNT(*) FROM deployment_revisions").await,
            "5"
        );
        assert_eq!(
            scalar(
                &pool,
                "SELECT COUNT(*) FROM flow_deployments WHERE revision_id IS NOT NULL"
            )
            .await,
            "5"
        );
        assert_eq!(
            scalar(
                &pool,
                "SELECT CAST(foreign_keys AS TEXT) FROM pragma_foreign_keys"
            )
            .await,
            "0"
        );
        let violations = sqlx::query("PRAGMA foreign_key_check")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert!(
            violations.is_empty(),
            "foreign_key_check: {} violations",
            violations.len()
        );

        // Idempotent: a second run changes nothing.
        let workspaces = scalar(&pool, "SELECT COUNT(*) FROM workspaces").await;
        crate::migration::run_sqlite_migrations(&pool)
            .await
            .unwrap();
        assert_eq!(
            scalar(&pool, "SELECT COUNT(*) FROM workspaces").await,
            workspaces
        );
        assert_eq!(
            scalar(
                &pool,
                "SELECT COUNT(*) FROM schema_migrations WHERE version = 6"
            )
            .await,
            "1"
        );
        assert_eq!(
            scalar(
                &pool,
                "SELECT COUNT(*) FROM schema_migrations WHERE version = 7"
            )
            .await,
            "1"
        );
        assert_eq!(
            scalar(&pool, "SELECT COUNT(*) FROM deployment_revisions").await,
            "5"
        );
        assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM flows").await, "4");
        assert_eq!(
            scalar(&pool, "SELECT COUNT(*) FROM workspace_members").await,
            "2"
        );
    }

    #[tokio::test]
    async fn migration_v6_backfill_is_all_or_nothing() {
        let pool = legacy_pool(true).await;
        sqlx::query("INSERT INTO users (id, email, username, password_hash, roles, created_at, updated_at) VALUES ('u', 'u@x', 'u', 'h', 'user', 't', 't')")
            .execute(&pool)
            .await
            .unwrap();
        // Collides with the rebuilt table name, so V6 fails after the users
        // rebuild and the workspace seeding already ran.
        sqlx::query("CREATE TABLE flows_v6 (x INTEGER)")
            .execute(&pool)
            .await
            .unwrap();

        let err = crate::migration::run_sqlite_migrations(&pool)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("V6"), "{err}");

        assert_eq!(
            scalar(
                &pool,
                "SELECT COUNT(*) FROM schema_migrations WHERE version = 6"
            )
            .await,
            "0"
        );
        assert_eq!(
            scalar(
                &pool,
                "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('workspaces', 'users_v6')"
            )
            .await,
            "0"
        );
        assert!(
            sqlx::query("INSERT INTO users (id, email, username, password_hash, roles, created_at, updated_at) VALUES ('n', 'n@x', 'n', NULL, 'user', 't', 't')")
                .execute(&pool)
                .await
                .is_err(),
            "users must be back to its pre-V6 shape"
        );
        assert_eq!(
            scalar(&pool, "SELECT password_hash FROM users WHERE id = 'u'").await,
            "h"
        );
        assert_eq!(
            scalar(
                &pool,
                "SELECT CAST(foreign_keys AS TEXT) FROM pragma_foreign_keys"
            )
            .await,
            "1"
        );
    }
    #[tokio::test]
    async fn migration_v9_email_case_unique() {
        let storage = memory_storage().await;
        storage
            .create_user(&UserRecord {
                id: Uuid::now_v7(),
                email: "Bob@x.test".to_string(),
                username: "bob-upper".to_string(),
                password_hash: "x".to_string(),
                roles: vec!["user".to_string()],
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            })
            .await
            .unwrap();

        let err = storage
            .create_user(&UserRecord {
                id: Uuid::now_v7(),
                email: "bob@x.test".to_string(),
                username: "bob-lower".to_string(),
                password_hash: "x".to_string(),
                roles: vec!["user".to_string()],
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            })
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(matches!(err, StorageError::Database(_)), "{message}");
        assert!(message.contains("idx_users_email_lower"), "{message}");
    }

    #[tokio::test]
    async fn migration_v9_aborts_on_case_duplicates() {
        let storage = memory_storage().await;
        let pool = storage.pool().clone();
        sqlx::query("DROP INDEX idx_users_email_lower")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM schema_migrations WHERE version = 9")
            .execute(&pool)
            .await
            .unwrap();
        for (id, email, username) in [
            ("u1", "Bob@x.test", "bob-upper"),
            ("u2", "bob@x.test", "bob-lower"),
        ] {
            sqlx::query(
                "INSERT INTO users (id, email, username, password_hash, roles, created_at, updated_at) VALUES (?1, ?2, ?3, 'x', 'user', 't', 't')",
            )
            .bind(id)
            .bind(email)
            .bind(username)
            .execute(&pool)
            .await
            .unwrap();
        }

        let err = crate::migration::run_sqlite_migrations(&pool)
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(matches!(err, StorageError::Migration(_)), "{message}");
        assert!(message.contains("differ only in letter case"), "{message}");
        assert!(!message.contains("Bob@x.test") && !message.contains("bob@x.test"));
        assert_eq!(
            scalar(
                &pool,
                "SELECT COUNT(*) FROM schema_migrations WHERE version = 9"
            )
            .await,
            "0"
        );

        sqlx::query("UPDATE users SET email = 'renamed@x.test' WHERE id = 'u2'")
            .execute(&pool)
            .await
            .unwrap();
        crate::migration::run_sqlite_migrations(&pool)
            .await
            .unwrap();
        assert_eq!(
            scalar(
                &pool,
                "SELECT COUNT(*) FROM schema_migrations WHERE version = 9"
            )
            .await,
            "1"
        );
    }

    #[tokio::test]
    async fn workspace_repository_rejects_cross_workspace_access() {
        let storage = memory_storage().await;
        let alice = user(&storage, "alice").await;
        let bob = user(&storage, "bob").await;
        let (alice_ws, bob_ws) = (personal_workspace_id(alice), personal_workspace_id(bob));

        let mut flow = Flow::new("alice flow");
        storage
            .save_flow_in_workspace(alice_ws, &flow, Some(alice))
            .await
            .unwrap();
        assert_eq!(storage.get_flow_workspace(flow.id).await.unwrap(), alice_ws);
        storage
            .deploy_flow_in_workspace(
                alice_ws,
                flow.id,
                Some(alice),
                &flow,
                &[route("POST", "/", "n1")],
            )
            .await
            .unwrap();
        let run = storage
            .record_start(flow.id, Uuid::now_v7(), Uuid::now_v7())
            .await
            .unwrap();

        // Bob, in his own workspace, can neither see nor change Alice's flow.
        flow.name = "hijacked".to_string();
        assert!(matches!(
            storage
                .save_flow_in_workspace(bob_ws, &flow, Some(bob))
                .await,
            Err(StorageError::FlowNotFound(_))
        ));
        assert!(storage
            .get_flow_in_workspace(bob_ws, flow.id)
            .await
            .is_err());
        assert!(storage
            .delete_flow_in_workspace(bob_ws, flow.id)
            .await
            .is_err());
        assert!(storage
            .deploy_flow_in_workspace(
                bob_ws,
                flow.id,
                Some(bob),
                &flow,
                &[route("GET", "/x", "n9")]
            )
            .await
            .is_err());
        assert!(storage
            .undeploy_flow_in_workspace(bob_ws, flow.id)
            .await
            .is_err());
        assert!(storage
            .get_history_in_workspace(bob_ws, flow.id, 10)
            .await
            .is_err());
        assert!(storage
            .get_deployment_in_workspace(bob_ws, flow.id)
            .await
            .unwrap()
            .is_none());
        assert!(storage
            .list_flows_in_workspace(bob_ws)
            .await
            .unwrap()
            .is_empty());

        // Nothing of Alice's changed.
        let kept = storage
            .get_flow_in_workspace(alice_ws, flow.id)
            .await
            .unwrap();
        assert_eq!(kept.name, "alice flow");
        assert_eq!(storage.get_flow_workspace(flow.id).await.unwrap(), alice_ws);
        assert_eq!(
            storage
                .find_hook_route_scoped(flow.id, "POST", "/")
                .await
                .unwrap(),
            matched(alice_ws, Some(alice), "n1")
        );
        assert_eq!(
            storage
                .find_hook_route_scoped(flow.id, "GET", "/x")
                .await
                .unwrap(),
            None
        );
        let history = storage
            .get_history_in_workspace(alice_ws, flow.id, 10)
            .await
            .unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].id, run);

        // Deleting through the owning workspace retires deployment and routes.
        storage
            .delete_flow_in_workspace(alice_ws, flow.id)
            .await
            .unwrap();
        assert_eq!(
            storage
                .find_hook_route_scoped(flow.id, "POST", "/")
                .await
                .unwrap(),
            None
        );
        assert!(storage
            .get_deployment_in_workspace(alice_ws, flow.id)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn workspace_repository_shared_workspace_hooks_resolve_workspace() {
        let storage = memory_storage().await;
        let alice = user(&storage, "alice").await;
        let team = storage.create_workspace(alice, "team").await.unwrap();

        let flow = Flow::new("team flow");
        storage
            .save_flow_in_workspace(team.id, &flow, Some(alice))
            .await
            .unwrap();
        storage
            .deploy_flow_in_workspace(
                team.id,
                flow.id,
                Some(alice),
                &flow,
                &[route("POST", "/", "n1")],
            )
            .await
            .unwrap();

        // The scoped lookup names the flow's workspace...
        let hit = storage
            .find_hook_route_scoped(flow.id, "POST", "/")
            .await
            .unwrap()
            .unwrap();
        assert_eq!((hit.workspace_id, hit.user_id), (team.id, Some(alice)));
        assert!(storage
            .get_deployment_in_workspace(team.id, flow.id)
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn workspace_repository_membership_and_roles() {
        let storage = memory_storage().await;
        let alice = user(&storage, "alice").await;
        let bob = user(&storage, "bob").await;

        let team = storage.create_workspace(alice, "team").await.unwrap();
        assert_eq!(
            storage.get_workspace_role(team.id, alice).await.unwrap(),
            Some(WorkspaceRole::Owner)
        );
        assert_eq!(
            storage.get_workspace_role(team.id, bob).await.unwrap(),
            None
        );

        storage
            .add_workspace_member(team.id, bob, WorkspaceRole::Viewer)
            .await
            .unwrap();
        assert!(matches!(
            storage
                .add_workspace_member(team.id, bob, WorkspaceRole::Editor)
                .await,
            Err(StorageError::Conflict(_))
        ));
        assert_eq!(
            storage.get_workspace_role(team.id, bob).await.unwrap(),
            Some(WorkspaceRole::Viewer)
        );
        let bobs: Vec<_> = storage.list_workspaces_for_user(bob).await.unwrap();
        assert_eq!(bobs.len(), 2, "personal + team");
        assert!(bobs
            .iter()
            .any(|m| m.id == team.id && m.role == WorkspaceRole::Viewer));
        assert!(bobs
            .iter()
            .any(|m| m.id == personal_workspace_id(bob) && m.role == WorkspaceRole::Owner));

        // The final owner cannot be removed; a non-member is reported.
        assert!(matches!(
            storage.remove_workspace_member(team.id, alice).await,
            Err(StorageError::Conflict(_))
        ));
        assert!(matches!(
            storage
                .remove_workspace_member(team.id, Uuid::now_v7())
                .await,
            Err(StorageError::UserNotFound(_))
        ));
        storage.remove_workspace_member(team.id, bob).await.unwrap();
        assert_eq!(
            storage.get_workspace_role(team.id, bob).await.unwrap(),
            None
        );
        // A member that is not a user cannot be added.
        assert!(storage
            .add_workspace_member(team.id, Uuid::now_v7(), WorkspaceRole::Editor)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn workspace_repository_concurrent_owner_removal() {
        let storage = memory_storage().await;
        let (alice, bob) = (user(&storage, "alice").await, user(&storage, "bob").await);
        let team = storage.create_workspace(alice, "team").await.unwrap();
        storage
            .add_workspace_member(team.id, bob, WorkspaceRole::Owner)
            .await
            .unwrap();

        let (alice_removed, bob_removed) = tokio::join!(
            storage.remove_workspace_member(team.id, alice),
            storage.remove_workspace_member(team.id, bob),
        );
        assert_ne!(alice_removed.is_ok(), bob_removed.is_ok());
        let alice_is_owner =
            storage.get_workspace_role(team.id, alice).await.unwrap() == Some(WorkspaceRole::Owner);
        let bob_is_owner =
            storage.get_workspace_role(team.id, bob).await.unwrap() == Some(WorkspaceRole::Owner);
        assert_eq!(usize::from(alice_is_owner) + usize::from(bob_is_owner), 1);
    }

    #[tokio::test]
    async fn workspace_repository_registration_and_oidc_are_atomic() {
        let storage = memory_storage().await;
        let alice = user(&storage, "alice").await;
        let count = |sql: &'static str| {
            let pool = storage.pool().clone();
            async move { scalar(&pool, sql).await }
        };
        assert_eq!(
            storage
                .get_workspace_role(personal_workspace_id(alice), alice)
                .await
                .unwrap(),
            Some(WorkspaceRole::Owner)
        );

        // A duplicate email rolls the whole registration back.
        let dup = Uuid::now_v7();
        let err = storage
            .create_user(&UserRecord {
                id: dup,
                email: "alice@example.com".to_string(),
                username: "other".to_string(),
                password_hash: "x".to_string(),
                roles: vec!["user".to_string()],
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            })
            .await
            .unwrap_err();
        assert!(err.to_string().to_lowercase().contains("unique"), "{err}");
        assert_eq!(count("SELECT COUNT(*) FROM workspaces").await, "1");
        assert!(storage.get_user_by_id(dup).await.is_err());

        // OIDC-only user: derived username, NULL password, own workspace.
        let user = storage
            .create_oidc_user("https://idp", "sub-1", "sso@example.com")
            .await
            .unwrap();
        assert_eq!(user.username, oidc_username("https://idp", "sub-1"));
        assert!(user.username.starts_with("oidc-") && user.username.len() == 5 + 64);
        assert_eq!(
            count("SELECT COALESCE(password_hash, '<null>') FROM users WHERE email = 'sso@example.com'").await,
            "<null>"
        );
        assert_eq!(
            storage
                .get_user_by_email("sso@example.com")
                .await
                .unwrap()
                .password_hash,
            ""
        );
        assert_eq!(
            storage
                .get_workspace_role(personal_workspace_id(user.id), user.id)
                .await
                .unwrap(),
            Some(WorkspaceRole::Owner)
        );
        assert_eq!(
            storage
                .get_user_by_oidc_identity("https://idp", "sub-1")
                .await
                .unwrap()
                .map(|u| u.id),
            Some(user.id)
        );
        assert!(storage
            .get_user_by_oidc_identity("https://idp", "other")
            .await
            .unwrap()
            .is_none());

        // Groups snapshot: defaults empty, replaced on record, unknown identity is a no-op.
        assert_eq!(
            storage
                .get_oidc_groups("https://idp", "sub-1")
                .await
                .unwrap(),
            Some(vec![])
        );
        let groups = vec!["eng".to_owned(), "ops".to_owned()];
        storage
            .record_oidc_groups("https://idp", "sub-1", &groups, chrono::Utc::now())
            .await
            .unwrap();
        storage
            .record_oidc_groups("https://idp", "nobody", &groups, chrono::Utc::now())
            .await
            .unwrap();
        assert_eq!(
            storage
                .get_oidc_groups("https://idp", "sub-1")
                .await
                .unwrap(),
            Some(groups)
        );
        assert_eq!(
            storage
                .get_oidc_groups("https://idp", "nobody")
                .await
                .unwrap(),
            None
        );

        // No implicit linking: an existing email or identity is a conflict
        // that leaves no partial user or workspace behind.
        let before = count("SELECT COUNT(*) FROM workspaces").await;
        assert!(matches!(
            storage
                .create_oidc_user("https://idp", "sub-2", "alice@example.com")
                .await,
            Err(StorageError::Conflict(_))
        ));
        assert!(matches!(
            storage
                .create_oidc_user("https://idp", "sub-1", "new@example.com")
                .await,
            Err(StorageError::Conflict(_))
        ));
        assert_eq!(count("SELECT COUNT(*) FROM workspaces").await, before);

        // Explicit link works once; the identity cannot move to another user.
        storage
            .link_oidc_identity(alice, "https://idp", "sub-2")
            .await
            .unwrap();
        assert_eq!(
            storage
                .get_user_by_oidc_identity("https://idp", "sub-2")
                .await
                .unwrap()
                .map(|u| u.id),
            Some(alice)
        );
        assert!(matches!(
            storage
                .link_oidc_identity(user.id, "https://idp", "sub-2")
                .await,
            Err(StorageError::Conflict(_))
        ));
    }
    #[tokio::test]
    async fn immutable_revision_survives_redeploy_and_undeploy() {
        let storage = memory_storage().await;
        let (owner, flow_id) = user_with_flow(&storage, "revision-owner").await;
        let workspace_id = personal_workspace_id(owner);
        let first = Flow::new("revision one");
        let revision_one = storage
            .deploy_flow_in_workspace(
                workspace_id,
                flow_id,
                Some(owner),
                &first,
                &[route("POST", "/", "trigger")],
            )
            .await
            .unwrap();
        let second = Flow::new("revision two");
        let revision_two = storage
            .deploy_flow_in_workspace(
                workspace_id,
                flow_id,
                Some(owner),
                &second,
                &[route("POST", "/", "trigger")],
            )
            .await
            .unwrap();
        assert_ne!(revision_one, revision_two);
        assert_eq!(
            storage
                .get_deployment_in_workspace(workspace_id, flow_id)
                .await
                .unwrap()
                .unwrap()
                .name,
            "revision two"
        );
        assert_eq!(
            storage
                .get_deployment_revision_in_workspace(workspace_id, flow_id, revision_one)
                .await
                .unwrap()
                .unwrap()
                .name,
            "revision one"
        );
        assert!(storage
            .get_deployment_revision_in_workspace(Uuid::now_v7(), flow_id, revision_one)
            .await
            .unwrap()
            .is_none());

        storage
            .undeploy_flow_in_workspace(workspace_id, flow_id)
            .await
            .unwrap();
        assert!(storage
            .get_deployment_in_workspace(workspace_id, flow_id)
            .await
            .unwrap()
            .is_none());
        assert!(storage
            .get_deployment_revision_in_workspace(workspace_id, flow_id, revision_two)
            .await
            .unwrap()
            .is_some());

        let binding_id = Uuid::now_v7();
        let key_one = Uuid::now_v7();
        storage
            .create_integration_binding(
                workspace_id,
                "sample",
                "tenant-a",
                "queue",
                "source-v1",
                flow_id,
                revision_one,
                binding_id,
                key_one,
            )
            .await
            .unwrap();
        let key_two = Uuid::now_v7();
        assert_eq!(
            storage
                .rotate_integration_binding_key(workspace_id, "sample", binding_id, key_two)
                .await
                .unwrap(),
            key_one
        );
        assert!(matches!(
            storage
                .rotate_integration_binding_key(workspace_id, "sample", binding_id, Uuid::now_v7())
                .await,
            Err(StorageError::Conflict(_))
        ));
        storage
            .retire_integration_binding_key(workspace_id, "sample", binding_id, key_one)
            .await
            .unwrap();
        let key_three = Uuid::now_v7();
        assert_eq!(
            storage
                .rotate_integration_binding_key(workspace_id, "sample", binding_id, key_three)
                .await
                .unwrap(),
            key_two
        );
        let disabled_keys = storage
            .disable_integration_binding(workspace_id, "sample", binding_id)
            .await
            .unwrap();
        assert_eq!(disabled_keys.len(), 3);
        assert!(matches!(
            storage
                .delete_flow_in_workspace(workspace_id, flow_id)
                .await,
            Err(StorageError::Conflict(_))
        ));
    }

    /// Workspace + active binding + first key for a fresh owner.
    async fn bound_source(
        storage: &SqliteStorage,
        name: &str,
        tenant: &str,
        source_ref: &str,
    ) -> (Uuid, Uuid, Uuid) {
        let (owner, flow_id) = user_with_flow(storage, name).await;
        let workspace_id = personal_workspace_id(owner);
        let revision = storage
            .deploy_flow_in_workspace(
                workspace_id,
                flow_id,
                Some(owner),
                &Flow::new(name),
                &[route("POST", "/", "trigger")],
            )
            .await
            .unwrap();
        let (binding_id, key_id) = (Uuid::now_v7(), Uuid::now_v7());
        storage
            .create_integration_binding(
                workspace_id,
                "sample",
                tenant,
                "queue",
                source_ref,
                flow_id,
                revision,
                binding_id,
                key_id,
            )
            .await
            .unwrap();
        (workspace_id, binding_id, key_id)
    }

    #[allow(clippy::too_many_arguments)]
    async fn record(
        storage: &SqliteStorage,
        binding: Uuid,
        key: Uuid,
        nonce: &str,
        event_id: &str,
        hash: u8,
        source_ref: &str,
        now: chrono::DateTime<chrono::Utc>,
        max_pending: usize,
    ) -> IntegrationReceiptOutcome {
        storage
            .record_integration_event(
                binding,
                key,
                nonce,
                now + chrono::Duration::seconds(600),
                event_id,
                &[hash; 32],
                "queue",
                source_ref,
                &serde_json::json!({"event_id": event_id}),
                Uuid::now_v7(),
                now,
                max_pending,
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn integration_binding_disable_is_connector_scoped() {
        let storage = memory_storage().await;
        let (workspace, binding, key) =
            bound_source(&storage, "connector-scope", "tenant-scope", "source-scope").await;

        assert!(matches!(
            storage
                .disable_integration_binding(workspace, "other", binding)
                .await,
            Err(StorageError::IntegrationBindingNotFound(id)) if id == binding
        ));
        let context = storage
            .integration_ingress_context(binding, key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(context.connector, "sample");
        assert_eq!(context.key_state, Some(IntegrationKeyState::Active));
    }

    #[tokio::test]
    async fn integration_receipt_nonce_idempotency_and_capacity() {
        use IntegrationReceiptOutcome as O;
        let storage = memory_storage().await;
        let (workspace, binding, key) =
            bound_source(&storage, "recv", "tenant-r", "source-r").await;
        let (_, other_binding, other_key) =
            bound_source(&storage, "recv2", "tenant-s", "source-s").await;
        let t0 = chrono::Utc::now();

        // Ingress context scopes the key to its binding.
        let ctx = storage
            .integration_ingress_context(binding, key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ctx.workspace_id, workspace);
        assert_eq!(ctx.source_ref, "source-r");
        assert_eq!(ctx.source_kind, "queue");
        assert_eq!(ctx.key_state, Some(IntegrationKeyState::Active));
        let foreign = storage
            .integration_ingress_context(binding, other_key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(foreign.key_state, None);
        assert!(storage
            .integration_ingress_context(Uuid::now_v7(), key)
            .await
            .unwrap()
            .is_none());

        // First delivery queues; fresh nonce + same bytes is a duplicate of the same run.
        let O::Queued(run_a) =
            record(&storage, binding, key, "n1", "e1", 1, "source-r", t0, 10).await
        else {
            panic!("expected queued");
        };
        assert_eq!(
            record(&storage, binding, key, "n2", "e1", 1, "source-r", t0, 10).await,
            O::Duplicate(run_a)
        );
        // Nonce n2 is consumed by the duplicate; changed bytes conflict and consume their nonce too.
        assert_eq!(
            record(&storage, binding, key, "n2", "e1", 1, "source-r", t0, 10).await,
            O::NonceReplay
        );
        assert_eq!(
            record(&storage, binding, key, "n3", "e1", 2, "source-r", t0, 10).await,
            O::Conflict
        );
        assert_eq!(
            record(&storage, binding, key, "n3", "e9", 9, "source-r", t0, 10).await,
            O::NonceReplay
        );
        // Another binding has its own nonce namespace and event ids.
        assert!(matches!(
            record(
                &storage,
                other_binding,
                other_key,
                "n1",
                "e1",
                1,
                "source-s",
                t0,
                10
            )
            .await,
            O::Queued(_)
        ));

        // Refusals write nothing: a refused nonce stays usable.
        assert_eq!(
            record(
                &storage,
                binding,
                key,
                "n4",
                "e2",
                1,
                "wrong-source",
                t0,
                10
            )
            .await,
            O::SourceMismatch
        );
        assert_eq!(
            record(&storage, binding, other_key, "n4", "e2", 1, "source-r", t0, 10).await,
            O::KeyUnavailable
        );
        assert_eq!(
            record(
                &storage,
                Uuid::now_v7(),
                key,
                "n4",
                "e2",
                1,
                "source-r",
                t0,
                10
            )
            .await,
            O::BindingNotFound
        );
        assert!(matches!(
            record(&storage, binding, key, "n4", "e2", 1, "source-r", t0, 10).await,
            O::Queued(_)
        ));

        // Expired nonces are pruned, so the same value is accepted after its window.
        let later = t0 + chrono::Duration::seconds(601);
        assert!(matches!(
            record(&storage, binding, key, "n1", "e3", 1, "source-r", later, 10).await,
            O::Queued(_)
        ));

        // Capacity: QueueFull rolls the nonce back; duplicates still resolve when full.
        let (_, cap_binding, cap_key) = bound_source(&storage, "cap", "tenant-c", "source-c").await;
        let O::Queued(first) = record(
            &storage,
            cap_binding,
            cap_key,
            "c1",
            "a",
            1,
            "source-c",
            t0,
            2,
        )
        .await
        else {
            panic!("expected queued");
        };
        assert!(matches!(
            record(
                &storage,
                cap_binding,
                cap_key,
                "c2",
                "b",
                1,
                "source-c",
                t0,
                2
            )
            .await,
            O::Queued(_)
        ));
        assert_eq!(
            record(
                &storage,
                cap_binding,
                cap_key,
                "c3",
                "c",
                1,
                "source-c",
                t0,
                2
            )
            .await,
            O::QueueFull
        );
        assert_eq!(
            record(
                &storage,
                cap_binding,
                cap_key,
                "c4",
                "a",
                1,
                "source-c",
                t0,
                2
            )
            .await,
            O::Duplicate(first)
        );
        assert!(storage
            .claim_integration_run("w", t0, t0 + chrono::Duration::seconds(60))
            .await
            .unwrap()
            .is_some());
        let (count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM integration_receipts WHERE event_id = 'c'")
                .fetch_one(storage.pool())
                .await
                .unwrap();
        assert_eq!(count, 0);
        // `c3` was not consumed by the refused attempt.
        let drained = (0..10)
            .map(|_| storage.claim_integration_run("w", t0, t0 + chrono::Duration::seconds(60)))
            .collect::<Vec<_>>();
        for claim in drained {
            claim.await.unwrap();
        }
        assert!(matches!(
            record(
                &storage,
                cap_binding,
                cap_key,
                "c3",
                "c",
                1,
                "source-c",
                t0,
                2
            )
            .await,
            O::Queued(_)
        ));

        // Key states: retiring still accepted, disabled and disabled bindings refused.
        let new_key = Uuid::now_v7();
        storage
            .rotate_integration_binding_key(workspace, "sample", binding, new_key)
            .await
            .unwrap();
        let ctx = storage
            .integration_ingress_context(binding, key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ctx.key_state, Some(IntegrationKeyState::Retiring));
        assert!(matches!(
            record(&storage, binding, key, "r1", "e4", 1, "source-r", t0, 10).await,
            O::Queued(_)
        ));
        storage
            .disable_integration_binding(workspace, "sample", binding)
            .await
            .unwrap();
        assert!(storage
            .integration_ingress_context(binding, key)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            record(&storage, binding, new_key, "r2", "e5", 1, "source-r", t0, 10).await,
            O::BindingNotFound
        );
    }

    #[tokio::test]
    async fn integration_receipt_claim_lease_and_recovery() {
        use IntegrationReceiptOutcome as O;
        let storage = memory_storage().await;
        let (workspace, binding, key) =
            bound_source(&storage, "lease", "tenant-l", "source-l").await;
        let flow_id = storage
            .integration_ingress_context(binding, key)
            .await
            .unwrap()
            .unwrap()
            .flow_id;
        let t0 = chrono::Utc::now();
        let lease = |t: chrono::DateTime<chrono::Utc>| t + chrono::Duration::seconds(60);
        let secs = chrono::Duration::seconds;
        let mut runs = Vec::new();
        for (i, event) in ["x1", "x2", "x3"].iter().enumerate() {
            let O::Queued(run) = record(
                &storage,
                binding,
                key,
                &format!("n{i}"),
                event,
                1,
                "source-l",
                t0 + secs(i as i64),
                10,
            )
            .await
            else {
                panic!("expected queued");
            };
            runs.push(run);
        }
        let status = |run| storage.integration_run_status_in_workspace(workspace, run);
        assert_eq!(
            status(runs[0]).await.unwrap().unwrap().status,
            IntegrationRunState::Queued
        );

        // Oldest first; the claim carries the stored event and the pinned revision.
        let claim = storage
            .claim_integration_run("w1", t0, lease(t0))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.run_id, runs[0]);
        assert_eq!((claim.workspace_id, claim.binding_id), (workspace, binding));
        assert_eq!(claim.flow_id, flow_id);
        assert_eq!(claim.event_body, serde_json::json!({"event_id": "x1"}));
        let running = status(runs[0]).await.unwrap().unwrap();
        assert_eq!(running.status, IntegrationRunState::Running);
        assert!(running.started_at.is_some());
        let second = storage
            .claim_integration_run("w2", t0, lease(t0))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second.run_id, runs[1]);

        // Only the owner of an unexpired lease can refresh or finalize.
        assert!(!storage
            .refresh_integration_run_lease(runs[0], "w2", t0, lease(t0))
            .await
            .unwrap());
        assert!(storage
            .refresh_integration_run_lease(runs[0], "w1", t0 + secs(30), lease(t0 + secs(30)))
            .await
            .unwrap());
        assert!(!storage
            .complete_integration_run(runs[0], "w2", IntegrationRunState::Completed, t0, None, t0)
            .await
            .unwrap());
        assert!(!storage
            .complete_integration_run(
                runs[0],
                "w1",
                IntegrationRunState::Indeterminate,
                t0,
                None,
                t0
            )
            .await
            .unwrap());
        assert!(storage
            .complete_integration_run(
                runs[0],
                "w1",
                IntegrationRunState::Completed,
                t0 + secs(31),
                None,
                t0 + secs(31)
            )
            .await
            .unwrap());
        // Terminal rows cannot be finalized or refreshed again.
        assert!(!storage
            .complete_integration_run(
                runs[0],
                "w1",
                IntegrationRunState::Failed,
                t0,
                Some("late"),
                t0 + secs(31)
            )
            .await
            .unwrap());
        assert!(!storage
            .refresh_integration_run_lease(runs[0], "w1", t0 + secs(31), lease(t0))
            .await
            .unwrap());

        // Recovery touches only expired running rows and never requeues them.
        assert_eq!(
            storage
                .recover_expired_integration_runs(t0 + secs(59))
                .await
                .unwrap(),
            0
        );
        let expired = t0 + secs(61);
        assert!(!storage
            .refresh_integration_run_lease(runs[1], "w2", expired, lease(expired))
            .await
            .unwrap());
        assert!(!storage
            .complete_integration_run(
                runs[1],
                "w2",
                IntegrationRunState::Failed,
                expired,
                Some("x"),
                expired
            )
            .await
            .unwrap());
        assert_eq!(
            storage
                .recover_expired_integration_runs(expired)
                .await
                .unwrap(),
            1
        );
        let recovered = status(runs[1]).await.unwrap().unwrap();
        assert_eq!(recovered.status, IntegrationRunState::Indeterminate);
        assert!(recovered.finished_at.is_some());
        assert_eq!(
            status(runs[0]).await.unwrap().unwrap().status,
            IntegrationRunState::Completed
        );
        assert_eq!(
            status(runs[2]).await.unwrap().unwrap().status,
            IntegrationRunState::Queued
        );
        assert_eq!(
            storage
                .recover_expired_integration_runs(expired)
                .await
                .unwrap(),
            0
        );
        let third = storage
            .claim_integration_run("w3", expired, lease(expired))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(third.run_id, runs[2]);
        assert!(storage
            .claim_integration_run("w3", expired, lease(expired))
            .await
            .unwrap()
            .is_none());
        assert!(storage
            .complete_integration_run(
                runs[2],
                "w3",
                IntegrationRunState::Failed,
                expired,
                Some("boom"),
                expired
            )
            .await
            .unwrap());
        let failed = status(runs[2]).await.unwrap().unwrap();
        assert_eq!(failed.status, IntegrationRunState::Failed);
        assert_eq!(failed.error.as_deref(), Some("boom"));

        // Status is workspace scoped.
        assert!(storage
            .integration_run_status_in_workspace(Uuid::now_v7(), runs[0])
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn workspace_invite_lifecycle() {
        let storage = memory_storage().await;
        let owner_id = user(&storage, "inv_owner").await;
        let ws = personal_workspace_id(owner_id);
        let (a, a_email) = (
            user(&storage, "inv_a").await,
            "inv_a@example.com".to_string(),
        );
        let (b, _b_email) = (user(&storage, "b").await, "b@example.com".to_string());
        let now = chrono::Utc::now();
        let mk = |hash: &str, email: Option<&str>, max: Option<i64>, ttl: i64| NewInvite {
            id: Uuid::now_v7(),
            workspace_id: ws,
            token_hash: hash.to_string(),
            invited_email: email.map(str::to_string),
            role: WorkspaceRole::Editor,
            created_by: owner_id,
            max_uses: max,
            expires_at: now + chrono::Duration::hours(ttl),
        };
        let h = Uuid::now_v7().simple().to_string();

        // Expiry: a past invite is invalid for preview and accept.
        storage
            .create_workspace_invite(mk(&format!("exp{h}"), None, Some(1), -1))
            .await
            .unwrap();
        assert!(storage
            .get_invite_preview(&format!("exp{h}"), now)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            storage
                .accept_workspace_invite(&format!("exp{h}"), a, &a_email, now)
                .await
                .unwrap(),
            InviteAcceptOutcome::Invalid
        );

        // Revoke.
        let rev = storage
            .create_workspace_invite(mk(&format!("rev{h}"), None, Some(1), 1))
            .await
            .unwrap();
        assert!(storage
            .revoke_workspace_invite(ws, rev.id, now)
            .await
            .unwrap());
        assert!(!storage
            .revoke_workspace_invite(ws, rev.id, now)
            .await
            .unwrap());
        assert_eq!(
            storage
                .accept_workspace_invite(&format!("rev{h}"), a, &a_email, now)
                .await
                .unwrap(),
            InviteAcceptOutcome::Invalid
        );

        // max_uses exhaustion with two users.
        let one = format!("one{h}");
        storage
            .create_workspace_invite(mk(&one, None, Some(1), 1))
            .await
            .unwrap();
        assert!(storage
            .get_invite_preview(&one, now)
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            storage
                .accept_workspace_invite(&one, a, &a_email, now)
                .await
                .unwrap(),
            InviteAcceptOutcome::Accepted {
                workspace_id: ws,
                role: WorkspaceRole::Editor
            }
        );
        assert_eq!(
            storage.get_workspace_role(ws, a).await.unwrap(),
            Some(WorkspaceRole::Editor)
        );
        assert_eq!(
            storage
                .accept_workspace_invite(&one, b, "b@example.com", now)
                .await
                .unwrap(),
            InviteAcceptOutcome::Invalid
        );
        assert_eq!(storage.get_workspace_role(ws, b).await.unwrap(), None);

        // Email pinning is case-insensitive; a mismatch consumes nothing.
        let pinned = format!("pin{h}");
        storage
            .create_workspace_invite(mk(&pinned, Some(&_b_email.to_uppercase()), Some(1), 1))
            .await
            .unwrap();
        assert_eq!(
            storage
                .accept_workspace_invite(&pinned, owner_id, "x@example.com", now)
                .await
                .unwrap(),
            InviteAcceptOutcome::EmailMismatch
        );
        assert!(matches!(
            storage
                .accept_workspace_invite(&pinned, b, &_b_email, now)
                .await
                .unwrap(),
            InviteAcceptOutcome::Accepted { .. }
        ));

        // Already a member does not consume a use.
        let multi = format!("multi{h}");
        storage
            .create_workspace_invite(mk(&multi, None, Some(2), 1))
            .await
            .unwrap();
        assert_eq!(
            storage
                .accept_workspace_invite(&multi, a, &a_email, now)
                .await
                .unwrap(),
            InviteAcceptOutcome::AlreadyMember
        );
        let listed = storage.list_workspace_invites(ws).await.unwrap();
        let m = listed.iter().find(|i| i.max_uses == Some(2)).unwrap();
        assert_eq!(m.uses_count, 0);

        // Members list shows owner first with source.
        let members = storage.list_workspace_members(ws).await.unwrap();
        assert_eq!(members[0].user_id, owner_id);
        assert_eq!(members[0].role, WorkspaceRole::Owner);
        assert!(members
            .iter()
            .any(|m| m.user_id == a && m.role == WorkspaceRole::Editor));
    }
    #[tokio::test]
    async fn openapi_spec_library_is_workspace_scoped() {
        let storage = memory_storage().await;
        let owner = user(&storage, "openapi_owner").await;
        let other_owner = user(&storage, "openapi_other").await;
        let workspace = personal_workspace_id(owner);
        let other_workspace = personal_workspace_id(other_owner);
        let spec = serde_json::json!({
            "openapi": "3.0.3",
            "info": {"title": "Pets", "version": "1"},
            "paths": {}
        });

        let new_spec = NewOpenApiSpec {
            workspace_id: workspace,
            name: "pets".into(),
            title: "Pets".into(),
            spec_version: "1".into(),
            spec: spec.clone(),
            sha256: "a".repeat(64),
            created_by: Some(owner),
        };
        let saved = storage.create_openapi_spec(new_spec.clone()).await.unwrap();
        assert_eq!(saved.title, "Pets");
        assert_eq!(
            storage.get_openapi_spec(workspace, saved.id).await.unwrap(),
            Some(spec.clone())
        );
        let listed = storage.list_openapi_specs(workspace).await.unwrap();
        assert_eq!(listed.as_slice(), std::slice::from_ref(&saved));
        assert!(storage
            .list_openapi_specs(other_workspace)
            .await
            .unwrap()
            .is_empty());
        assert!(storage
            .get_openapi_spec(other_workspace, saved.id)
            .await
            .unwrap()
            .is_none());
        assert!(!storage
            .delete_openapi_spec(other_workspace, saved.id)
            .await
            .unwrap());

        assert!(matches!(
            storage
                .create_openapi_spec(NewOpenApiSpec {
                    title: "Duplicate".into(),
                    spec_version: "2".into(),
                    sha256: "b".repeat(64),
                    ..new_spec.clone()
                })
                .await,
            Err(StorageError::Conflict(_))
        ));
        assert!(storage
            .delete_openapi_spec(workspace, saved.id)
            .await
            .unwrap());
        assert!(storage
            .list_openapi_specs(workspace)
            .await
            .unwrap()
            .is_empty());
        assert!(storage
            .create_openapi_spec(NewOpenApiSpec {
                workspace_id: other_workspace,
                title: "Other workspace".into(),
                created_by: Some(other_owner),
                ..new_spec
            })
            .await
            .is_ok());
    }
    #[tokio::test]
    async fn resonate_bindings_are_workspace_scoped_and_settlement_is_idempotent() {
        let storage = memory_storage().await;
        let (owner, flow_id) = user_with_flow(&storage, "resonate-owner").await;
        let workspace_id = personal_workspace_id(owner);
        let other_flow = user_with_flow(&storage, "resonate-other").await;
        let other_workspace = personal_workspace_id(other_flow.0);
        let promise_id = format!("z8/{workspace_id}/{flow_id}/trace/node");
        let binding = ResonatePromiseBinding {
            workspace_id,
            promise_id: promise_id.clone(),
            server_url: "http://resonate.example/".into(),
            vault_key: "resonate-token".into(),
            flow_id,
            parent_promise_id: None,
            function: Some("approval".into()),
            group: Some("workers".into()),
            request_hash: Some("a".repeat(64)),
            settlement_state: None,
            settlement_hash: None,
        };

        assert!(storage
            .bind_resonate_promise(binding.clone())
            .await
            .unwrap());
        assert!(!storage
            .bind_resonate_promise(binding.clone())
            .await
            .unwrap());
        let mut changed = binding.clone();
        changed.request_hash = Some("b".repeat(64));
        assert!(storage.bind_resonate_promise(changed).await.is_err());
        assert!(storage
            .get_resonate_promise_in_workspace(other_workspace, &promise_id)
            .await
            .unwrap()
            .is_none());

        storage
            .reserve_resonate_settlement(workspace_id, &promise_id, "resolved", "result-hash")
            .await
            .unwrap();
        storage
            .reserve_resonate_settlement(workspace_id, &promise_id, "resolved", "result-hash")
            .await
            .unwrap();
        assert!(storage
            .reserve_resonate_settlement(workspace_id, &promise_id, "rejected", "other-hash")
            .await
            .is_err());

        let now = chrono::Utc::now();
        let expires_at = now + chrono::Duration::seconds(300);
        assert!(storage
            .consume_resonate_callback_nonce(workspace_id, "nonce-1234567890ab", expires_at, now)
            .await
            .unwrap());
        assert!(!storage
            .consume_resonate_callback_nonce(workspace_id, "nonce-1234567890ab", expires_at, now)
            .await
            .unwrap());
        let later = expires_at + chrono::Duration::seconds(1);
        assert!(storage
            .consume_resonate_callback_nonce(
                workspace_id,
                "nonce-1234567890ab",
                later + chrono::Duration::seconds(300),
                later
            )
            .await
            .unwrap());
    }
}
