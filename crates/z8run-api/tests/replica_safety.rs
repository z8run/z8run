use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::{serve, Router};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_tungstenite::{
    tungstenite::{client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};
use uuid::Uuid;
use z8run_api::{
    auth::{encode_jwt, Claims},
    build_router,
    cluster::PgClusterCoordinator,
    state::AppState,
};
use z8run_core::flow::Flow;
use z8run_storage::{
    credential_vault::{CredentialVault, PgCredentialVault},
    postgres::PgStorage,
    repository::{
        personal_workspace_id, ExecutionRepository, FlowRepository, UserRecord, UserRepository,
        WorkspaceRepository, WorkspaceRole,
    },
};

const JWT_SECRET: &str = "replica-safety-test-jwt-secret";
const VAULT_SECRET: &str = "replica-safety-test-vault-secret";
type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

async fn test_storages() -> Option<(Arc<PgStorage>, Arc<PgStorage>)> {
    let Ok(url) = std::env::var("Z8_TEST_POSTGRES_URL") else {
        eprintln!("skipped: Z8_TEST_POSTGRES_URL is not set");
        return None;
    };
    let database = url
        .rsplit('/')
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("");
    assert!(
        database.contains("test"),
        "refusing to reset '{database}': Z8_TEST_POSTGRES_URL must name a test database"
    );

    let pool = sqlx::PgPool::connect(&url)
        .await
        .expect("connect disposable postgres");
    sqlx::raw_sql("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .execute(&pool)
        .await
        .expect("reset disposable test schema");
    pool.close().await;

    let a = Arc::new(PgStorage::new(&url).await.expect("connect replica A"));
    a.migrate().await.expect("migrate disposable postgres");
    let b = Arc::new(PgStorage::new(&url).await.expect("connect replica B"));
    Some((a, b))
}

fn user(name: &str) -> UserRecord {
    let id = Uuid::now_v7();
    let now = chrono::Utc::now();
    UserRecord {
        id,
        email: format!("{id}@example.test"),
        username: format!("{name}-{}", id.simple()),
        password_hash: "unused-test-password-hash".into(),
        roles: vec!["user".into()],
        created_at: now,
        updated_at: now,
    }
}

fn token(user: &UserRecord, workspace_id: Uuid) -> String {
    encode_jwt(
        &Claims::new(
            user.id,
            user.username.clone(),
            user.email.clone(),
            user.roles.clone(),
            workspace_id,
            1,
        ),
        JWT_SECRET,
    )
    .unwrap_or_else(|_| panic!("failed to sign valid test session"))
}

// This test targets an API bound to loopback; the production egress client rejects private targets.
#[allow(clippy::disallowed_methods)]
fn local_api_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("build loopback test client")
}

fn app_state(storage: Arc<PgStorage>, instance_id: Uuid) -> Arc<AppState> {
    let cluster = Arc::new(PgClusterCoordinator::new(
        storage.pool().clone(),
        instance_id,
    ));
    let vault: Arc<dyn CredentialVault> =
        Arc::new(PgCredentialVault::new(storage.pool().clone(), VAULT_SECRET));
    Arc::new(AppState::new(
        storage.clone(),
        storage.clone(),
        storage.clone(),
        storage,
        vault,
        z8run_api::state::AppStateConfig {
            jwt_secret: JWT_SECRET.to_string(),
            port: 0,
            cluster: Some(cluster),
        },
    ))
}

async fn serve_app(app: Router) -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server =
        tokio::spawn(async move { serve(listener, app).await.expect("serve replica test API") });
    (addr, server)
}

async fn ws_connect(addr: SocketAddr, token: &str) -> Ws {
    let mut request = format!("ws://{addr}/ws/engine")
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "sec-websocket-protocol",
        format!("{}, {token}", z8run_api::ws::AUTH_PROTOCOL)
            .parse()
            .unwrap(),
    );
    tokio_tungstenite::connect_async(request)
        .await
        .expect("connect authenticated websocket")
        .0
}

async fn send_ws(ws: &mut Ws, message: Value) {
    ws.send(Message::Text(message.to_string().into()))
        .await
        .unwrap();
}

async fn next_json(ws: &mut Ws, timeout: Duration) -> Option<Value> {
    loop {
        let message = tokio::time::timeout(timeout, ws.next()).await.ok()??.ok()?;
        if let Message::Text(text) = message {
            return serde_json::from_str(text.as_str()).ok();
        }
    }
}

async fn wait_for_presence_from_both(
    ws: &mut Ws,
    flow_id: Uuid,
    username_a: &str,
    username_b: &str,
    timeout: Duration,
) -> Option<Value> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let message = next_json(ws, remaining).await?;
        if message["type"] == "flow_presence"
            && message["flow_id"] == flow_id.to_string()
            && message["users"].as_array().is_some_and(|users| {
                users.iter().any(|user| user["username"] == username_a)
                    && users.iter().any(|user| user["username"] == username_b)
            })
        {
            return Some(message);
        }
    }
}

