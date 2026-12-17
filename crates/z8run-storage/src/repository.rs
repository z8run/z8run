//! Repository traits: flows, workspaces, executions and users.

use uuid::Uuid;
use z8run_core::flow::Flow;

use crate::StorageError;

/// Stable id of a user's personal workspace, created with the user.
pub fn personal_workspace_id(user_id: Uuid) -> Uuid {
    crate::migration::personal_workspace_for(&user_id.to_string())
}

/// Role of a user inside a workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceRole {
    Owner,
    Editor,
    Viewer,
}

impl WorkspaceRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Editor => "editor",
            Self::Viewer => "viewer",
        }
    }

    pub fn parse(s: &str) -> Result<Self, StorageError> {
        match s {
            "owner" => Ok(Self::Owner),
            "editor" => Ok(Self::Editor),
            "viewer" => Ok(Self::Viewer),
            other => Err(StorageError::Serialization(format!(
                "unknown workspace role: {other}"
            ))),
        }
    }
}

/// A workspace: the tenant boundary for flows, vault entries and hooks.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Workspace {
    pub id: Uuid,
    pub name: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// A workspace a user belongs to, with the user's role in it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkspaceMembership {
    pub id: Uuid,
    pub name: String,
    pub role: WorkspaceRole,
}

/// How a membership was created. Reconciliation only touches `OidcGroup`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MembershipSource {
    Manual,
    OidcGroup,
}

impl MembershipSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::OidcGroup => "oidc_group",
        }
    }

    pub fn parse(s: &str) -> Result<Self, StorageError> {
        match s {
            "manual" => Ok(Self::Manual),
            "oidc_group" => Ok(Self::OidcGroup),
            other => Err(StorageError::Serialization(format!(
                "unknown membership source: {other}"
            ))),
        }
    }
}

/// Grants `role` in a workspace to users whose OIDC groups include `oidc_group`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct WorkspaceGroupMapping {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub oidc_group: String,
    pub role: WorkspaceRole,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// One membership write decided by [`plan_group_memberships`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GroupMembershipChange {
    Insert(Uuid, WorkspaceRole),
    SetRole(Uuid, WorkspaceRole),
    Delete(Uuid),
}

/// Reconciliation rule for one user. `existing` is the user's memberships
/// `(workspace, role, source)`, `mappings` `(workspace, group, role)`. The
/// desired role per workspace is the highest mapped role over the user's
/// groups; `manual` memberships are never changed.
pub(crate) fn plan_group_memberships(
    existing: &[(Uuid, WorkspaceRole, MembershipSource)],
    mappings: &[(Uuid, String, WorkspaceRole)],
    groups: &[String],
) -> Vec<GroupMembershipChange> {
    let mut desired: std::collections::HashMap<Uuid, WorkspaceRole> = Default::default();
    for (ws, group, role) in mappings {
        if !groups.contains(group) {
            continue;
        }
        let entry = desired.entry(*ws).or_insert(*role);
        if *role == WorkspaceRole::Editor {
            *entry = WorkspaceRole::Editor;
        }
    }
    let mut changes = Vec::new();
    for (ws, role) in &desired {
        match existing.iter().find(|(w, _, _)| w == ws) {
            None => changes.push(GroupMembershipChange::Insert(*ws, *role)),
            Some((_, current, MembershipSource::OidcGroup)) if current != role => {
                changes.push(GroupMembershipChange::SetRole(*ws, *role));
            }
            Some(_) => {}
        }
    }
    for (ws, _, source) in existing {
        if *source == MembershipSource::OidcGroup && !desired.contains_key(ws) {
            changes.push(GroupMembershipChange::Delete(*ws));
        }
    }
    changes
}

/// A workspace member with account details, for the members list.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct WorkspaceMember {
    pub user_id: Uuid,
    pub email: String,
    pub username: String,
    pub role: WorkspaceRole,
    pub source: MembershipSource,
}

impl serde::Serialize for MembershipSource {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

/// Input for [`WorkspaceRepository::create_workspace_invite`]. `token_hash`
/// is the hex SHA-256 of the bearer token; the token itself is never stored.
#[derive(Debug, Clone)]
pub struct NewInvite {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub token_hash: String,
    pub invited_email: Option<String>,
    pub role: WorkspaceRole,
    pub created_by: Uuid,
    pub max_uses: Option<i64>,
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

/// A stored invite (never carries the token or its hash).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct WorkspaceInvite {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub invited_email: Option<String>,
    pub role: WorkspaceRole,
    pub created_by: Uuid,
    pub max_uses: Option<i64>,
    pub uses_count: i64,
    pub expires_at: chrono::DateTime<chrono::Utc>,
    pub revoked_at: Option<chrono::DateTime<chrono::Utc>>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// What an invitee may see before accepting a valid invite.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct InvitePreview {
    pub workspace_id: Uuid,
    pub workspace_name: String,
    pub role: WorkspaceRole,
    pub expires_at: chrono::DateTime<chrono::Utc>,
    pub invited_email: Option<String>,
}

/// Result of accepting an invite. Only `Accepted` consumes a use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InviteAcceptOutcome {
    Accepted {
        workspace_id: Uuid,
        role: WorkspaceRole,
    },
    /// Unknown, revoked, expired or exhausted.
    Invalid,
    EmailMismatch,
    AlreadyMember,
}

