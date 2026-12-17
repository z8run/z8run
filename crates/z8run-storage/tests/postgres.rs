//! PostgreSQL storage tests (R-05). They run when `Z8_TEST_POSTGRES_URL`
//! points at a disposable database (the CI job starts one) and are skipped
//! otherwise. The database is wiped, so its name must contain "test".

use tokio::sync::OnceCell;
use uuid::Uuid;
use z8run_core::flow::Flow;
use z8run_storage::credential_vault::{CredentialVault, PgCredentialVault};
use z8run_storage::migration::{
    PG_MIGRATION_V1, PG_MIGRATION_V2, PG_MIGRATION_V3, PG_MIGRATION_V4, PG_MIGRATION_V5,
};
use z8run_storage::postgres::PgStorage;
use z8run_storage::repository::{
    personal_workspace_id, EncryptedFlowCheckpoint, ExecutionRepository, FlowJobState,
    FlowRepository, FlowSchedule, FlyteRunCreateOutcome, FlyteRunState, FlyteRunUpdate, HookRoute,
    IntegrationKeyState, IntegrationReceiptOutcome, IntegrationRunState, InviteAcceptOutcome,
    NewFlowJob, NewFlyteRun, NewInvite, NewOpenApiSpec, ResonatePromiseBinding, UserRecord,
    UserRepository, WorkspaceHookMatch, WorkspaceRepository, WorkspaceRole,
};
use z8run_storage::StorageError;

static RESET: OnceCell<()> = OnceCell::const_new();