async fn wait_for_engine_event(ws: &mut Ws, flow_id: Uuid, timeout: Duration) -> Option<Value> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let message = next_json(ws, remaining).await?;
        if message["type"] == "flow_started" && message["flow_id"] == flow_id.to_string() {
            return Some(message);
        }
    }
}

#[tokio::test]
async fn replica_safety_shares_events_presence_and_remote_stop() {
    let Some((storage_a, storage_b)) = test_storages().await else {
        return;
    };
    for variable in [
        "Z8_RATE_LIMIT_API",
        "Z8_RATE_LIMIT_AUTH",
        "Z8_RATE_LIMIT_HOOK",
    ] {
        std::env::set_var(variable, "0");
    }

    let owner = user("owner");
    let editor = user("editor");
    storage_a.create_user(&owner).await.unwrap();
    storage_a.create_user(&editor).await.unwrap();
    let workspace_id = personal_workspace_id(owner.id);
    storage_a
        .add_workspace_member(workspace_id, editor.id, WorkspaceRole::Editor)
        .await
        .unwrap();

    let flow = Flow::new("replica safety");
    storage_a
        .save_flow_in_workspace(workspace_id, &flow, Some(owner.id))
        .await
        .unwrap();

    let instance_a = Uuid::now_v7();
    let state_a = app_state(Arc::clone(&storage_a), instance_a);
    let state_b = app_state(Arc::clone(&storage_b), Uuid::now_v7());
    let (addr_a, server_a) = serve_app(build_router(Arc::clone(&state_a))).await;
    let (addr_b, server_b) = serve_app(build_router(Arc::clone(&state_b))).await;
    let mut ws_a = ws_connect(addr_a, &token(&owner, workspace_id)).await;
    let mut ws_b = ws_connect(addr_b, &token(&editor, workspace_id)).await;

    send_ws(
        &mut ws_b,
        json!({"type": "presence.join", "flow_id": flow.id}),
    )
    .await;
    send_ws(
        &mut ws_a,
        json!({"type": "presence.join", "flow_id": flow.id}),
    )
    .await;

    // A lost initial LISTEN notification is retried by rejoining; B must see
    // A's membership in the shared database, not just its local hub.
    let mut shared_presence = None;
    for attempt in 0..10 {
        if attempt > 0 {
            send_ws(
                &mut ws_a,
                json!({"type": "presence.leave", "flow_id": flow.id}),
            )
            .await;
            send_ws(
                &mut ws_a,
                json!({"type": "presence.join", "flow_id": flow.id}),
            )
            .await;
        }
        shared_presence = wait_for_presence_from_both(
            &mut ws_b,
            flow.id,
            &owner.username,
            &editor.username,
            Duration::from_millis(300),
        )
        .await;
        if shared_presence.is_some() {
            break;
        }
    }
    assert!(
        shared_presence.is_some(),
        "replica B receives shared presence"
    );

    let mut relayed_event = None;
    for _ in 0..10 {
        state_a
            .engine
            .execute_and_wait(flow.clone(), None, Uuid::now_v7())
            .await
            .unwrap();
        relayed_event = wait_for_engine_event(&mut ws_b, flow.id, Duration::from_millis(300)).await;
        if relayed_event.is_some() {
            break;
        }
    }
    assert!(
        relayed_event.is_some(),
        "replica B receives replica A's engine event"
    );

    let hook_trace = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO hook_slots (flow_id, trace_id, owner_id, lease_until) \
         VALUES ($1, $2, $3, NOW() + INTERVAL '30 seconds')",
    )
    .bind(flow.id.to_string())
    .bind(hook_trace.to_string())
    .bind(instance_a.to_string())
    .execute(storage_a.pool())
    .await
    .unwrap();
    let response = local_api_client()
        .post(format!("http://{addr_b}/api/v1/flows/{}/stop", flow.id))
        .bearer_auth(token(&editor, workspace_id))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let cancel_requested: bool = sqlx::query_scalar(
        "SELECT cancel_requested FROM hook_slots WHERE flow_id = $1 AND trace_id = $2",
    )
    .bind(flow.id.to_string())
    .bind(hook_trace.to_string())
    .fetch_one(storage_a.pool())
    .await
    .unwrap();
    assert!(cancel_requested, "stop persists cancellation for replica A");

    storage_a
        .record_start(flow.id, Uuid::now_v7(), instance_a)
        .await
        .unwrap();
    let interrupted = storage_b
        .interrupt_stale_running(
            chrono::Utc::now() - chrono::Duration::seconds(15),
            "expired owner",
        )
        .await
        .unwrap();
    assert_eq!(
        interrupted, 0,
        "replica B recovery preserves replica A's live run"
    );

    let _ = ws_a.close(None).await;
    let _ = ws_b.close(None).await;
    server_a.abort();
    server_b.abort();
}