/// Metadata returned for a workspace OpenAPI spec; the full JSON stays in storage.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct OpenApiSpecSummary {
    pub id: Uuid,
    pub name: String,
    pub title: String,
    pub spec_version: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// Input for storing a workspace OpenAPI specification.
#[derive(Debug, Clone)]
pub struct NewOpenApiSpec {
    pub workspace_id: Uuid,
    pub name: String,
    pub title: String,
    pub spec_version: String,
    pub spec: serde_json::Value,
    pub sha256: String,
    pub created_by: Option<Uuid>,
}
/// Workspace and membership persistence. Callers must authorize against
/// `get_workspace_role` (live membership); the `*_in_workspace` methods trust
/// the `workspace_id` they are given.
#[async_trait::async_trait]
pub trait WorkspaceRepository: Send + Sync {
    /// Creates a workspace and its owner membership atomically.
    async fn create_workspace(&self, owner_id: Uuid, name: &str)
        -> Result<Workspace, StorageError>;

    /// Lists the workspaces `user_id` is a member of.
    async fn list_workspaces_for_user(
        &self,
        user_id: Uuid,
    ) -> Result<Vec<WorkspaceMembership>, StorageError>;

    /// The user's current role in a workspace, `None` when not a member.
    async fn get_workspace_role(
        &self,
        workspace_id: Uuid,
        user_id: Uuid,
    ) -> Result<Option<WorkspaceRole>, StorageError>;

    /// Adds a member. `Conflict` when already a member; fails when the
    /// workspace or user does not exist.
    async fn add_workspace_member(
        &self,
        workspace_id: Uuid,
        user_id: Uuid,
        role: WorkspaceRole,
    ) -> Result<(), StorageError>;

    /// Removes a member. `Conflict` for the final owner, `UserNotFound` when
    /// the user is not a member.
    async fn remove_workspace_member(
        &self,
        workspace_id: Uuid,
        user_id: Uuid,
    ) -> Result<(), StorageError>;

    /// Lists the OIDC group mappings of a workspace, oldest first.
    async fn list_group_mappings(
        &self,
        workspace_id: Uuid,
    ) -> Result<Vec<WorkspaceGroupMapping>, StorageError>;

    /// Creates a mapping. `Conflict` when the group is already mapped in the
    /// workspace. Callers must not pass `WorkspaceRole::Owner` (also rejected
    /// by the schema).
    async fn create_group_mapping(
        &self,
        workspace_id: Uuid,
        oidc_group: &str,
        role: WorkspaceRole,
        created_by: Option<Uuid>,
    ) -> Result<WorkspaceGroupMapping, StorageError>;

    /// Deletes a mapping. `Conflict` is never returned; an unknown mapping is
    /// `UserNotFound` (mapped to 404 by the API).
    async fn delete_group_mapping(
        &self,
        workspace_id: Uuid,
        mapping_id: Uuid,
    ) -> Result<(), StorageError>;

    /// Re-derives the user's group-sourced memberships from `groups`.
    /// Manual memberships are never changed or deleted.
    async fn reconcile_user_group_memberships(
        &self,
        user_id: Uuid,
        groups: &[String],
    ) -> Result<(), StorageError>;

    /// Re-derives group-sourced memberships of one workspace for every
    /// OIDC identity from its last-seen groups.
    async fn reconcile_workspace_group_memberships(
        &self,
        workspace_id: Uuid,
    ) -> Result<(), StorageError>;

    /// Lists members with account details, owners first then by username.
    async fn list_workspace_members(
        &self,
        workspace_id: Uuid,
    ) -> Result<Vec<WorkspaceMember>, StorageError>;

    /// Stores a new invite. `Conflict` on a duplicate token hash.
    async fn create_workspace_invite(
        &self,
        invite: NewInvite,
    ) -> Result<WorkspaceInvite, StorageError>;

    /// Lists a workspace's invites, newest first.
    async fn list_workspace_invites(
        &self,
        workspace_id: Uuid,
    ) -> Result<Vec<WorkspaceInvite>, StorageError>;