/// A migrated PostgreSQL storage, or `None` when no test database is set.
async fn storage() -> Option<PgStorage> {
    let url = std::env::var("Z8_TEST_POSTGRES_URL").ok()?;
    let database = url
        .rsplit('/')
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("");
    assert!(
        database.contains("test"),
        "refusing to wipe '{database}': Z8_TEST_POSTGRES_URL must name a test database"
    );
    // Empty schema and migrations once per test binary: tests run in
    // parallel, and concurrent CREATE TABLE IF NOT EXISTS races in Postgres.
    RESET
        .get_or_init(|| async {
            let pool = sqlx::PgPool::connect(&url).await.expect("connect");
            sqlx::raw_sql("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
                .execute(&pool)
                .await
                .expect("reset schema");
            PgStorage::new(&url)
                .await
                .expect("connect")
                .migrate()
                .await
                .expect("migrate");
        })
        .await;
    Some(PgStorage::new(&url).await.expect("connect"))
}

macro_rules! pg_or_skip {
    () => {
        match storage().await {
            Some(pg) => pg,
            None => {
                eprintln!("skipped: Z8_TEST_POSTGRES_URL is not set");
                return;
            }
        }
    };
}

async fn owner(pg: &PgStorage) -> Uuid {
    let id = Uuid::now_v7();
    pg.create_user(&UserRecord {
        id,
        email: format!("{id}@example.com"),
        username: format!("u{}", id.simple()),
        password_hash: "x".to_string(),
        roles: vec!["user".to_string()],
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    })
    .await
    .unwrap();
    id
}

fn route(method: &str, path: &str, node_id: &str) -> HookRoute {
    HookRoute {
        method: method.to_string(),
        path: path.to_string(),
        node_id: node_id.to_string(),
        node_type: "webhook-trigger".to_string(),
    }
}

fn matched(workspace_id: Uuid, user_id: Option<Uuid>, node_id: &str) -> Option<WorkspaceHookMatch> {
    Some(WorkspaceHookMatch {
        workspace_id,
        user_id,
        node_id: node_id.to_string(),
    })
}

#[tokio::test]
async fn deploy_redeploy_and_undeploy() {
    let pg = pg_or_skip!();
    let owner = owner(&pg).await;
    let workspace_id = personal_workspace_id(owner);
    let mut flow = Flow::new("original");
    pg.save_flow_in_workspace(workspace_id, &flow, Some(owner))
        .await
        .unwrap();
    pg.deploy_flow_in_workspace(
        workspace_id,
        flow.id,
        Some(owner),
        &flow,
        &[route("POST", "/a", "n1"), route("GET", "/b", "n2")],
    )
    .await
    .unwrap();
    assert_eq!(
        pg.find_hook_route_scoped(flow.id, "POST", "/a")
            .await
            .unwrap(),
        matched(workspace_id, Some(owner), "n1")
    );
    assert_eq!(
        pg.find_hook_route_scoped(flow.id, "GET", "/a")
            .await
            .unwrap(),
        None
    );

    // Edits after deploy don't change the snapshot (A-05).
    flow.name = "edited".to_string();
    pg.save_flow_in_workspace(workspace_id, &flow, Some(owner))
        .await
        .unwrap();
    assert_eq!(
        pg.get_deployment_in_workspace(workspace_id, flow.id)
            .await
            .unwrap()
            .map(|f| f.name),
        Some("original".to_string())
    );

    // A redeploy replaces routes and snapshot atomically.
    pg.deploy_flow_in_workspace(
        workspace_id,
        flow.id,
        Some(owner),
        &flow,
        &[route("POST", "/c", "n3")],
    )
    .await
    .unwrap();
    assert_eq!(
        pg.find_hook_route_scoped(flow.id, "POST", "/a")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        pg.find_hook_route_scoped(flow.id, "POST", "/c")
            .await
            .unwrap(),
        matched(workspace_id, Some(owner), "n3")
    );
    assert_eq!(
        pg.get_deployment_in_workspace(workspace_id, flow.id)
            .await
            .unwrap()
            .map(|f| f.name),
        Some("edited".to_string())
    );

    // Undeploy removes both.
    pg.undeploy_flow_in_workspace(workspace_id, flow.id)
        .await
        .unwrap();
    assert_eq!(
        pg.find_hook_route_scoped(flow.id, "POST", "/c")
            .await
            .unwrap(),
        None
    );
    assert!(pg
        .get_deployment_in_workspace(workspace_id, flow.id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn flow_revisions_compare_and_swap_and_track_the_last_editor() {
    let pg = pg_or_skip!();
    let owner_id = owner(&pg).await;
    let editor_id = owner(&pg).await;
    let workspace_id = personal_workspace_id(owner_id);
    pg.add_workspace_member(workspace_id, editor_id, WorkspaceRole::Editor)
        .await
        .unwrap();
    let flow = Flow::new("revision");
    pg.save_flow_in_workspace(workspace_id, &flow, Some(owner_id))
        .await
        .unwrap();

    let initial = pg
        .get_flow_with_revision_in_workspace(workspace_id, flow.id)
        .await
        .unwrap();
    assert_eq!(initial.revision, 1);
    assert_eq!(initial.updated_by, Some(owner_id));
    let mut owner_edit = initial.flow.clone();
    owner_edit.name = "owner edit".to_string();
    owner_edit.updated_at = chrono::Utc::now();
    let mut editor_edit = initial.flow;
    editor_edit.name = "editor edit".to_string();
    editor_edit.updated_at = chrono::Utc::now();

    let (owner_result, editor_result) = tokio::join!(
        pg.update_flow_in_workspace(workspace_id, &owner_edit, 1, owner_id),
        pg.update_flow_in_workspace(workspace_id, &editor_edit, 1, editor_id),
    );
    match (owner_result, editor_result) {
        (Ok(2), Err(StorageError::Conflict(_))) | (Err(StorageError::Conflict(_)), Ok(2)) => {}
        (owner, editor) => panic!("unexpected CAS results: {owner:?}, {editor:?}"),
    }

    let (revision, updated_by) = pg
        .get_flow_revision_in_workspace(workspace_id, flow.id)
        .await
        .unwrap();
    assert_eq!(revision, 2);
    let last_editor = updated_by.unwrap();
    assert!(last_editor == owner_id || last_editor == editor_id);
    let listed = pg.list_flows_in_workspace(workspace_id).await.unwrap();
    let listed_flow = listed
        .iter()
        .find(|entry| entry.flow.id == flow.id)
        .unwrap();
    assert_eq!(listed_flow.revision, 2);
    assert_eq!(listed_flow.updated_by, Some(last_editor));

    let mut saved = pg
        .get_flow_in_workspace(workspace_id, flow.id)
        .await
        .unwrap();
    saved.description = "upsert increments too".to_string();
    pg.save_flow_in_workspace(workspace_id, &saved, Some(owner_id))
        .await
        .unwrap();
    assert_eq!(
        pg.get_flow_revision_in_workspace(workspace_id, flow.id)
            .await
            .unwrap(),
        (3, Some(last_editor))
    );
    assert!(matches!(
        pg.update_flow_in_workspace(personal_workspace_id(editor_id), &saved, 3, editor_id)
            .await,
        Err(StorageError::FlowNotFound(_))
    ));
}

#[tokio::test]
async fn deleting_a_flow_retires_its_hooks() {
    let pg = pg_or_skip!();
    let owner = owner(&pg).await;
    let workspace_id = personal_workspace_id(owner);
    let flow = Flow::new("to delete");
    pg.save_flow_in_workspace(workspace_id, &flow, Some(owner))
        .await
        .unwrap();
    pg.deploy_flow_in_workspace(
        workspace_id,
        flow.id,
        Some(owner),
        &flow,
        &[route("POST", "/x", "n1")],
    )
    .await
    .unwrap();

    pg.delete_flow_in_workspace(workspace_id, flow.id)
        .await
        .unwrap();
    assert_eq!(
        pg.find_hook_route_scoped(flow.id, "POST", "/x")
            .await
            .unwrap(),
        None
    );
    assert!(pg
        .get_deployment_in_workspace(workspace_id, flow.id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn execution_terminal_states_and_startup_reconciliation() {
    let pg = pg_or_skip!();
    let owner = owner(&pg).await;
    let workspace_id = personal_workspace_id(owner);
    let flow = Flow::new("runs");
    pg.save_flow_in_workspace(workspace_id, &flow, Some(owner))
        .await
        .unwrap();
    let status = |id: Uuid| {
        let pg = &pg;
        async move {
            pg.get_history_in_workspace(workspace_id, flow.id, 10)
                .await
                .unwrap()
                .into_iter()
                .find(|e| e.id == id)
                .map(|e| (e.status, e.error))
                .unwrap()
        }
    };

    let owner_id = Uuid::now_v7();
    let stopped = pg
        .record_start(flow.id, Uuid::now_v7(), owner_id)
        .await
        .unwrap();
    pg.record_completion(stopped, owner_id, "stopped", 5, None)
        .await
        .unwrap();
    pg.record_completion(stopped, owner_id, "completed", 9, None)
        .await
        .unwrap();
    assert_eq!(status(stopped).await.0, "stopped", "terminal state sticks");

    let stale = pg
        .record_start(flow.id, Uuid::now_v7(), owner_id)
        .await
        .unwrap();
    let before = chrono::Utc::now() - chrono::Duration::hours(1);
    assert_eq!(pg.interrupt_running(before, "x").await.unwrap(), 0);
    let after = chrono::Utc::now() + chrono::Duration::seconds(1);
    assert!(pg.interrupt_running(after, "interrupted").await.unwrap() >= 1);
    assert_eq!(
        status(stale).await,
        ("stopped".to_string(), Some("interrupted".to_string()))
    );
    let expired_owner = Uuid::now_v7();
    let live_owner = Uuid::now_v7();
    let expired = pg
        .record_start(flow.id, Uuid::now_v7(), expired_owner)
        .await
        .unwrap();
    let live = pg
        .record_start(flow.id, Uuid::now_v7(), live_owner)
        .await
        .unwrap();
    sqlx::query("UPDATE executions SET owner_heartbeat_at = $1 WHERE id = $2")
        .bind(chrono::Utc::now() - chrono::Duration::hours(1))
        .bind(expired.to_string())
        .execute(pg.pool())
        .await
        .unwrap();
    assert_eq!(pg.heartbeat_running(live_owner).await.unwrap(), 1);
    let legacy = pg
        .record_start(flow.id, Uuid::now_v7(), Uuid::now_v7())
        .await
        .unwrap();
    sqlx::query("UPDATE executions SET owner_id = NULL, owner_heartbeat_at = NULL WHERE id = $1")
        .bind(legacy.to_string())
        .execute(pg.pool())
        .await
        .unwrap();
    assert_eq!(
        pg.interrupt_stale_running(
            chrono::Utc::now() - chrono::Duration::seconds(15),
            "owner expired",
        )
        .await
        .unwrap(),
        1
    );
    assert_eq!(status(expired).await.0, "interrupted");
    assert_eq!(status(legacy).await.0, "running");
    assert_eq!(status(live).await.0, "running");
}

#[tokio::test]
async fn flyte_run_registry_is_idempotent_workspace_scoped_and_terminal() {
    let pg = pg_or_skip!();
    let user_id = owner(&pg).await;
    let workspace_id = personal_workspace_id(user_id);
    let other_workspace_id = personal_workspace_id(owner(&pg).await);
    let flow = Flow::new("flyte registry");
    pg.save_flow_in_workspace(workspace_id, &flow, Some(user_id))
        .await
        .unwrap();
    let trace_id = Uuid::now_v7();
    let node_id = Uuid::now_v7();
    let run_id = format!("flyte-{}", Uuid::now_v7());
    let now = chrono::Utc::now();
    let run = NewFlyteRun {
        workspace_id,
        flow_id: flow.id,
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
        pg.begin_flyte_run(run.clone()).await.unwrap(),
        FlyteRunCreateOutcome::Created
    );
    assert!(matches!(
        pg.begin_flyte_run(run.clone()).await.unwrap(),
        FlyteRunCreateOutcome::Existing(_)
    ));
    let mut changed = run;
    changed.input_hash = "different-input".into();
    assert_eq!(
        pg.begin_flyte_run(changed).await.unwrap(),
        FlyteRunCreateOutcome::Conflict
    );
    assert!(pg
        .flyte_run_in_workspace(other_workspace_id, &run_id)
        .await
        .unwrap()
        .is_none());
    assert!(pg
        .update_flyte_run(FlyteRunUpdate {
            workspace_id,
            flow_id: flow.id,
            trace_id,
            node_id,
            status: FlyteRunState::Succeeded,
            phase: "ACTION_PHASE_SUCCEEDED",
            output_uri: Some("s3://result"),
        })
        .await
        .unwrap());
    assert!(pg
        .update_flyte_run(FlyteRunUpdate {
            workspace_id,
            flow_id: flow.id,
            trace_id,
            node_id,
            status: FlyteRunState::Running,
            phase: "ACTION_PHASE_RUNNING",
            output_uri: None,
        })
        .await
        .unwrap());
    let record = pg
        .flyte_run_in_workspace(workspace_id, &run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.status, FlyteRunState::Succeeded);
    assert_eq!(record.phase.as_deref(), Some("ACTION_PHASE_SUCCEEDED"));
    assert_eq!(record.output_uri.as_deref(), Some("s3://result"));
}

#[tokio::test]
async fn workspace_repository_scopes_flows_hooks_vault_and_members() {
    let pg = pg_or_skip!();
    let alice = owner(&pg).await;
    let bob = owner(&pg).await;
    let (alice_ws, bob_ws) = (personal_workspace_id(alice), personal_workspace_id(bob));

    let mut flow = Flow::new("alice flow");
    pg.save_flow_in_workspace(alice_ws, &flow, Some(alice))
        .await
        .unwrap();
    pg.deploy_flow_in_workspace(
        alice_ws,
        flow.id,
        Some(alice),
        &flow,
        &[route("POST", "/", "n1")],
    )
    .await
    .unwrap();
    let run = pg
        .record_start(flow.id, Uuid::now_v7(), Uuid::now_v7())
        .await
        .unwrap();

    // Another workspace can neither read nor change the flow, even by id.
    flow.name = "hijacked".to_string();
    assert!(matches!(
        pg.save_flow_in_workspace(bob_ws, &flow, Some(bob)).await,
        Err(StorageError::FlowNotFound(_))
    ));
    assert!(pg.get_flow_in_workspace(bob_ws, flow.id).await.is_err());
    assert!(pg.delete_flow_in_workspace(bob_ws, flow.id).await.is_err());
    assert!(pg
        .deploy_flow_in_workspace(
            bob_ws,
            flow.id,
            Some(bob),
            &flow,
            &[route("GET", "/x", "n9")]
        )
        .await
        .is_err());
    assert!(pg
        .undeploy_flow_in_workspace(bob_ws, flow.id)
        .await
        .is_err());
    assert!(pg
        .get_history_in_workspace(bob_ws, flow.id, 10)
        .await
        .is_err());
    assert!(pg
        .get_deployment_in_workspace(bob_ws, flow.id)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        pg.get_flow_in_workspace(alice_ws, flow.id)
            .await
            .unwrap()
            .name,
        "alice flow"
    );
    assert_eq!(pg.get_flow_workspace(flow.id).await.unwrap(), alice_ws);
    assert_eq!(
        pg.find_hook_route_scoped(flow.id, "POST", "/")
            .await
            .unwrap(),
        matched(alice_ws, Some(alice), "n1")
    );
    let history = pg
        .get_history_in_workspace(alice_ws, flow.id, 10)
        .await
        .unwrap();
    assert_eq!(history.iter().map(|h| h.id).collect::<Vec<_>>(), vec![run]);

    // A shared-workspace hook resolves to its actual workspace.
    let team = pg.create_workspace(alice, "team").await.unwrap();
    let shared = Flow::new("shared");
    pg.save_flow_in_workspace(team.id, &shared, Some(alice))
        .await
        .unwrap();
    pg.deploy_flow_in_workspace(
        team.id,
        shared.id,
        Some(alice),
        &shared,
        &[route("POST", "/", "n2")],
    )
    .await
    .unwrap();
    let hit = pg
        .find_hook_route_scoped(shared.id, "POST", "/")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((hit.workspace_id, hit.user_id), (team.id, Some(alice)));

    // Vault: same key, separate workspaces; foreign workspaces see nothing.
    let vault = PgCredentialVault::new(pg.pool().clone(), "test-vault-secret");
    vault
        .store_in_workspace(team.id, "k", "team-secret", Some(alice))
        .await
        .unwrap();
    vault
        .store_in_workspace(alice_ws, "k", "personal-secret", Some(alice))
        .await
        .unwrap();
    assert_eq!(
        vault.retrieve_in_workspace(team.id, "k").await.unwrap(),
        "team-secret"
    );
    assert_eq!(
        vault.retrieve_in_workspace(alice_ws, "k").await.unwrap(),
        "personal-secret"
    );
    assert!(vault.retrieve_in_workspace(bob_ws, "k").await.is_err());
    assert!(vault
        .list_keys_in_workspace(bob_ws)
        .await
        .unwrap()
        .is_empty());
    vault.delete_in_workspace(bob_ws, "k").await.unwrap();
    assert_eq!(
        vault.retrieve_in_workspace(team.id, "k").await.unwrap(),
        "team-secret"
    );

    // Membership: roles, duplicate add, final owner protected.
    pg.add_workspace_member(team.id, bob, WorkspaceRole::Viewer)
        .await
        .unwrap();
    assert!(matches!(
        pg.add_workspace_member(team.id, bob, WorkspaceRole::Editor)
            .await,
        Err(StorageError::Conflict(_))
    ));
    assert_eq!(
        pg.get_workspace_role(team.id, bob).await.unwrap(),
        Some(WorkspaceRole::Viewer)
    );
    assert!(matches!(
        pg.remove_workspace_member(team.id, alice).await,
        Err(StorageError::Conflict(_))
    ));
    pg.remove_workspace_member(team.id, bob).await.unwrap();
    assert_eq!(pg.get_workspace_role(team.id, bob).await.unwrap(), None);
    assert!(pg
        .list_workspaces_for_user(alice)
        .await
        .unwrap()
        .iter()
        .any(|m| m.id == team.id && m.role == WorkspaceRole::Owner));

    // Deleting through the owning workspace retires deployment and routes.
    pg.delete_flow_in_workspace(alice_ws, flow.id)
        .await
        .unwrap();
    assert_eq!(
        pg.find_hook_route_scoped(flow.id, "POST", "/")
            .await
            .unwrap(),
        None
    );
    assert!(pg
        .get_deployment_in_workspace(alice_ws, flow.id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn workspace_repository_registration_and_oidc_are_atomic() {
    let pg = pg_or_skip!();
    let alice = owner(&pg).await;
    let email = pg.get_user_by_id(alice).await.unwrap().email;

    // A duplicate email rolls back the user and the personal workspace.
    let dup = Uuid::now_v7();
    assert!(pg
        .create_user(&UserRecord {
            id: dup,
            email,
            username: format!("u{}", dup.simple()),
            password_hash: "x".to_string(),
            roles: vec!["user".to_string()],
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        })
        .await
        .is_err());
    assert!(pg.get_user_by_id(dup).await.is_err());
    assert_eq!(
        pg.get_workspace_role(personal_workspace_id(dup), dup)
            .await
            .unwrap(),
        None
    );

    let issuer = format!("https://idp.example/{}", Uuid::now_v7());
    let user = pg
        .create_oidc_user(
            &issuer,
            "sub-1",
            &format!("{}@sso.example.com", Uuid::now_v7()),
        )
        .await
        .unwrap();
    assert!(user.username.starts_with("oidc-") && user.username.len() == 69);
    assert_eq!(pg.get_user_by_id(user.id).await.unwrap().password_hash, "");
    assert_eq!(
        pg.get_workspace_role(personal_workspace_id(user.id), user.id)
            .await
            .unwrap(),
        Some(WorkspaceRole::Owner)
    );
    assert_eq!(
        pg.get_user_by_oidc_identity(&issuer, "sub-1")
            .await
            .unwrap()
            .map(|u| u.id),
        Some(user.id)
    );
    // Same identity again, or an existing email, is a conflict (no implicit link).
    assert!(matches!(
        pg.create_oidc_user(&issuer, "sub-1", "fresh@sso.example.com")
            .await,
        Err(StorageError::Conflict(_))
    ));
    let alice_email = pg.get_user_by_id(alice).await.unwrap().email;
    assert!(matches!(
        pg.create_oidc_user(&issuer, "sub-2", &alice_email).await,
        Err(StorageError::Conflict(_))
    ));
    assert_eq!(
        pg.get_oidc_groups(&issuer, "sub-1").await.unwrap(),
        Some(vec![])
    );
    let groups = vec!["eng".to_owned(), "ops".to_owned()];
    pg.record_oidc_groups(&issuer, "sub-1", &groups, chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(
        pg.get_oidc_groups(&issuer, "sub-1").await.unwrap(),
        Some(groups)
    );
    assert_eq!(pg.get_oidc_groups(&issuer, "nobody").await.unwrap(), None);
    pg.link_oidc_identity(alice, &issuer, "sub-2")
        .await
        .unwrap();
    assert!(matches!(
        pg.link_oidc_identity(user.id, &issuer, "sub-2").await,
        Err(StorageError::Conflict(_))
    ));
}
#[tokio::test]
async fn workspace_repository_concurrent_owner_removal() {
    let pg = pg_or_skip!();
    let (alice, bob) = (owner(&pg).await, owner(&pg).await);
    let team = pg
        .create_workspace(alice, &format!("team-{}", Uuid::now_v7()))
        .await
        .unwrap();
    pg.add_workspace_member(team.id, bob, WorkspaceRole::Owner)
        .await
        .unwrap();

    let (alice_removed, bob_removed) = tokio::join!(
        pg.remove_workspace_member(team.id, alice),
        pg.remove_workspace_member(team.id, bob),
    );
    assert_ne!(alice_removed.is_ok(), bob_removed.is_ok());
    let alice_is_owner =
        pg.get_workspace_role(team.id, alice).await.unwrap() == Some(WorkspaceRole::Owner);
    let bob_is_owner =
        pg.get_workspace_role(team.id, bob).await.unwrap() == Some(WorkspaceRole::Owner);
    assert_eq!(usize::from(alice_is_owner) + usize::from(bob_is_owner), 1);
}

#[tokio::test]
async fn oidc_attempt_single_use() {
    let pg = pg_or_skip!();
    let link_user_id = owner(&pg).await;
    let now = chrono::Utc::now();
    let state_hash = Uuid::now_v7().to_string();
    pg.create_oidc_attempt(
        &state_hash,
        "nonce",
        "verifier",
        Some(link_user_id),
        "/flow/example",
        now + chrono::Duration::minutes(5),
    )
    .await
    .unwrap();

    let attempt = pg
        .consume_oidc_attempt(&state_hash, now)
        .await
        .unwrap()
        .expect("live attempt is consumed");
    assert_eq!(attempt.link_user_id, Some(link_user_id));
    assert_eq!(attempt.nonce, "nonce");
    assert!(pg
        .consume_oidc_attempt(&state_hash, now)
        .await
        .unwrap()
        .is_none());

    let expired_hash = Uuid::now_v7().to_string();
    pg.create_oidc_attempt(
        &expired_hash,
        "expired-nonce",
        "expired-verifier",
        Some(link_user_id),
        "/",
        now - chrono::Duration::seconds(1),
    )
    .await
    .unwrap();
    assert!(pg
        .consume_oidc_attempt(&expired_hash, now)
        .await
        .unwrap()
        .is_none());
}

/// Backfills a pre-workspace (V5) schema in a scratch schema, so the shared
/// test schema stays untouched.
#[tokio::test]
async fn migration_v6_backfill_assigns_workspaces_and_preserves_data() {
    let Ok(url) = std::env::var("Z8_TEST_POSTGRES_URL") else {
        eprintln!("skipped: Z8_TEST_POSTGRES_URL is not set");
        return;
    };
    let database = url
        .rsplit('/')
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("");
    assert!(database.contains("test"), "refusing to touch '{database}'");

    let admin = sqlx::PgPool::connect(&url).await.expect("connect");
    sqlx::raw_sql("DROP SCHEMA IF EXISTS v6_backfill CASCADE; CREATE SCHEMA v6_backfill;")
        .execute(&admin)
        .await
        .unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("SET search_path TO v6_backfill")
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap();
    for sql in [
        PG_MIGRATION_V1,
        PG_MIGRATION_V2,
        PG_MIGRATION_V3,
        PG_MIGRATION_V4,
        PG_MIGRATION_V5,
    ] {
        sqlx::raw_sql(sql).execute(&pool).await.unwrap();
    }
    for v in 1..=5 {
        sqlx::query("INSERT INTO schema_migrations (version, applied_at) VALUES ($1, NOW())")
            .bind(v)
            .execute(&pool)
            .await
            .unwrap();
    }

    let u1 = Uuid::now_v7().to_string();
    let u2 = Uuid::now_v7().to_string();
    let (f1, f2, f3) = (
        Uuid::now_v7().to_string(),
        Uuid::now_v7().to_string(),
        Uuid::now_v7().to_string(),
    );
    let missing = Uuid::now_v7().to_string();
    for (id, name) in [(&u1, "alice"), (&u2, "bob")] {
        sqlx::query("INSERT INTO users (id, email, username, password_hash, roles, created_at, updated_at) VALUES ($1, $2, $3, $4, 'user', NOW(), NOW())")
            .bind(id).bind(format!("{name}@example.com")).bind(name).bind(format!("hash-{name}"))
            .execute(&pool).await.unwrap();
    }
    for (id, owner) in [(&f1, Some(&u1)), (&f2, Some(&u2)), (&f3, None)] {
        sqlx::query("INSERT INTO flows (id, name, data, created_at, updated_at, user_id) VALUES ($1, 'n', $2, NOW(), NOW(), $3)")
            .bind(id).bind(serde_json::json!({ "marker": id })).bind(owner)
            .execute(&pool).await.unwrap();
    }
    sqlx::query("INSERT INTO executions (id, flow_id, trace_id, status, started_at, node_logs) VALUES ('e1', $1, 'tr', 'completed', NOW(), '{\"a\":1}')")
        .bind(&f1).execute(&pool).await.unwrap();
    for (owner, byte) in [(&u1, 1u8), (&u2, 2)] {
        sqlx::query("INSERT INTO credentials (user_id, key, encrypted_value, nonce, created_at, updated_at) VALUES ($1, 'k', $2, $3, NOW(), NOW())")
            .bind(owner).bind(vec![byte, 0xff, 0x00, byte]).bind(vec![byte; 12])
            .execute(&pool).await.unwrap();
    }
    sqlx::query("INSERT INTO connections (id, user_id, name, conn_type, encrypted_data, nonce, created_at, updated_at) VALUES ('c1', $1, 'db', 'pg', $2, $3, NOW(), NOW())")
        .bind(&u1).bind(vec![9u8, 8, 7]).bind(vec![5u8; 12]).execute(&pool).await.unwrap();
    for (flow, owner, method) in [
        (&f1, &u1, "POST"),      // consistent: survives
        (&f2, &u1, "POST"),      // route owner != flow owner
        (&f2, &u2, "GET"),       // deployment owner != flow owner
        (&f3, &u1, "POST"),      // ownerless flow
        (&missing, &u1, "POST"), // no parent flow
    ] {
        sqlx::query("INSERT INTO hook_routes (flow_id, user_id, method, path, node_id, node_type, created_at) VALUES ($1, $2, $3, '/', 'n1', 'webhook-trigger', NOW())")
            .bind(flow).bind(owner).bind(method).execute(&pool).await.unwrap();
    }
    for (flow, owner) in [(&f1, &u1), (&f2, &u1), (&f3, &u1), (&missing, &u2)] {
        sqlx::query("INSERT INTO flow_deployments (flow_id, user_id, snapshot, deployed_at) VALUES ($1, $2, $3, NOW())")
            .bind(flow).bind(owner).bind(serde_json::json!({ "snapshot": flow }))
            .execute(&pool).await.unwrap();
    }
    let text = |sql: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<String>>(sqlx::AssertSqlSafe(sql))
                .fetch_one(&pool)
                .await
                .unwrap()
                .unwrap_or_else(|| "<null>".to_string())
        }
    };
    let snapshots = "SELECT string_agg(snapshot::text, '|' ORDER BY flow_id) FROM flow_deployments";
    let flows = "SELECT string_agg(data::text, '|' ORDER BY id) FROM flows";
    let (snapshots_before, flows_before) = (text(snapshots.into()).await, text(flows.into()).await);

    z8run_storage::migration::run_pg_migrations(&pool)
        .await
        .unwrap();

    let p = |u: &str| personal_workspace_id(Uuid::parse_str(u).unwrap()).to_string();
    let q = |o: &str| {
        uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_OID,
            format!("z8run:orphan:{o}").as_bytes(),
        )
        .to_string()
    };
    let ws = |table: &str, key: &str, id: &str| {
        text(format!(
            "SELECT workspace_id FROM {table} WHERE {key} = '{id}'"
        ))
    };

    assert_eq!(
        text("SELECT COUNT(*)::text FROM workspace_members".into()).await,
        "2"
    );
    assert_eq!(ws("flows", "id", &f1).await, p(&u1));
    assert_eq!(ws("flows", "id", &f2).await, p(&u2));
    assert_eq!(ws("flows", "id", &f3).await, q("null"));
    assert_eq!(
        text(format!(
            "SELECT COUNT(*)::text FROM workspace_members WHERE workspace_id = '{}'",
            q("null")
        ))
        .await,
        "0"
    );
    assert_eq!(text(flows.into()).await, flows_before);
    assert_eq!(
        text("SELECT node_logs::text FROM executions WHERE id = 'e1'".into()).await,
        r#"{"a": 1}"#
    );
    assert_eq!(ws("credentials", "user_id", &u2).await, p(&u2));
    assert_eq!(
        text(format!("SELECT encode(encrypted_value, 'hex') || encode(nonce, 'hex') FROM credentials WHERE workspace_id = '{}' AND key = 'k'", p(&u2))).await,
        format!("02ff0002{}", "02".repeat(12))
    );
    assert_eq!(
        text("SELECT encode(encrypted_data, 'hex') FROM connections WHERE id = 'c1'".into()).await,
        "090807"
    );
    assert_eq!(ws("connections", "id", "c1").await, p(&u1));

    assert_eq!(
        text("SELECT COUNT(*)::text FROM hook_routes".into()).await,
        "1"
    );
    assert_eq!(text("SELECT flow_id FROM hook_routes".into()).await, f1);
    assert_eq!(
        text(snapshots.into()).await,
        snapshots_before,
        "no snapshot is deleted or rewritten"
    );
    assert_eq!(ws("flow_deployments", "flow_id", &f1).await, p(&u1));
    assert_eq!(ws("flow_deployments", "flow_id", &f2).await, q(&u1));
    assert_eq!(ws("flow_deployments", "flow_id", &f3).await, q(&u1));
    assert_eq!(ws("flow_deployments", "flow_id", &missing).await, q(&u2));

    // Hash intact, column nullable, uniqueness rebuilt per workspace.
    assert_eq!(
        text("SELECT password_hash FROM users WHERE username = 'alice'".into()).await,
        "hash-alice"
    );
    sqlx::query("INSERT INTO users (id, email, username, password_hash, roles, created_at, updated_at) VALUES ('o', 'o@x', 'o', NULL, 'user', NOW(), NOW())")
        .execute(&pool).await.unwrap();
    assert!(sqlx::query("INSERT INTO credentials (workspace_id, user_id, key, encrypted_value, nonce, created_at, updated_at) VALUES ($1, NULL, 'k', '\\x00', '\\x00', NOW(), NOW())")
        .bind(p(&u2)).execute(&pool).await.is_err(), "(workspace_id, key) is unique");
    assert!(sqlx::query("INSERT INTO credentials (workspace_id, user_id, key, encrypted_value, nonce, created_at, updated_at) VALUES ($1, NULL, 'k2', '\\x00', '\\x00', NOW(), NOW())")
        .bind(q("no-such-workspace")).execute(&pool).await.is_err(), "workspace FK");

    // Version recorded once; a second run is a no-op.
    assert_eq!(
        text("SELECT COUNT(*)::text FROM schema_migrations WHERE version = 6".into()).await,
        "1"
    );
    assert_eq!(
        text("SELECT COUNT(*)::text FROM schema_migrations WHERE version = 7".into()).await,
        "1"
    );
    assert_eq!(
        text("SELECT COUNT(*)::text FROM deployment_revisions".into()).await,
        "4"
    );
    assert_eq!(
        text("SELECT COUNT(*)::text FROM flow_deployments WHERE revision_id IS NOT NULL".into())
            .await,
        "4"
    );
    let workspaces = text("SELECT COUNT(*)::text FROM workspaces".into()).await;
    z8run_storage::migration::run_pg_migrations(&pool)
        .await
        .unwrap();
    assert_eq!(
        text("SELECT COUNT(*)::text FROM workspaces".into()).await,
        workspaces
    );
    assert_eq!(
        text("SELECT COUNT(*)::text FROM schema_migrations WHERE version = 6".into()).await,
        "1"
    );
    assert_eq!(
        text("SELECT COUNT(*)::text FROM schema_migrations WHERE version = 7".into()).await,
        "1"
    );
    assert_eq!(
        text("SELECT COUNT(*)::text FROM deployment_revisions".into()).await,
        "4"
    );

    sqlx::raw_sql("DROP SCHEMA v6_backfill CASCADE")
        .execute(&admin)
        .await
        .unwrap();
}

#[tokio::test]
async fn immutable_revision_survives_redeploy_and_undeploy() {
    let pg = pg_or_skip!();
    let owner = owner(&pg).await;
    let workspace_id = personal_workspace_id(owner);
    let flow = Flow::new("live flow");
    pg.save_flow_in_workspace(workspace_id, &flow, Some(owner))
        .await
        .unwrap();
    let first = Flow::new("revision one");
    let revision_one = pg
        .deploy_flow_in_workspace(
            workspace_id,
            flow.id,
            Some(owner),
            &first,
            &[route("POST", "/", "trigger")],
        )
        .await
        .unwrap();
    let second = Flow::new("revision two");
    let revision_two = pg
        .deploy_flow_in_workspace(
            workspace_id,
            flow.id,
            Some(owner),
            &second,
            &[route("POST", "/", "trigger")],
        )
        .await
        .unwrap();
    assert_ne!(revision_one, revision_two);
    assert_eq!(
        pg.get_deployment_revision_in_workspace(workspace_id, flow.id, revision_one)
            .await
            .unwrap()
            .unwrap()
            .name,
        "revision one"
    );
    assert_eq!(
        pg.get_deployment_in_workspace(workspace_id, flow.id)
            .await
            .unwrap()
            .unwrap()
            .name,
        "revision two"
    );
    assert!(pg
        .get_deployment_revision_in_workspace(Uuid::now_v7(), flow.id, revision_one)
        .await
        .unwrap()
        .is_none());

    let binding_id = Uuid::now_v7();
    let first_key = Uuid::now_v7();
    pg.create_integration_binding(
        workspace_id,
        "sample",
        &format!("tenant-{binding_id}"),
        "queue",
        "source-v1",
        flow.id,
        revision_one,
        binding_id,
        first_key,
    )
    .await
    .unwrap();
    let next_key = Uuid::now_v7();
    assert_eq!(
        pg.rotate_integration_binding_key(workspace_id, "sample", binding_id, next_key)
            .await
            .unwrap(),
        first_key
    );
    pg.retire_integration_binding_key(workspace_id, "sample", binding_id, first_key)
        .await
        .unwrap();

    pg.undeploy_flow_in_workspace(workspace_id, flow.id)
        .await
        .unwrap();
    assert!(pg
        .get_deployment_in_workspace(workspace_id, flow.id)
        .await
        .unwrap()
        .is_none());
    assert!(pg
        .get_deployment_revision_in_workspace(workspace_id, flow.id, revision_two)
        .await
        .unwrap()
        .is_some());
}

/// Workspace + active binding + first key for a fresh owner.
async fn bound_source(pg: &PgStorage, tenant: &str, source_ref: &str) -> (Uuid, Uuid, Uuid) {
    let owner = owner(pg).await;
    let workspace_id = personal_workspace_id(owner);
    let flow = Flow::new("bound");
    pg.save_flow_in_workspace(workspace_id, &flow, Some(owner))
        .await
        .unwrap();
    let revision = pg
        .deploy_flow_in_workspace(
            workspace_id,
            flow.id,
            Some(owner),
            &flow,
            &[route("POST", "/", "trigger")],
        )
        .await
        .unwrap();
    let (binding, key) = (Uuid::now_v7(), Uuid::now_v7());
    pg.create_integration_binding(
        workspace_id,
        "sample",
        tenant,
        "queue",
        source_ref,
        flow.id,
        revision,
        binding,
        key,
    )
    .await
    .unwrap();
    (workspace_id, binding, key)
}

#[allow(clippy::too_many_arguments)]
async fn record(
    pg: &PgStorage,
    binding: Uuid,
    key: Uuid,
    nonce: &str,
    event_id: &str,
    hash: u8,
    source_ref: &str,
    now: chrono::DateTime<chrono::Utc>,
    max_pending: usize,
) -> IntegrationReceiptOutcome {
    pg.record_integration_event(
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

/// One test: claims are global, so concurrent tests would steal each other's runs.
#[tokio::test]
async fn integration_receipt_queue_lease_and_concurrency() {
    use IntegrationReceiptOutcome as O;
    let pg = pg_or_skip!();
    let suffix = Uuid::now_v7().simple().to_string();
    let (workspace, binding, key) = bound_source(&pg, &format!("t-{suffix}"), "source-a").await;
    let (_, other_binding, other_key) = bound_source(&pg, &format!("u-{suffix}"), "source-b").await;
    let t0 = chrono::Utc::now();
    let secs = chrono::Duration::seconds;

    // Context scopes the key to the binding.
    let ctx = pg
        .integration_ingress_context(binding, key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ctx.workspace_id, workspace);
    assert_eq!(ctx.key_state, Some(IntegrationKeyState::Active));
    assert_eq!(
        pg.integration_ingress_context(binding, other_key)
            .await
            .unwrap()
            .unwrap()
            .key_state,
        None
    );

    // Idempotency and nonce semantics.
    let O::Queued(run_a) = record(&pg, binding, key, "n1", "e1", 1, "source-a", t0, 10).await
    else {
        panic!("expected queued");
    };
    assert_eq!(
        record(&pg, binding, key, "n2", "e1", 1, "source-a", t0, 10).await,
        O::Duplicate(run_a)
    );
    assert_eq!(
        record(&pg, binding, key, "n2", "e1", 1, "source-a", t0, 10).await,
        O::NonceReplay
    );
    assert_eq!(
        record(&pg, binding, key, "n3", "e1", 2, "source-a", t0, 10).await,
        O::Conflict
    );
    assert_eq!(
        record(&pg, binding, key, "n3", "e9", 9, "source-a", t0, 10).await,
        O::NonceReplay
    );
    assert!(matches!(
        record(
            &pg,
            other_binding,
            other_key,
            "n1",
            "e1",
            1,
            "source-b",
            t0,
            10
        )
        .await,
        O::Queued(_)
    ));
    assert_eq!(
        record(&pg, binding, key, "n4", "e2", 1, "nope", t0, 10).await,
        O::SourceMismatch
    );
    assert_eq!(
        record(&pg, binding, other_key, "n4", "e2", 1, "source-a", t0, 10).await,
        O::KeyUnavailable
    );
    assert_eq!(
        record(&pg, Uuid::now_v7(), key, "n4", "e2", 1, "source-a", t0, 10).await,
        O::BindingNotFound
    );
    assert!(matches!(
        record(&pg, binding, key, "n4", "e2", 1, "source-a", t0, 10).await,
        O::Queued(_)
    ));
    assert!(matches!(
        record(
            &pg,
            binding,
            key,
            "n1",
            "e3",
            1,
            "source-a",
            t0 + secs(601),
            10
        )
        .await,
        O::Queued(_)
    ));

    // Drain everything queued so far, then walk the lease lifecycle.
    while pg
        .claim_integration_run("drain", t0, t0 + secs(86_400))
        .await
        .unwrap()
        .is_some()
    {}
    let (_, lease_binding, lease_key) = bound_source(&pg, &format!("l-{suffix}"), "source-l").await;
    let mut runs = Vec::new();
    for (i, event) in ["x1", "x2", "x3"].iter().enumerate() {
        let O::Queued(run) = record(
            &pg,
            lease_binding,
            lease_key,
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
    let lease_workspace = pg
        .integration_ingress_context(lease_binding, lease_key)
        .await
        .unwrap()
        .unwrap()
        .workspace_id;
    let claim = pg
        .claim_integration_run("w1", t0, t0 + secs(60))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.run_id, runs[0]);
    assert_eq!(claim.event_body, serde_json::json!({"event_id": "x1"}));
    let second = pg
        .claim_integration_run("w2", t0, t0 + secs(60))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.run_id, runs[1]);
    assert!(!pg
        .refresh_integration_run_lease(runs[0], "w2", t0, t0 + secs(60))
        .await
        .unwrap());
    assert!(pg
        .refresh_integration_run_lease(runs[0], "w1", t0 + secs(30), t0 + secs(90))
        .await
        .unwrap());
    assert!(!pg
        .complete_integration_run(runs[0], "w2", IntegrationRunState::Completed, t0, None, t0)
        .await
        .unwrap());
    assert!(!pg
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
    assert!(pg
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
    assert!(!pg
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
    let expired = t0 + secs(61);
    assert!(!pg
        .refresh_integration_run_lease(runs[1], "w2", expired, expired + secs(60))
        .await
        .unwrap());
    assert!(!pg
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
        pg.recover_expired_integration_runs(expired).await.unwrap(),
        1
    );
    let status = |run| pg.integration_run_status_in_workspace(lease_workspace, run);
    assert_eq!(
        status(runs[1]).await.unwrap().unwrap().status,
        IntegrationRunState::Indeterminate
    );
    assert_eq!(
        status(runs[0]).await.unwrap().unwrap().status,
        IntegrationRunState::Completed
    );
    assert_eq!(
        status(runs[2]).await.unwrap().unwrap().status,
        IntegrationRunState::Queued
    );
    assert!(pg
        .integration_run_status_in_workspace(workspace, runs[0])
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        pg.claim_integration_run("w3", expired, expired + secs(60))
            .await
            .unwrap()
            .unwrap()
            .run_id,
        runs[2]
    );

    // Concurrent same nonce: exactly one winner, the rest replays.
    let (_, c_binding, c_key) = bound_source(&pg, &format!("c-{suffix}"), "source-c").await;
    let tasks: Vec<_> = (0..8)
        .map(|i| {
            let pg = pg.clone();
            tokio::spawn(async move {
                record(
                    &pg,
                    c_binding,
                    c_key,
                    "same",
                    &format!("ev{i}"),
                    1,
                    "source-c",
                    t0,
                    100,
                )
                .await
            })
        })
        .collect();
    let mut outcomes = Vec::new();
    for t in tasks {
        outcomes.push(t.await.unwrap());
    }
    assert_eq!(
        outcomes
            .iter()
            .filter(|o| matches!(o, O::Queued(_)))
            .count(),
        1
    );
    assert_eq!(outcomes.iter().filter(|o| **o == O::NonceReplay).count(), 7);

    // Concurrent same event with fresh nonces: one run, everyone else duplicates it.
    let tasks: Vec<_> = (0..8)
        .map(|i| {
            let pg = pg.clone();
            tokio::spawn(async move {
                record(
                    &pg,
                    c_binding,
                    c_key,
                    &format!("dup{i}"),
                    "same-event",
                    1,
                    "source-c",
                    t0,
                    100,
                )
                .await
            })
        })
        .collect();
    let mut queued = None;
    let mut dups = 0;
    for t in tasks {
        match t.await.unwrap() {
            O::Queued(run) => assert!(queued.replace(run).is_none()),
            O::Duplicate(_) => dups += 1,
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(dups, 7);

    // Capacity is exact under concurrency and refused nonces roll back.
    let (_, q_binding, q_key) = bound_source(&pg, &format!("q-{suffix}"), "source-q").await;
    let tasks: Vec<_> = (0..8)
        .map(|i| {
            let pg = pg.clone();
            tokio::spawn(async move {
                record(
                    &pg,
                    q_binding,
                    q_key,
                    &format!("q{i}"),
                    &format!("qe{i}"),
                    1,
                    "source-q",
                    t0,
                    3,
                )
                .await
            })
        })
        .collect();
    let mut accepted = Vec::new();
    let mut full = Vec::new();
    for (i, t) in tasks.into_iter().enumerate() {
        match t.await.unwrap() {
            O::Queued(_) => accepted.push(i),
            O::QueueFull => full.push(i),
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!((accepted.len(), full.len()), (3, 5));

    // Concurrent claims hand each queued run to exactly one worker.
    let tasks: Vec<_> = (0..8)
        .map(|i| {
            let pg = pg.clone();
            tokio::spawn(async move {
                pg.claim_integration_run(&format!("cw{i}"), t0, t0 + secs(60))
                    .await
                    .unwrap()
            })
        })
        .collect();
    let mut claimed = Vec::new();
    for t in tasks {
        if let Some(c) = t.await.unwrap() {
            claimed.push(c.run_id);
        }
    }
    let unique: std::collections::HashSet<_> = claimed.iter().collect();
    assert_eq!(unique.len(), claimed.len());
    assert!(claimed.len() >= 4);
    while pg
        .claim_integration_run("drain", t0, t0 + secs(86_400))
        .await
        .unwrap()
        .is_some()
    {}

    // A refused (queue-full) nonce stays usable once capacity exists.
    let refused = full[0];
    assert!(matches!(
        record(
            &pg,
            q_binding,
            q_key,
            &format!("q{refused}"),
            &format!("qe{refused}"),
            1,
            "source-q",
            t0,
            3
        )
        .await,
        O::Queued(_)
    ));
}

#[tokio::test]
async fn flow_jobs_claim_once_and_dedupe_concurrent_schedule_ticks() {
    let pg = pg_or_skip!();
    let owner_id = owner(&pg).await;
    let workspace_id = personal_workspace_id(owner_id);
    let flow = Flow::new("flow jobs");
    pg.save_flow_in_workspace(workspace_id, &flow, Some(owner_id))
        .await
        .unwrap();
    let now = chrono::Utc::now();
    let manual_id = Uuid::now_v7();
    pg.enqueue_flow_job(NewFlowJob {
        job_id: manual_id,
        workspace_id,
        flow_id: flow.id,
        snapshot: flow.clone(),
        trigger_node_id: None,
        trigger_payload: None,
        scheduled_at: None,
    })
    .await
    .unwrap();

    let (first, second) = tokio::join!(
        pg.claim_flow_job("worker-a", now, now + chrono::Duration::seconds(60)),
        pg.claim_flow_job("worker-b", now, now + chrono::Duration::seconds(60)),
    );
    let (claim, worker_id) = match (first.unwrap(), second.unwrap()) {
        (Some(claim), None) => (claim, "worker-a"),
        (None, Some(claim)) => (claim, "worker-b"),
        _ => panic!("exactly one worker must claim the job"),
    };
    assert_eq!(claim.job_id, manual_id);
    assert_eq!(claim.trace_id, manual_id);
    let waiting_id = Uuid::now_v7();
    pg.enqueue_flow_job(NewFlowJob {
        job_id: waiting_id,
        workspace_id,
        flow_id: flow.id,
        snapshot: flow.clone(),
        trigger_node_id: None,
        trigger_payload: None,
        scheduled_at: None,
    })
    .await
    .unwrap();
    let waiting_now = chrono::Utc::now();
    let waiting_claim = pg
        .claim_flow_job(
            "wait-worker",
            waiting_now,
            waiting_now + chrono::Duration::seconds(60),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(waiting_claim.job_id, waiting_id);
    assert!(pg
        .suspend_flow_job(
            waiting_id,
            "wait-worker",
            EncryptedFlowCheckpoint {
                ciphertext: vec![1],
                nonce: vec![2],
            },
            waiting_now + chrono::Duration::seconds(5),
            waiting_now,
        )
        .await
        .unwrap());

    let fire_at = chrono::Utc::now() - chrono::Duration::seconds(2);
    let schedule = FlowSchedule {
        workspace_id,
        flow_id: flow.id,
        trigger_node_id: "timer-node".into(),
        trigger_type: "timer".into(),
        snapshot: flow.clone(),
        config: serde_json::json!({"interval": 5000, "unit": "ms"}),
        next_fire_at: fire_at,
    };
    pg.deploy_flow_with_schedules_in_workspace(
        workspace_id,
        flow.id,
        Some(owner_id),
        &flow,
        &[],
        &[schedule],
    )
    .await
    .unwrap();
    let due = pg.due_flow_schedules(chrono::Utc::now()).await.unwrap();
    let schedule = due
        .into_iter()
        .find(|item| item.flow_id == flow.id)
        .unwrap();
    let next = chrono::Utc::now() + chrono::Duration::seconds(5);
    let make_job = |job_id| NewFlowJob {
        job_id,
        workspace_id,
        flow_id: flow.id,
        snapshot: flow.clone(),
        trigger_node_id: Some("timer-node".into()),
        trigger_payload: Some(serde_json::json!({"trigger":"timer"})),
        scheduled_at: Some(fire_at),
    };
    let (first_tick, second_tick) = tokio::join!(
        pg.enqueue_scheduled_flow_job(&schedule, fire_at, next, make_job(Uuid::now_v7())),
        pg.enqueue_scheduled_flow_job(&schedule, fire_at, next, make_job(Uuid::now_v7())),
    );
    assert_eq!(
        u8::from(first_tick.unwrap()) + u8::from(second_tick.unwrap()),
        1
    );
    assert!(!pg
        .flow_job_cancel_requested(claim.job_id, worker_id)
        .await
        .unwrap());
    assert_eq!(
        pg.stop_flow_jobs_in_workspace(workspace_id, flow.id, chrono::Utc::now())
            .await
            .unwrap(),
        3
    );
    assert!(pg
        .flow_job_cancel_requested(claim.job_id, worker_id)
        .await
        .unwrap());
    assert!(pg
        .complete_flow_job(
            claim.job_id,
            worker_id,
            FlowJobState::Completed,
            chrono::Utc::now(),
            None,
            chrono::Utc::now(),
        )
        .await
        .unwrap());
    let status: String = sqlx::query_scalar("SELECT status FROM flow_jobs WHERE job_id = $1")
        .bind(claim.job_id.to_string())
        .fetch_one(pg.pool())
        .await
        .unwrap();
    assert_eq!(status, "stopped");
    let (waiting_status, checkpoint): (String, Option<Vec<u8>>) =
        sqlx::query_as("SELECT status, checkpoint_ciphertext FROM flow_jobs WHERE job_id = $1")
            .bind(waiting_id.to_string())
            .fetch_one(pg.pool())
            .await
            .unwrap();
    assert_eq!(waiting_status, "stopped");
    assert!(checkpoint.is_none());
    assert!(pg
        .get_deployment_in_workspace(workspace_id, flow.id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn group_mapping_reconciliation_matrix() {
    let pg = pg_or_skip!();
    let issuer = format!("https://idp.example/{}", Uuid::now_v7());
    let ws_owner = owner(&pg).await;
    let ws = personal_workspace_id(ws_owner);
    let sso = pg
        .create_oidc_user(
            &issuer,
            "s1",
            &format!("{}@sso.example.com", Uuid::now_v7()),
        )
        .await
        .unwrap()
        .id;
    let role = |u: Uuid| pg.get_workspace_role(ws, u);
    let eng = vec!["eng".to_owned()];

    // (a) a new mapping adds a viewer.
    pg.create_group_mapping(ws, "eng", WorkspaceRole::Viewer, Some(ws_owner))
        .await
        .unwrap();
    pg.reconcile_user_group_memberships(sso, &eng)
        .await
        .unwrap();
    assert_eq!(role(sso).await.unwrap(), Some(WorkspaceRole::Viewer));
    // Duplicate group in the same workspace conflicts.
    assert!(matches!(
        pg.create_group_mapping(ws, "eng", WorkspaceRole::Editor, None)
            .await,
        Err(StorageError::Conflict(_))
    ));

    // (b) a higher mapping upgrades to editor.
    let ops = pg
        .create_group_mapping(ws, "ops", WorkspaceRole::Editor, None)
        .await
        .unwrap();
    let both = vec!["eng".to_owned(), "ops".to_owned()];
    pg.reconcile_user_group_memberships(sso, &both)
        .await
        .unwrap();
    assert_eq!(role(sso).await.unwrap(), Some(WorkspaceRole::Editor));

    // (c) a manual owner is untouched, (d) a manual viewer is not upgraded.
    pg.reconcile_user_group_memberships(ws_owner, &both)
        .await
        .unwrap();
    assert_eq!(role(ws_owner).await.unwrap(), Some(WorkspaceRole::Owner));
    let manual = owner(&pg).await;
    pg.add_workspace_member(ws, manual, WorkspaceRole::Viewer)
        .await
        .unwrap();
    pg.reconcile_user_group_memberships(manual, &both)
        .await
        .unwrap();
    assert_eq!(role(manual).await.unwrap(), Some(WorkspaceRole::Viewer));

    // (e) groups gone: the group-sourced membership is deleted, manual stays.
    pg.reconcile_user_group_memberships(sso, &[]).await.unwrap();
    pg.reconcile_user_group_memberships(manual, &[])
        .await
        .unwrap();
    assert_eq!(role(sso).await.unwrap(), None);
    assert_eq!(role(manual).await.unwrap(), Some(WorkspaceRole::Viewer));

    // Workspace-wide reconcile uses last-seen groups and follows mapping deletes.
    pg.record_oidc_groups(&issuer, "s1", &both, chrono::Utc::now())
        .await
        .unwrap();
    pg.reconcile_workspace_group_memberships(ws).await.unwrap();
    assert_eq!(role(sso).await.unwrap(), Some(WorkspaceRole::Editor));
    pg.delete_group_mapping(ws, ops.id).await.unwrap();
    pg.reconcile_workspace_group_memberships(ws).await.unwrap();
    assert_eq!(role(sso).await.unwrap(), Some(WorkspaceRole::Viewer));
    assert!(matches!(
        pg.delete_group_mapping(ws, ops.id).await,
        Err(StorageError::UserNotFound(_))
    ));
}

#[tokio::test]
async fn workspace_invite_lifecycle() {
    let pg = pg_or_skip!();
    let owner_id = owner(&pg).await;
    let ws = personal_workspace_id(owner_id);
    let (a, a_email) = {
        let id = owner(&pg).await;
        (id, format!("{id}@example.com"))
    };
    let (b, _b_email) = {
        let id = owner(&pg).await;
        (id, format!("{id}@example.com"))
    };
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
    pg.create_workspace_invite(mk(&format!("exp{h}"), None, Some(1), -1))
        .await
        .unwrap();
    assert!(pg
        .get_invite_preview(&format!("exp{h}"), now)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        pg.accept_workspace_invite(&format!("exp{h}"), a, &a_email, now)
            .await
            .unwrap(),
        InviteAcceptOutcome::Invalid
    );

    // Revoke.
    let rev = pg
        .create_workspace_invite(mk(&format!("rev{h}"), None, Some(1), 1))
        .await
        .unwrap();
    assert!(pg.revoke_workspace_invite(ws, rev.id, now).await.unwrap());
    assert!(!pg.revoke_workspace_invite(ws, rev.id, now).await.unwrap());
    assert_eq!(
        pg.accept_workspace_invite(&format!("rev{h}"), a, &a_email, now)
            .await
            .unwrap(),
        InviteAcceptOutcome::Invalid
    );

    // max_uses exhaustion with two users.
    let one = format!("one{h}");
    pg.create_workspace_invite(mk(&one, None, Some(1), 1))
        .await
        .unwrap();
    assert!(pg.get_invite_preview(&one, now).await.unwrap().is_some());
    assert_eq!(
        pg.accept_workspace_invite(&one, a, &a_email, now)
            .await
            .unwrap(),
        InviteAcceptOutcome::Accepted {
            workspace_id: ws,
            role: WorkspaceRole::Editor
        }
    );
    assert_eq!(
        pg.get_workspace_role(ws, a).await.unwrap(),
        Some(WorkspaceRole::Editor)
    );
    assert_eq!(
        pg.accept_workspace_invite(&one, b, &_b_email, now)
            .await
            .unwrap(),
        InviteAcceptOutcome::Invalid
    );
    assert_eq!(pg.get_workspace_role(ws, b).await.unwrap(), None);

    // Email pinning is case-insensitive; a mismatch consumes nothing.
    let pinned = format!("pin{h}");
    pg.create_workspace_invite(mk(&pinned, Some(&_b_email.to_uppercase()), Some(1), 1))
        .await
        .unwrap();
    assert_eq!(
        pg.accept_workspace_invite(&pinned, owner_id, "x@example.com", now)
            .await
            .unwrap(),
        InviteAcceptOutcome::EmailMismatch
    );
    assert!(matches!(
        pg.accept_workspace_invite(&pinned, b, &_b_email, now)
            .await
            .unwrap(),
        InviteAcceptOutcome::Accepted { .. }
    ));

    // Already a member does not consume a use.
    let multi = format!("multi{h}");
    pg.create_workspace_invite(mk(&multi, None, Some(2), 1))
        .await
        .unwrap();
    assert_eq!(
        pg.accept_workspace_invite(&multi, a, &a_email, now)
            .await
            .unwrap(),
        InviteAcceptOutcome::AlreadyMember
    );
    let listed = pg.list_workspace_invites(ws).await.unwrap();
    let m = listed.iter().find(|i| i.max_uses == Some(2)).unwrap();
    assert_eq!(m.uses_count, 0);

    // Members list shows owner first with source.
    let members = pg.list_workspace_members(ws).await.unwrap();
    assert_eq!(members[0].user_id, owner_id);
    assert_eq!(members[0].role, WorkspaceRole::Owner);
    assert!(members
        .iter()
        .any(|m| m.user_id == a && m.role == WorkspaceRole::Editor));
}
#[tokio::test]
async fn openapi_spec_library_is_workspace_scoped() {
    let pg = pg_or_skip!();
    let owner_id = owner(&pg).await;
    let other_owner = owner(&pg).await;
    let workspace = personal_workspace_id(owner_id);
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
        created_by: Some(owner_id),
    };
    let saved = pg.create_openapi_spec(new_spec.clone()).await.unwrap();
    assert_eq!(saved.title, "Pets");
    assert_eq!(
        pg.get_openapi_spec(workspace, saved.id).await.unwrap(),
        Some(spec.clone())
    );
    let listed = pg.list_openapi_specs(workspace).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, saved.id);
    assert_eq!(listed[0].name, saved.name);
    assert_eq!(listed[0].title, saved.title);
    assert_eq!(listed[0].spec_version, saved.spec_version);
    assert_eq!(
        listed[0].created_at.timestamp_micros(),
        saved.created_at.timestamp_micros()
    );
    assert!(pg
        .list_openapi_specs(other_workspace)
        .await
        .unwrap()
        .is_empty());
    assert!(pg
        .get_openapi_spec(other_workspace, saved.id)
        .await
        .unwrap()
        .is_none());
    assert!(!pg
        .delete_openapi_spec(other_workspace, saved.id)
        .await
        .unwrap());
    assert!(matches!(
        pg.create_openapi_spec(NewOpenApiSpec {
            title: "Duplicate".into(),
            spec_version: "2".into(),
            sha256: "b".repeat(64),
            ..new_spec.clone()
        })
        .await,
        Err(StorageError::Conflict(_))
    ));
    assert!(pg.delete_openapi_spec(workspace, saved.id).await.unwrap());
    assert!(pg.list_openapi_specs(workspace).await.unwrap().is_empty());
    assert!(pg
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
async fn resonate_bindings_and_replay_nonces_are_workspace_scoped() {
    let pg = pg_or_skip!();
    let owner_id = owner(&pg).await;
    let other_owner_id = owner(&pg).await;
    let workspace_id = personal_workspace_id(owner_id);
    let other_workspace = personal_workspace_id(other_owner_id);
    let flow = Flow::new("Resonate storage");
    pg.save_flow_in_workspace(workspace_id, &flow, Some(owner_id))
        .await
        .unwrap();
    let promise_id = format!(
        "z8/{workspace_id}/{}/{}/{}",
        flow.id,
        Uuid::now_v7(),
        Uuid::now_v7()
    );
    let binding = ResonatePromiseBinding {
        workspace_id,
        promise_id: promise_id.clone(),
        server_url: "http://resonate.example/".into(),
        vault_key: "resonate-token".into(),
        flow_id: flow.id,
        parent_promise_id: None,
        function: Some("approval".into()),
        group: Some("workers".into()),
        request_hash: Some("a".repeat(64)),
        settlement_state: None,
        settlement_hash: None,
    };

    assert!(pg.bind_resonate_promise(binding.clone()).await.unwrap());
    assert!(!pg.bind_resonate_promise(binding.clone()).await.unwrap());
    let mut changed = binding;
    changed.request_hash = Some("b".repeat(64));
    assert!(matches!(
        pg.bind_resonate_promise(changed).await,
        Err(StorageError::Conflict(_))
    ));
    assert!(pg
        .get_resonate_promise_in_workspace(other_workspace, &promise_id)
        .await
        .unwrap()
        .is_none());

    pg.reserve_resonate_settlement(workspace_id, &promise_id, "resolved", "result-hash")
        .await
        .unwrap();
    pg.reserve_resonate_settlement(workspace_id, &promise_id, "resolved", "result-hash")
        .await
        .unwrap();
    assert!(matches!(
        pg.reserve_resonate_settlement(workspace_id, &promise_id, "rejected", "other-hash")
            .await,
        Err(StorageError::Conflict(_))
    ));

    let now = chrono::Utc::now();
    let expires_at = now + chrono::Duration::seconds(300);
    assert!(pg
        .consume_resonate_callback_nonce(workspace_id, "nonce-1234567890ab", expires_at, now)
        .await
        .unwrap());
    assert!(!pg
        .consume_resonate_callback_nonce(workspace_id, "nonce-1234567890ab", expires_at, now)
        .await
        .unwrap());
    assert!(pg
        .consume_resonate_callback_nonce(other_workspace, "nonce-1234567890ab", expires_at, now)
        .await
        .unwrap());
}
