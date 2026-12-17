use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use uuid::Uuid;
use z8run_api::flyte2::ApiFlyte2Gateway;
use z8run_core::egress::{EgressClient, EgressPolicy};
use z8run_core::flow::Flow;
use z8run_core::flyte2::{Flyte2CreateRequest, Flyte2Gateway, FlyteRunOutcome};
use z8run_storage::credential_vault::{CredentialVault, SqliteCredentialVault};
use z8run_storage::repository::{
    personal_workspace_id, FlowRepository, UserRecord, UserRepository,
};
use z8run_storage::sqlite::SqliteStorage;

#[derive(Clone)]
struct FakeFlyte {
    create_status: StatusCode,
    create_calls: Arc<AtomicUsize>,
    detail_calls: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<(String, Value, String)>>>,
}

impl FakeFlyte {
    fn new(create_status: StatusCode) -> Self {
        Self {
            create_status,
            create_calls: Arc::new(AtomicUsize::new(0)),
            detail_calls: Arc::new(AtomicUsize::new(0)),
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn record(&self, path: &str, headers: &HeaderMap, body: Value) {
        let authorization = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        self.requests
            .lock()
            .unwrap()
            .push((path.to_string(), body, authorization));
    }
}

async fn create_run(
    State(fake): State<FakeFlyte>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    fake.create_calls.fetch_add(1, Ordering::Relaxed);
    fake.record("CreateRun", &headers, body);
    let response = if fake.create_status.is_success() {
        json!({"run":{"action":{"status":{"phase":"ACTION_PHASE_QUEUED"}}}})
    } else {
        json!({"error":"unknown CreateRun outcome"})
    };
    (fake.create_status, Json(response))
}

async fn get_run_details(
    State(fake): State<FakeFlyte>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    fake.detail_calls.fetch_add(1, Ordering::Relaxed);
    fake.record("GetRunDetails", &headers, body);
    Json(json!({
        "details": {
            "action": {
                "status": {"phase":"ACTION_PHASE_RUNNING"},
                "attempts": [{"outputs":{"outputUri":"s3://flyte-output/result"}}]
            }
        }
    }))
}

async fn setup() -> (
    Arc<SqliteStorage>,
    Arc<SqliteCredentialVault>,
    Uuid,
    Flow,
    Uuid,
) {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let storage = Arc::new(SqliteStorage::from_pool(pool.clone()));
    storage.migrate().await.unwrap();
    let vault = Arc::new(SqliteCredentialVault::new(pool, "flyte-test-vault-key"));
    let owner_id = create_user(&storage).await;
    let workspace_id = personal_workspace_id(owner_id);
    let flow = Flow::new("Flyte gateway test");
    storage
        .save_flow_in_workspace(workspace_id, &flow, Some(owner_id))
        .await
        .unwrap();
    vault
        .store_in_workspace(
            workspace_id,
            "flyte-token",
            "test-flyte-token",
            Some(owner_id),
        )
        .await
        .unwrap();
    let other_workspace_id = personal_workspace_id(create_user(&storage).await);
    (storage, vault, workspace_id, flow, other_workspace_id)
}

async fn create_user(storage: &SqliteStorage) -> Uuid {
    let id = Uuid::now_v7();
    storage
        .create_user(&UserRecord {
            id,
            email: format!("{id}@example.test"),
            username: format!("user-{}", id.simple()),
            password_hash: "unused".into(),
            roles: vec!["user".into()],
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        })
        .await
        .unwrap();
    id
}

async fn start_fake_flyte(fake: FakeFlyte) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/flyteidl2.workflow.RunService/CreateRun", post(create_run))
        .route(
            "/flyteidl2.workflow.RunService/GetRunDetails",
            post(get_run_details),
        )
        .with_state(fake);
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{address}"), server)
}

fn request(server_url: String, inputs: Value) -> Flyte2CreateRequest {
    Flyte2CreateRequest {
        server_url,
        bearer_token_ref: "vault:flyte-token".into(),
        org: "acme".into(),
        project: "analytics".into(),
        domain: "development".into(),
        task_name: "summarize".into(),
        task_version: "v3".into(),
        inputs,
        poll_seconds: 5,
        max_wait_hours: 24,
    }
}

#[tokio::test]
async fn create_run_is_idempotent_and_workspace_scoped() {
    let (storage, vault, workspace_id, flow, other_workspace_id) = setup().await;
    let fake = FakeFlyte::new(StatusCode::OK);
    let (server_url, server) = start_fake_flyte(fake.clone()).await;
    let gateway = ApiFlyte2Gateway::with_client(
        storage.clone(),
        vault,
        Arc::new(EgressClient::new_no_redirects(EgressPolicy::permissive())),
    );
    let trace_id = Uuid::now_v7();
    let node_id = Uuid::now_v7();
    let create_request = request(server_url, json!({"count": 7, "name": "daily"}));

    let first = gateway
        .create_run(
            workspace_id,
            flow.id,
            trace_id,
            node_id,
            create_request.clone(),
        )
        .await
        .unwrap();
    let repeat = gateway
        .create_run(
            workspace_id,
            flow.id,
            trace_id,
            node_id,
            create_request.clone(),
        )
        .await
        .unwrap();
    assert_eq!(first.outcome, FlyteRunOutcome::Pending);
    assert_eq!(first.run_id, repeat.run_id);
    assert_eq!(fake.create_calls.load(Ordering::Relaxed), 1);
    assert_eq!(fake.detail_calls.load(Ordering::Relaxed), 2);

    let changed = request(
        create_request.server_url.clone(),
        json!({"count": 8, "name": "daily"}),
    );
    assert!(gateway
        .create_run(workspace_id, flow.id, trace_id, node_id, changed)
        .await
        .is_err());
    assert!(gateway
        .get_run_details(other_workspace_id, &first.run_id)
        .await
        .is_err());
    assert_eq!(fake.create_calls.load(Ordering::Relaxed), 1);
    assert_eq!(fake.detail_calls.load(Ordering::Relaxed), 2);

    let recorded = fake.requests.lock().unwrap();
    assert_eq!(recorded.len(), 3);
    assert!(recorded
        .iter()
        .all(|(_, _, authorization)| authorization == "Bearer test-flyte-token"));
    let create = recorded
        .iter()
        .find(|(path, _, _)| path == "CreateRun")
        .unwrap();
    assert_eq!(create.1["runId"]["name"], first.run_id);
    assert_eq!(create.1["taskId"]["name"], "summarize");
    assert!(create.1["inputs"]["literals"]
        .as_array()
        .unwrap()
        .iter()
        .any(|literal| literal["name"] == "count"
            && literal["value"]["scalar"]["primitive"]["integerValue"] == "7"));
    drop(recorded);
    server.abort();
}

#[tokio::test]
async fn ambiguous_create_run_is_reconciled_without_resubmission() {
    let (storage, vault, workspace_id, flow, _) = setup().await;
    let fake = FakeFlyte::new(StatusCode::INTERNAL_SERVER_ERROR);
    let (server_url, server) = start_fake_flyte(fake.clone()).await;
    let gateway = ApiFlyte2Gateway::with_client(
        storage,
        vault,
        Arc::new(EgressClient::new_no_redirects(EgressPolicy::permissive())),
    );
    let trace_id = Uuid::now_v7();
    let node_id = Uuid::now_v7();
    let create_request = request(server_url, json!({"count": 7}));

    let unknown = gateway
        .create_run(
            workspace_id,
            flow.id,
            trace_id,
            node_id,
            create_request.clone(),
        )
        .await
        .unwrap();
    assert_eq!(unknown.outcome, FlyteRunOutcome::Indeterminate);
    let reconciled = gateway
        .create_run(workspace_id, flow.id, trace_id, node_id, create_request)
        .await
        .unwrap();
    assert_eq!(reconciled.outcome, FlyteRunOutcome::Pending);
    assert_eq!(fake.create_calls.load(Ordering::Relaxed), 1);
    assert_eq!(fake.detail_calls.load(Ordering::Relaxed), 1);
    server.abort();
}