    /// Revokes an invite of the workspace; `false` when unknown or already revoked.
    async fn revoke_workspace_invite(
        &self,
        workspace_id: Uuid,
        invite_id: Uuid,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError>;

    /// Preview of a currently valid invite, `None` otherwise.
    async fn get_invite_preview(
        &self,
        token_hash: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<InvitePreview>, StorageError>;

    /// Atomically validates the invite and adds `user_id` as a `manual` member.
    async fn accept_workspace_invite(
        &self,
        token_hash: &str,
        user_id: Uuid,
        user_email: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<InviteAcceptOutcome, StorageError>;
    /// Stores a parsed OpenAPI spec. `Conflict` when the name already exists
    /// within the workspace.
    async fn create_openapi_spec(
        &self,
        new_spec: NewOpenApiSpec,
    ) -> Result<OpenApiSpecSummary, StorageError>;

    /// Lists only the summaries of specs in the workspace, newest first.
    async fn list_openapi_specs(
        &self,
        workspace_id: Uuid,
    ) -> Result<Vec<OpenApiSpecSummary>, StorageError>;

    /// Loads a full spec only when it belongs to the workspace.
    async fn get_openapi_spec(
        &self,
        workspace_id: Uuid,
        spec_id: Uuid,
    ) -> Result<Option<serde_json::Value>, StorageError>;

    /// Deletes a spec in the workspace; returns false when it does not exist.
    async fn delete_openapi_spec(
        &self,
        workspace_id: Uuid,
        spec_id: Uuid,
    ) -> Result<bool, StorageError>;
}

/// A stored flow paired with its optimistic-concurrency metadata.
#[derive(Debug, Clone)]
pub struct FlowWithRevision {
    /// The stored semantic flow and canvas data.
    pub flow: Flow,
    /// Monotonic save revision, independent of the semantic flow version.
    pub revision: i64,
    /// Last authenticated user to save this flow, when known.
    pub updated_by: Option<Uuid>,
}

/// Repository trait for flows.
/// Implemented for both SQLite and PostgreSQL.
#[async_trait::async_trait]
pub trait FlowRepository: Send + Sync {
    /// Cheap connectivity check used by the readiness probe.
    async fn ping(&self) -> Result<(), StorageError>;

    /// Creates or updates a flow inside a workspace. An existing flow with
    /// the same id in another workspace is never overwritten or reassigned
    /// (`FlowNotFound`). `created_by` is attribution stored on insert only.
    async fn save_flow_in_workspace(
        &self,
        workspace_id: Uuid,
        flow: &Flow,
        created_by: Option<Uuid>,
    ) -> Result<(), StorageError>;

    /// Updates a flow only if its stored revision matches `expected_revision`.
    async fn update_flow_in_workspace(
        &self,
        workspace_id: Uuid,
        flow: &Flow,
        expected_revision: i64,
        updated_by: Uuid,
    ) -> Result<i64, StorageError>;

    /// Gets a flow only if it belongs to the workspace.
    async fn get_flow_in_workspace(
        &self,
        workspace_id: Uuid,
        id: Uuid,
    ) -> Result<Flow, StorageError>;

    /// Gets a flow and its concurrency metadata from one database snapshot.
    async fn get_flow_with_revision_in_workspace(
        &self,
        workspace_id: Uuid,
        id: Uuid,
    ) -> Result<FlowWithRevision, StorageError>;

    /// Gets the current revision and last editor for a flow in this workspace.
    async fn get_flow_revision_in_workspace(
        &self,
        workspace_id: Uuid,
        id: Uuid,
    ) -> Result<(i64, Option<Uuid>), StorageError>;

    /// Lists the flows of a workspace.
    async fn list_flows_in_workspace(
        &self,
        workspace_id: Uuid,
    ) -> Result<Vec<FlowWithRevision>, StorageError>;

    /// Deletes a flow and its deployment history when no retained binding references it.
    async fn delete_flow_in_workspace(
        &self,
        workspace_id: Uuid,
        id: Uuid,
    ) -> Result<(), StorageError>;

    /// The workspace a flow belongs to (`FlowNotFound` when it does not exist).
    async fn get_flow_workspace(&self, id: Uuid) -> Result<Uuid, StorageError>;

    /// Deploys a flow by adding a new immutable revision and atomically switching
    /// the current pointer and hook routes. `FlowNotFound` when the flow is not
    /// in the workspace. `deployed_by` is attribution only.
    async fn deploy_flow_in_workspace(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        deployed_by: Option<Uuid>,
        snapshot: &Flow,
        routes: &[HookRoute],
    ) -> Result<Uuid, StorageError>;
    /// Deploys a snapshot and atomically replaces its scheduled triggers.
    async fn deploy_flow_with_schedules_in_workspace(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        deployed_by: Option<Uuid>,
        snapshot: &Flow,
        routes: &[HookRoute],
        schedules: &[FlowSchedule],
    ) -> Result<Uuid, StorageError>;
    /// Returns an immutable revision snapshot only when flow and revision belong to the workspace.
    async fn get_deployment_revision_in_workspace(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        revision_id: Uuid,
    ) -> Result<Option<Flow>, StorageError>;

    /// Links a connector account and source to a flow, then creates its first active key.
    #[allow(clippy::too_many_arguments)]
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
    ) -> Result<(), StorageError>;

    /// Marks the active key retiring and creates a new active key.
    async fn rotate_integration_binding_key(
        &self,
        workspace_id: Uuid,
        connector: &str,
        binding_id: Uuid,
        new_key_id: Uuid,
    ) -> Result<Uuid, StorageError>;

    /// Retires a retiring key. Returns an error when it is not an eligible old key.
    async fn retire_integration_binding_key(
        &self,
        workspace_id: Uuid,
        connector: &str,
        binding_id: Uuid,
        key_id: Uuid,
    ) -> Result<(), StorageError>;

    /// Disables a binding and every key, returning key ids for vault cleanup.
    async fn disable_integration_binding(
        &self,
        workspace_id: Uuid,
        connector: &str,
        binding_id: Uuid,
    ) -> Result<Vec<Uuid>, StorageError>;

    /// Binding, source, revision and key state for an active ingress binding. `None` when unavailable.
    async fn integration_ingress_context(
        &self,
        binding_id: Uuid,
        key_id: Uuid,
    ) -> Result<Option<IntegrationIngressContext>, StorageError>;

    /// Revalidates binding, source and key, then consumes the nonce, deduplicates by event ID + raw hash, and queues the event atomically.
    /// `QueueFull` rolls everything back, nonce included.
    #[allow(clippy::too_many_arguments)]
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
    ) -> Result<IntegrationReceiptOutcome, StorageError>;

    /// Atomically claims the oldest queued run (`queued` -> `running`).
    async fn claim_integration_run(
        &self,
        worker_id: &str,
        now: chrono::DateTime<chrono::Utc>,
        lease_until: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<IntegrationRunClaim>, StorageError>;

    /// Extends the lease of a run the worker still owns; `false` when it does not.
    async fn refresh_integration_run_lease(
        &self,
        run_id: Uuid,
        worker_id: &str,
        now: chrono::DateTime<chrono::Utc>,
        lease_until: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError>;

    /// Finalizes a run as `Completed` or `Failed` while the worker owns an unexpired lease.
    async fn complete_integration_run(
        &self,
        run_id: Uuid,
        worker_id: &str,
        status: IntegrationRunState,
        finished_at: chrono::DateTime<chrono::Utc>,
        error: Option<&str>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError>;

    /// Marks expired `running` runs `indeterminate`; never requeues them.
    async fn recover_expired_integration_runs(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, StorageError>;

    /// Atomically retires the active deployment and enqueues a manual job with its unresolved snapshot.
    async fn enqueue_flow_job(&self, job: NewFlowJob) -> Result<(), StorageError>;
    /// Atomically claims one queued flow job.
    async fn claim_flow_job(
        &self,
        worker_id: &str,
        now: chrono::DateTime<chrono::Utc>,
        lease_until: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<FlowJobClaim>, StorageError>;
    /// Extends a job lease only while the worker owns a live lease.
    async fn refresh_flow_job_lease(
        &self,
        job_id: Uuid,
        worker_id: &str,
        now: chrono::DateTime<chrono::Utc>,
        lease_until: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError>;
    /// Reports whether a running job has a stop request.
    async fn flow_job_cancel_requested(
        &self,
        job_id: Uuid,
        worker_id: &str,
    ) -> Result<bool, StorageError>;
    /// Finalizes a job while its owner still holds a live lease.
    async fn complete_flow_job(
        &self,
        job_id: Uuid,
        worker_id: &str,
        status: FlowJobState,
        finished_at: chrono::DateTime<chrono::Utc>,
        error: Option<&str>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError>;
    /// Saves a suspended graph checkpoint and releases its live execution lease.
    async fn suspend_flow_job(
        &self,
        job_id: Uuid,
        worker_id: &str,
        checkpoint: EncryptedFlowCheckpoint,
        next_poll_at: chrono::DateTime<chrono::Utc>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError>;
    /// Creates a hook continuation after its checkpoint is encrypted.
    async fn enqueue_flow_continuation(
        &self,
        continuation: NewFlowContinuation,
    ) -> Result<(), StorageError>;
    /// Atomically creates a connector continuation and releases the ingress lease.
    async fn enqueue_integration_flow_continuation(
        &self,
        continuation: NewFlowContinuation,
        worker_id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError>;
    /// Claims a due external wait with a read-only watcher lease; state stays waiting_external.
    async fn claim_waiting_external_flow_job(
        &self,
        worker_id: &str,
        now: chrono::DateTime<chrono::Utc>,
        lease_until: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<FlowJobClaim>, StorageError>;
    /// Releases a watcher lease and schedules its next read-only poll.
    async fn defer_waiting_external_flow_job(
        &self,
        job_id: Uuid,
        worker_id: &str,
        checkpoint: EncryptedFlowCheckpoint,
        next_poll_at: chrono::DateTime<chrono::Utc>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError>;
    /// Queues a checkpoint with resolved external outputs for downstream execution.
    async fn queue_flow_job_resume(
        &self,
        job_id: Uuid,
        worker_id: &str,
        checkpoint: EncryptedFlowCheckpoint,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError>;
    /// Finalizes a waiting job after remote failure or max-wait reconciliation.
    async fn finish_waiting_external_flow_job(
        &self,
        job_id: Uuid,
        worker_id: &str,
        status: FlowJobState,
        finished_at: chrono::DateTime<chrono::Utc>,
        error: Option<&str>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError>;
    /// Marks expired running jobs indeterminate; never retries unknown effects.
    async fn recover_expired_flow_jobs(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, StorageError>;
    /// Stops queued jobs, requests cancellation for running jobs, and undeploys atomically.
    async fn stop_flow_jobs_in_workspace(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        finished_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, StorageError>;
    /// Returns the backend clock used to schedule due work.
    async fn flow_scheduler_now(&self) -> Result<chrono::DateTime<chrono::Utc>, StorageError>;
    /// Lists due schedules using database time.
    async fn due_flow_schedules(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<FlowSchedule>, StorageError>;
    /// Moves an overdue occurrence to the next future time without replaying missed work.
    async fn skip_missed_flow_schedule(
        &self,
        schedule: &FlowSchedule,
        next_fire_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError>;
    /// Advances one schedule occurrence and inserts its job in one transaction.
    async fn enqueue_scheduled_flow_job(
        &self,
        schedule: &FlowSchedule,
        expected_fire_at: chrono::DateTime<chrono::Utc>,
        next_fire_at: chrono::DateTime<chrono::Utc>,
        job: NewFlowJob,
    ) -> Result<bool, StorageError>;
    /// Inserts the immutable idempotency record before calling Flyte CreateRun.
    async fn begin_flyte_run(
        &self,
        run: NewFlyteRun,
    ) -> Result<FlyteRunCreateOutcome, StorageError>;
    /// Loads a Flyte run only within the workspace that owns it.
    async fn flyte_run_in_workspace(
        &self,
        workspace_id: Uuid,
        run_id: &str,
    ) -> Result<Option<FlyteRunRecord>, StorageError>;
    /// Updates mutable Flyte phase data without changing the pinned request identity.
    async fn update_flyte_run(&self, update: FlyteRunUpdate<'_>) -> Result<bool, StorageError>;
    /// Inserts an immutable workspace-scoped Resonate promise binding, or confirms an identical binding.
    async fn bind_resonate_promise(
        &self,
        binding: ResonatePromiseBinding,
    ) -> Result<bool, StorageError>;
    /// Loads a promise binding only within its owning workspace.
    async fn get_resonate_promise_in_workspace(
        &self,
        workspace_id: Uuid,
        promise_id: &str,
    ) -> Result<Option<ResonatePromiseBinding>, StorageError>;
    /// Reserves one settlement intent; identical state/value hashes are idempotent.
    async fn reserve_resonate_settlement(
        &self,
        workspace_id: Uuid,
        promise_id: &str,
        state: &str,
        result_hash: &str,
    ) -> Result<(), StorageError>;
    /// Atomically consumes a workspace-scoped callback nonce after signature verification.
    async fn consume_resonate_callback_nonce(
        &self,
        workspace_id: Uuid,
        nonce: &str,
        expires_at: chrono::DateTime<chrono::Utc>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError>;

    /// Run status (no event body) for a run of the workspace.
    async fn integration_run_status_in_workspace(
        &self,
        workspace_id: Uuid,
        run_id: Uuid,
    ) -> Result<Option<IntegrationRunStatus>, StorageError>;

    /// Finds a hook route for `flow_id` + `method` + `path`. A route only
    /// matches when the route, the deployment and the parent flow all agree
    /// on the workspace; its workspace is the flow's workspace.
    async fn find_hook_route_scoped(
        &self,
        flow_id: Uuid,
        method: &str,
        path: &str,
    ) -> Result<Option<WorkspaceHookMatch>, StorageError>;

    /// The deployed snapshot of a flow of the workspace, if deployed.
    async fn get_deployment_in_workspace(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
    ) -> Result<Option<Flow>, StorageError>;

    /// Clears the current deployment and hook routes but retains immutable revisions.
    async fn undeploy_flow_in_workspace(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
    ) -> Result<(), StorageError>;
}

/// A new durable flow execution. Snapshots must contain vault references, never resolved values.
#[derive(Debug, Clone)]
pub struct NewFlowJob {
    pub job_id: Uuid,
    pub workspace_id: Uuid,
    pub flow_id: Uuid,
    pub snapshot: Flow,
    pub trigger_node_id: Option<String>,
    pub trigger_payload: Option<serde_json::Value>,
    pub scheduled_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// A claimed durable flow execution.
#[derive(Debug, Clone)]
pub struct FlowJobClaim {
    pub job_id: Uuid,
    pub trace_id: Uuid,
    pub workspace_id: Uuid,
    pub flow_id: Uuid,
    pub snapshot: Flow,
    pub trigger_node_id: Option<String>,
    pub trigger_payload: Option<serde_json::Value>,
    pub checkpoint: Option<EncryptedFlowCheckpoint>,
    pub integration_run_id: Option<Uuid>,
}

/// AES-GCM checkpoint bytes. The nonce is stored separately; checkpoint data
/// is never exposed through a workspace-facing status response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncryptedFlowCheckpoint {
    pub ciphertext: Vec<u8>,
    pub nonce: Vec<u8>,
}

/// A durable continuation created from a hook or connector trigger.
#[derive(Debug, Clone)]
pub struct NewFlowContinuation {
    pub job_id: Uuid,
    pub trace_id: Uuid,
    pub workspace_id: Uuid,
    pub flow_id: Uuid,
    pub snapshot: Flow,
    pub trigger_node_id: Option<String>,
    pub checkpoint: EncryptedFlowCheckpoint,
    pub next_poll_at: chrono::DateTime<chrono::Utc>,
    /// Set for signed connector receipts; absent for public hooks.
    pub integration_run_id: Option<Uuid>,
}

/// Immutable Flyte run request identity and mutable observed status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlyteRunRecord {
    pub workspace_id: Uuid,
    pub flow_id: Uuid,
    pub trace_id: Uuid,
    pub node_id: Uuid,
    pub run_id: String,
    pub server_url: String,
    /// Vault key name only, never the credential value.
    pub vault_key: String,
    pub org: String,
    pub project: String,
    pub domain: String,
    pub task_name: String,
    pub task_version: String,
    pub input_hash: String,
    pub status: FlyteRunState,
    pub phase: Option<String>,
    pub output_uri: Option<String>,
    pub poll_seconds: u32,
    pub max_wait_at: chrono::DateTime<chrono::Utc>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone)]
pub struct NewFlyteRun {
    pub workspace_id: Uuid,
    pub flow_id: Uuid,
    pub trace_id: Uuid,
    pub node_id: Uuid,
    pub run_id: String,
    pub server_url: String,
    pub vault_key: String,
    pub org: String,
    pub project: String,
    pub domain: String,
    pub task_name: String,
    pub task_version: String,
    pub input_hash: String,
    pub poll_seconds: u32,
    pub max_wait_at: chrono::DateTime<chrono::Utc>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlyteRunState {
    Creating,
    Running,
    Succeeded,
    Failed,
    Aborted,
    TimedOut,
    Indeterminate,
}

impl FlyteRunState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Creating => "creating",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Aborted => "aborted",
            Self::TimedOut => "timed_out",
            Self::Indeterminate => "indeterminate",
        }
    }

    pub fn parse(value: &str) -> Result<Self, StorageError> {
        match value {
            "creating" => Ok(Self::Creating),
            "running" => Ok(Self::Running),
            "succeeded" => Ok(Self::Succeeded),
            "failed" => Ok(Self::Failed),
            "aborted" => Ok(Self::Aborted),
            "timed_out" => Ok(Self::TimedOut),
            "indeterminate" => Ok(Self::Indeterminate),
            other => Err(StorageError::Serialization(format!(
                "unknown Flyte run state: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FlyteRunUpdate<'a> {
    pub workspace_id: Uuid,
    pub flow_id: Uuid,
    pub trace_id: Uuid,
    pub node_id: Uuid,
    pub status: FlyteRunState,
    pub phase: &'a str,
    pub output_uri: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlyteRunCreateOutcome {
    Created,
    Existing(Box<FlyteRunRecord>),
    Conflict,
}

/// Scheduler binding to one trigger in an immutable flow snapshot.
#[derive(Debug, Clone)]
pub struct FlowSchedule {
    pub workspace_id: Uuid,
    pub flow_id: Uuid,
    pub trigger_node_id: String,
    pub trigger_type: String,
    pub snapshot: Flow,
    pub config: serde_json::Value,
    pub next_fire_at: chrono::DateTime<chrono::Utc>,
}
/// Durable association between a z8run execution and a Resonate promise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResonatePromiseBinding {
    pub workspace_id: Uuid,
    pub promise_id: String,
    pub server_url: String,
    /// Vault key name only; the credential value is never persisted here.
    pub vault_key: String,
    pub flow_id: Uuid,
    pub parent_promise_id: Option<String>,
    pub function: Option<String>,
    pub group: Option<String>,
    pub request_hash: Option<String>,
    pub settlement_state: Option<String>,
    pub settlement_hash: Option<String>,
}

/// Durable flow-job lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowJobState {
    Queued,
    Running,
    WaitingExternal,
    Completed,
    Failed,
    Stopped,
    Indeterminate,
}

impl FlowJobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::WaitingExternal => "waiting_external",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Indeterminate => "indeterminate",
        }
    }

    pub fn parse(value: &str) -> Result<Self, StorageError> {
        match value {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "waiting_external" => Ok(Self::WaitingExternal),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "stopped" => Ok(Self::Stopped),
            "indeterminate" => Ok(Self::Indeterminate),
            other => Err(StorageError::Serialization(format!(
                "unknown flow job state: {other}"
            ))),
        }
    }
}
/// State of an integration signing key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IntegrationKeyState {
    Active,
    Retiring,
    Disabled,
}

impl IntegrationKeyState {
    pub fn parse(s: &str) -> Result<Self, StorageError> {
        match s {
            "active" => Ok(Self::Active),
            "retiring" => Ok(Self::Retiring),
            "disabled" => Ok(Self::Disabled),
            other => Err(StorageError::Serialization(format!(
                "unknown key state: {other}"
            ))),
        }
    }
}

/// Trusted server-side facts about an ingress request's binding and key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrationIngressContext {
    pub workspace_id: Uuid,
    pub connector: String,
    pub external_account_id: String,
    pub source_kind: String,
    pub source_ref: String,
    pub flow_id: Uuid,
    pub revision_id: Uuid,
    /// `None` when the key does not exist for this binding.
    pub key_state: Option<IntegrationKeyState>,
}

/// Result of recording an authenticated event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrationReceiptOutcome {
    Queued(Uuid),
    Duplicate(Uuid),
    Conflict,
    NonceReplay,
    QueueFull,
    BindingNotFound,
    KeyUnavailable,
    SourceMismatch,
}

/// A queued integration run claimed by a worker.
#[derive(Debug, Clone, PartialEq)]
pub struct IntegrationRunClaim {
    pub run_id: Uuid,
    pub workspace_id: Uuid,
    pub binding_id: Uuid,
    pub connector: String,
    pub source_kind: String,
    pub source_ref: String,
    pub flow_id: Uuid,
    pub revision_id: Uuid,
    pub event_body: serde_json::Value,
}

/// Lifecycle of a connector run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IntegrationRunState {
    Queued,
    Running,
    Completed,
    Failed,
    Indeterminate,
}

impl IntegrationRunState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Indeterminate => "indeterminate",
        }
    }

    pub fn parse(s: &str) -> Result<Self, StorageError> {
        match s {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "indeterminate" => Ok(Self::Indeterminate),
            other => Err(StorageError::Serialization(format!(
                "unknown run state: {other}"
            ))),
        }
    }
}

/// Public status of a connector run (never includes the event body).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct IntegrationRunStatus {
    pub run_id: Uuid,
    pub binding_id: Uuid,
    pub revision_id: Uuid,
    pub status: IntegrationRunState,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
    pub error: Option<String>,
}

/// A matched hook route: the flow's workspace and the trigger node it is bound to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceHookMatch {
    /// Workspace of the deployed flow; scopes vault access and execution.
    pub workspace_id: Uuid,
    /// Who deployed it. Attribution only, never authorization.
    pub user_id: Option<Uuid>,
    /// Canvas id of the trigger node that declared the route.
    pub node_id: String,
}

/// A single HTTP entry point a deployed flow exposes under `/hook/{flow_id}`.
#[derive(Debug, Clone)]
pub struct HookRoute {
    /// Uppercase HTTP method (e.g. `POST`).
    pub method: String,
    /// Normalized sub-path (e.g. `/` or `/branch`).
    pub path: String,
    /// Canvas id of the trigger node that declared this route.
    pub node_id: String,
    /// Canvas node type that declared this route (e.g. `http-in`).
    pub node_type: String,
}

/// User record.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UserRecord {
    pub id: Uuid,
    pub email: String,
    pub username: String,
    /// Empty for OIDC-only users (stored as `NULL`); an empty string is not a
    /// valid password hash, so it can never verify.
    pub password_hash: String,
    pub roles: Vec<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// Connection record (decrypted).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ConnectionRecord {
    pub id: Uuid,
    pub user_id: Uuid,
    pub name: String,
    pub conn_type: String,
    pub data: serde_json::Value,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// Record of a flow execution.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ExecutionRecord {
    pub id: Uuid,
    pub flow_id: Uuid,
    pub trace_id: Uuid,
    pub status: String,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub completed_at: Option<chrono::DateTime<chrono::Utc>>,
    pub duration_ms: Option<u64>,
    pub error: Option<String>,
    pub node_logs: serde_json::Value,
}

/// Repository trait for execution history.
#[async_trait::async_trait]
pub trait ExecutionRepository: Send + Sync {
    /// Records the start of an execution and the process holding its lease.
    async fn record_start(
        &self,
        flow_id: Uuid,
        trace_id: Uuid,
        owner_id: Uuid,
    ) -> Result<Uuid, StorageError>;

    /// Records the end of an execution (`completed`, `error` or `stopped`).
    /// Only the owning process can update a running execution.
    async fn record_completion(
        &self,
        execution_id: Uuid,
        owner_id: Uuid,
        status: &str,
        duration_ms: u64,
        error: Option<&str>,
    ) -> Result<(), StorageError>;

    /// Refreshes the heartbeat for this process's running executions.
    async fn heartbeat_running(&self, owner_id: Uuid) -> Result<u64, StorageError>;

    /// Marks only executions with a recorded owner and a missing or expired
    /// owner heartbeat as interrupted.
    async fn interrupt_stale_running(
        &self,
        heartbeat_before: chrono::DateTime<chrono::Utc>,
        reason: &str,
    ) -> Result<u64, StorageError>;

    /// Marks running executions started before `started_before` as stopped.
    /// Used only by SQLite, whose engine state is single-process.
    async fn interrupt_running(
        &self,
        started_before: chrono::DateTime<chrono::Utc>,
        reason: &str,
    ) -> Result<u64, StorageError>;

    /// Gets the execution history of a flow of the workspace
    /// (`FlowNotFound` when the flow is not in it).
    async fn get_history_in_workspace(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        limit: usize,
    ) -> Result<Vec<ExecutionRecord>, StorageError>;
}

/// A one-use authorization attempt. Secrets are intentionally not `Debug`.
pub struct OidcAttempt {
    pub nonce: String,
    pub pkce_verifier: String,
    pub link_user_id: Option<Uuid>,
    pub return_to: String,
}

/// Repository trait for users.
#[async_trait::async_trait]
pub trait UserRepository: Send + Sync {
    /// Registers a local user together with their personal workspace and
    /// owner membership, atomically.
    async fn create_user(&self, user: &UserRecord) -> Result<(), StorageError>;

    /// Creates an OIDC-only user (`NULL` password, username derived from the
    /// identity), personal workspace, owner membership and the
    /// `(issuer, subject)` identity atomically. `Conflict` when the email or
    /// identity already exists: an email match never links implicitly.
    async fn create_oidc_user(
        &self,
        issuer: &str,
        subject: &str,
        email: &str,
    ) -> Result<UserRecord, StorageError>;

    /// Links an OIDC identity to an existing user. `Conflict` when the
    /// identity is already linked (to anyone).
    async fn link_oidc_identity(
        &self,
        user_id: Uuid,
        issuer: &str,
        subject: &str,
    ) -> Result<(), StorageError>;

    /// Stores the last-seen IdP groups for an identity. No-op when the
    /// identity does not exist.
    async fn record_oidc_groups(
        &self,
        issuer: &str,
        subject: &str,
        groups: &[String],
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), StorageError>;

    /// Last-seen IdP groups for an identity (`None` when the identity is unknown).
    async fn get_oidc_groups(
        &self,
        issuer: &str,
        subject: &str,
    ) -> Result<Option<Vec<String>>, StorageError>;

    /// The user an OIDC identity is linked to, if any.
    async fn get_user_by_oidc_identity(
        &self,
        issuer: &str,
        subject: &str,
    ) -> Result<Option<UserRecord>, StorageError>;

    /// Stores a short-lived OIDC attempt, pruning expired attempts atomically.
    async fn create_oidc_attempt(
        &self,
        state_hash: &str,
        nonce: &str,
        pkce_verifier: &str,
        link_user_id: Option<Uuid>,
        return_to: &str,
        expires_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), StorageError>;

    /// Atomically consumes a still-valid attempt so callback replay fails.
    async fn consume_oidc_attempt(
        &self,
        state_hash: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<OidcAttempt>, StorageError>;

    /// Gets a user by ID.
    async fn get_user_by_id(&self, id: Uuid) -> Result<UserRecord, StorageError>;

    /// Gets a user by email.
    async fn get_user_by_email(&self, email: &str) -> Result<UserRecord, StorageError>;

    /// Checks whether any stored email matches without regard to case.
    async fn email_exists_case_insensitive(&self, email: &str) -> Result<bool, StorageError>;

    /// Gets a user by username.
    async fn get_user_by_username(&self, username: &str) -> Result<UserRecord, StorageError>;
}
