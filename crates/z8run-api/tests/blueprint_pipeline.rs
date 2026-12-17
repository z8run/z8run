//! End-to-end contract for the webhook → Duckle → ZEN gate → Flyte → Resonate
//! pipeline and its signed human-approval callback. Two API states share only
//! the storage/vault backends, as separate service instances do.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use axum::{
    body::{to_bytes, Body},
    extract::State,
    http::{header, HeaderMap, Request, StatusCode},
    routing::post,
    Json, Router,
};
use chrono::Utc;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use tower::ServiceExt;
use uuid::Uuid;
use z8run_api::{
    build_router,
    state::{AppState, AppStateConfig},
};
use z8run_core::nodes::http_out::WebhookResponders;
use z8run_storage::{
    credential_vault::{CredentialVault, PgCredentialVault, SqliteCredentialVault},
    postgres::PgStorage,
    repository::{
        personal_workspace_id, ExecutionRepository, FlowRepository, UserRepository,
        WorkspaceRepository,
    },
    sqlite::SqliteStorage,
};

#[derive(Clone)]
struct Backends {
    flows: Arc<dyn FlowRepository>,
    users: Arc<dyn UserRepository>,
    workspaces: Arc<dyn WorkspaceRepository>,
    executions: Arc<dyn ExecutionRepository>,
    vault: Arc<dyn CredentialVault>,
}

async fn backends() -> Backends {
    if let Ok(url) = std::env::var("Z8_TEST_POSTGRES_URL") {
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
        let pool = sqlx::PgPool::connect(&url)
            .await
            .expect("connect disposable PostgreSQL test database");
        sqlx::raw_sql("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
            .execute(&pool)
            .await
            .expect("reset disposable PostgreSQL test schema");
        let storage = Arc::new(PgStorage::new(&url).await.expect("connect PostgreSQL"));
        storage.migrate().await.expect("migrate PostgreSQL");
        let vault = Arc::new(PgCredentialVault::new(
            storage.pool().clone(),
            &Uuid::now_v7().to_string(),
        ));
        return Backends {
            flows: storage.clone(),
            users: storage.clone(),
            workspaces: storage.clone(),
            executions: storage,
            vault,
        };
    }

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("connect in-memory SQLite");
    let storage = Arc::new(SqliteStorage::from_pool(pool.clone()));
    storage.migrate().await.expect("migrate SQLite");
    let vault = Arc::new(SqliteCredentialVault::new(
        pool,
        &Uuid::now_v7().to_string(),
    ));
    Backends {
        flows: storage.clone(),
        users: storage.clone(),
        workspaces: storage.clone(),
        executions: storage,
        vault,
    }
}

async fn app_state(backends: &Backends, responders: Option<&WebhookResponders>) -> Arc<AppState> {
    for variable in [
        "Z8_RATE_LIMIT_API",
        "Z8_RATE_LIMIT_AUTH",
        "Z8_RATE_LIMIT_HOOK",
    ] {
        std::env::set_var(variable, "0");
    }
    let mut state = AppState::new(
        Arc::clone(&backends.flows),
        Arc::clone(&backends.users),
        Arc::clone(&backends.workspaces),
        Arc::clone(&backends.executions),
        Arc::clone(&backends.vault),
        AppStateConfig {
            jwt_secret: "blueprint-pipeline-test-secret".to_string(),
            port: 0,
            cluster: None,
        },
    );
    if let Some(responders) = responders {
        // http-out owns a process-global responder map; share it across the
        // in-process API instances to model their independent process globals.
        state.webhook_responders = Arc::clone(responders);
    }
    let state = Arc::new(state);
    z8run_core::nodes::register_builtin_nodes(&state.engine).await;
    state.register_resonate_node().await;
    state.register_flyte2_node().await;
    state.add_plugin_connectors(&[blueprint_connector()]);
    state
}

fn blueprint_connector() -> z8run_runtime::PluginManifest {
    z8run_runtime::PluginManifest::from_toml(
        r#"
name = "blueprint"
version = "0.1.0"
description = "Test-only pipeline event source"
author = "z8run test"
category = "transform"
wasm_file = "blueprint.wasm"
inputs = []
outputs = []

[[events]]
type = "record.created"
source_kind = "queue"
subject_fields = ["record_id"]
"#,
    )
    .expect("valid test connector manifest")
}

#[derive(Clone)]
struct FakeDuckle {
    token: String,
    calls: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<Value>>>,
    authorizations: Arc<Mutex<Vec<String>>>,
}

async fn handle_duckle(
    State(fake): State<FakeDuckle>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> (StatusCode, Json<Value>) {
    fake.authorizations.lock().unwrap().push(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string(),
    );
    if headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        != Some(format!("Bearer {}", fake.token).as_str())
    {
        return (StatusCode::UNAUTHORIZED, Json(json!({"status":"error"})));
    }
    fake.calls.fetch_add(1, Ordering::Relaxed);
    fake.requests.lock().unwrap().push(request.clone());
    (
        StatusCode::OK,
        Json(json!({
            "id": "blueprint-etl",
            "status": "ok",
            "durationMs": 1,
            "error": null,
            "nodes": {},
            "rows": request["params"]["rows"]
        })),
    )
}

#[derive(Clone)]
struct FakeFlyte {
    token: String,
    complete: Arc<AtomicBool>,
    create_calls: Arc<AtomicUsize>,
    detail_calls: Arc<AtomicUsize>,
    create_requests: Arc<Mutex<Vec<Value>>>,
    authorizations: Arc<Mutex<Vec<String>>>,
}

async fn fake_flyte_create(
    State(fake): State<FakeFlyte>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> (StatusCode, Json<Value>) {
    fake.authorizations.lock().unwrap().push(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string(),
    );
    fake.create_calls.fetch_add(1, Ordering::Relaxed);
    if headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        != Some(format!("Bearer {}", fake.token).as_str())
    {
        return (StatusCode::UNAUTHORIZED, Json(json!({})));
    }
    fake.create_requests.lock().unwrap().push(request);
    (
        StatusCode::OK,
        Json(json!({"run":{"action":{"status":{"phase":"ACTION_PHASE_QUEUED"}}}})),
    )
}

async fn fake_flyte_details(
    State(fake): State<FakeFlyte>,
    headers: HeaderMap,
    Json(_request): Json<Value>,
) -> (StatusCode, Json<Value>) {
    fake.authorizations.lock().unwrap().push(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string(),
    );
    fake.detail_calls.fetch_add(1, Ordering::Relaxed);
    if headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        != Some(format!("Bearer {}", fake.token).as_str())
    {
        return (StatusCode::UNAUTHORIZED, Json(json!({})));
    }
    let phase = if fake.complete.load(Ordering::Relaxed) {
        "ACTION_PHASE_SUCCEEDED"
    } else {
        "ACTION_PHASE_QUEUED"
    };
    (
        StatusCode::OK,
        Json(json!({
            "details": {"action": {
                "status": {"phase": phase},
                "attempts": [{"outputs": {"outputUri": "s3://blueprint/final"}}]
            }}
        })),
    )
}

#[derive(Clone)]
struct FakeResonate {
    token: String,
    promises: Arc<Mutex<HashMap<String, Value>>>,
    requests: Arc<Mutex<Vec<Value>>>,
    create_calls: Arc<AtomicUsize>,
    settle_calls: Arc<AtomicUsize>,
}

async fn handle_resonate(
    State(fake): State<FakeResonate>,
    headers: HeaderMap,
    Json(envelope): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let kind = envelope["kind"].as_str().unwrap_or("");
    let corr_id = envelope["head"]["corrId"].as_str().unwrap_or("");
    fake.requests.lock().unwrap().push(envelope.clone());
    let response_status = if headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        != Some(format!("Bearer {}", fake.token).as_str())
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"kind":kind,"head":{"corrId":corr_id,"status":401}})),
        );
    } else {
        200
    };
    let data = &envelope["data"];
    let (status, promise) = match kind {
        "promise.create" => {
            fake.create_calls.fetch_add(1, Ordering::Relaxed);
            let id = data["id"].as_str().unwrap_or_default().to_string();
            let promise = fake
                .promises
                .lock()
                .unwrap()
                .entry(id.clone())
                .or_insert_with(|| {
                    json!({
                        "id": id,
                        "state": "pending",
                        "param": data["param"],
                        "tags": data["tags"]
                    })
                })
                .clone();
            (200, Some(promise))
        }
        "promise.get" => {
            let promise = fake
                .promises
                .lock()
                .unwrap()
                .get(data["id"].as_str().unwrap_or_default())
                .cloned();
            (if promise.is_some() { 200 } else { 404 }, promise)
        }
        "promise.settle" => {
            let mut promises = fake.promises.lock().unwrap();
            if let Some(promise) = promises.get_mut(data["id"].as_str().unwrap_or_default()) {
                promise["state"] = data["state"].clone();
                promise["value"] = data["value"].clone();
                fake.settle_calls.fetch_add(1, Ordering::Relaxed);
                (200, Some(promise.clone()))
            } else {
                (404, None)
            }
        }
        _ => (400, None),
    };
    let mut body = json!({
        "kind": kind,
        "head": {"corrId": corr_id, "version": "2026-04-01", "status": status},
        "data": {}
    });
    if let Some(promise) = promise {
        body["data"]["promise"] = promise;
    }
    (StatusCode::from_u16(response_status).unwrap(), Json(body))
}

async fn spawn_server(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake service");
    let address = listener.local_addr().expect("fake service address");
    let task = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve fake service");
    });
    (format!("http://{address}"), task)
}

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let body = match body {
        Some(body) => request
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = app.clone().oneshot(body).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn register(app: &Router, username: &str) -> (String, Uuid) {
    let password = Uuid::now_v7().to_string();
    let request = Request::builder()
        .method("POST")
        .uri("/auth/register")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "email": format!("{username}@example.test"),
                "username": username,
                "password": password
            })
            .to_string(),
        ))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let token = response
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|cookie| cookie.split(';').next())
        .and_then(|cookie| cookie.strip_prefix("z8_session="))
        .expect("session cookie")
        .to_string();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let user_id = Uuid::parse_str(body["user"]["id"].as_str().expect("user id")).unwrap();
    (token, user_id)
}

async fn create_empty_flow(app: &Router, token: &str, name: &str) -> String {
    let (status, body) = send(
        app,
        "POST",
        "/api/v1/flows",
        Some(token),
        Some(json!({"name": name})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create flow: {body}");
    body["id"].as_str().expect("flow id").to_string()
}

async fn save_flow(app: &Router, token: &str, flow_id: &str, nodes: Vec<Value>, edges: Vec<Value>) {
    let (status, current) = send(
        app,
        "GET",
        &format!("/api/v1/flows/{flow_id}"),
        Some(token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "load flow: {current}");
    let (status, saved) = send(
        app,
        "PUT",
        &format!("/api/v1/flows/{flow_id}"),
        Some(token),
        Some(json!({
            "expected_revision": current["revision"],
            "canvas_nodes": nodes,
            "canvas_edges": edges
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "save flow: {saved}");
}

async fn create_flow(
    app: &Router,
    token: &str,
    name: &str,
    nodes: Vec<Value>,
    edges: Vec<Value>,
) -> String {
    let flow_id = create_empty_flow(app, token, name).await;
    save_flow(app, token, &flow_id, nodes, edges).await;
    flow_id
}

fn canvas_node(id: &str, kind: &str, config: Value, outputs: &[&str]) -> Value {
    let outputs = outputs
        .iter()
        .map(|port| json!({"id": port, "name": port, "type": "any"}))
        .collect::<Vec<_>>();
    json!({
        "id": id,
        "data": {
            "type": kind,
            "label": id,
            "config": config,
            "inputs": [{"id": "input", "name": "Input", "type": "any"}],
            "outputs": outputs
        }
    })
}

fn canvas_edge(source: &str, port: &str, target: &str) -> Value {
    json!({
        "source": source,
        "sourceHandle": port,
        "target": target,
        "targetHandle": "input"
    })
}

fn pipeline_nodes(
    workspace_id: Uuid,
    flow_id: Uuid,
    duckle_url: &str,
    flyte_url: &str,
    resonate_url: &str,
) -> (Vec<Value>, Vec<Value>, String) {
    let child_promise_id = format!("z8/{workspace_id}/{flow_id}/approval-1");
    let decision = json!({
        "nodes": [
            {"id":"115975ef-2f43-4e22-b553-0da6f4cc7f68", "type":"inputNode", "position":{"x":0,"y":0}, "name":"request"},
            {"id":"138b3b11-ff46-450f-9704-3f3c712067b2", "type":"expressionNode", "position":{"x":1,"y":0}, "name":"eligibility", "content":{"expressions":[{"id":"allow","key":"allow","value":"rows >= 10"}]}},
            {"id":"db8797b1-bcc1-4fbf-a5d8-e7d43a181d5e", "type":"outputNode", "position":{"x":2,"y":0}, "name":"response"}
        ],
        "edges": [
            {"id":"05740fa7-3755-4756-b85e-bc1af2f6773b", "sourceId":"115975ef-2f43-4e22-b553-0da6f4cc7f68", "type":"edge", "targetId":"138b3b11-ff46-450f-9704-3f3c712067b2"},
            {"id":"5d89c1d6-e894-4e8a-bd13-22368c2a6bc7", "sourceId":"138b3b11-ff46-450f-9704-3f3c712067b2", "type":"edge", "targetId":"db8797b1-bcc1-4fbf-a5d8-e7d43a181d5e"}
        ]
    })
    .to_string();
    let nodes = vec![
        canvas_node(
            "trigger",
            "webhook-trigger",
            json!({
                "method": "POST",
                "path": "/pipeline",
                "authType": "hmac-sha256-replay",
                "authToken": "vault:hook-secret"
            }),
            &["output"],
        ),
        canvas_node(
            "approval-check",
            "if-else",
            json!({"field":"body.approval","operator":"exists","value":null}),
            &["true", "false"],
        ),
        canvas_node(
            "resolve",
            "resonate",
            json!({
                "action":"resolve",
                "promiseId":child_promise_id,
                "resolution":"resolved",
                "value":{"approved":"{body.approval}"}
            }),
            &["output", "error"],
        ),
        canvas_node(
            "approval-response",
            "http-out",
            json!({"statusCode":200}),
            &["output"],
        ),
        canvas_node(
            "duckle",
            "duckle",
            json!({
                "serverUrl":duckle_url,
                "bearerToken":"vault:duckle-token",
                "file":"pipelines/blueprint.json",
                "params":{"rows":"{body.data.rows}"},
                "timeoutMs":10_000
            }),
            &["output", "error"],
        ),
        canvas_node(
            "decision",
            "zen_decision",
            json!({"decision":decision}),
            &["output", "error"],
        ),
        canvas_node(
            "allow-check",
            "if-else",
            json!({"field":"allow","operator":"==","value":true}),
            &["true", "false"],
        ),
        canvas_node(
            "flyte",
            "flyte2",
            json!({
                "serverUrl":flyte_url,
                "bearerToken":"vault:flyte-token",
                "org":"test-org",
                "project":"blueprint",
                "domain":"development",
                "taskName":"gpu-summary",
                "taskVersion":"v1",
                "inputs":{"allow":"{allow}"},
                "waitForCompletion":true,
                "pollSeconds":1,
                "maxWaitHours":1
            }),
            &["output", "error"],
        ),
        canvas_node(
            "invoke",
            "resonate",
            json!({
                "action":"invoke",
                "serverUrl":resonate_url,
                "bearerToken":"vault:resonate-token",
                "function":"human-approval",
                "group":"approvers",
                "args":{"run_id":"{run_id}","phase":"{phase}","output_uri":"{output_uri}"},
                "timeoutMs":10_000
            }),
            &["output", "error"],
        ),
        canvas_node(
            "pipeline-response",
            "http-out",
            json!({"statusCode":200}),
            &["output"],
        ),
        canvas_node("denied", "http-out", json!({"statusCode":403}), &["output"]),
    ];
    let edges = vec![
        canvas_edge("trigger", "output", "approval-check"),
        canvas_edge("approval-check", "true", "resolve"),
        canvas_edge("approval-check", "false", "duckle"),
        canvas_edge("resolve", "output", "approval-response"),
        canvas_edge("duckle", "output", "decision"),
        canvas_edge("decision", "output", "allow-check"),
        canvas_edge("allow-check", "true", "flyte"),
        canvas_edge("allow-check", "false", "denied"),
        canvas_edge("flyte", "output", "invoke"),
        canvas_edge("invoke", "output", "pipeline-response"),
    ];
    (nodes, edges, child_promise_id)
}

fn hook_signature(secret: &str, timestamp: &str, nonce: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(timestamp.as_bytes());
    mac.update(b"\n");
    mac.update(nonce.as_bytes());
    mac.update(b"\n");
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

async fn post_hook(
    app: &Router,
    flow_id: Uuid,
    path: &str,
    secret: &str,
    timestamp: &str,
    nonce: &str,
    body: &[u8],
) -> (StatusCode, Value) {
    let signature = hook_signature(secret, timestamp, nonce, body);
    let request = Request::builder()
        .method("POST")
        .uri(format!("/hook/{flow_id}{path}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-z8-timestamp", timestamp)
        .header("x-z8-nonce", nonce)
        .header("x-z8-signature", signature)
        .body(Body::from(body.to_vec()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn event_payload(event_id: &str, rows: u64) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "schema_version": 2,
        "event_id": event_id,
        "type": "record.created",
        "occurred_at": Utc::now().to_rfc3339(),
        "source": {"kind": "queue", "ref": "source-1"},
        "subject": {"record_id": "record-1"},
        "data": {"rows": rows}
    }))
    .unwrap()
}

fn event_signature(
    timestamp: i64,
    nonce: &str,
    binding: &str,
    body: &[u8],
    secret: &str,
) -> String {
    let timestamp = timestamp.to_string();
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(timestamp.as_bytes());
    mac.update(b"\n");
    mac.update(nonce.as_bytes());
    mac.update(b"\n");
    mac.update(binding.as_bytes());
    mac.update(b"\n");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

async fn post_ingress(
    app: &Router,
    binding: &str,
    key_id: &str,
    secret: &str,
    timestamp: i64,
    nonce: &str,
    body: &[u8],
) -> (StatusCode, Value) {
    let signature = event_signature(timestamp, nonce, binding, body, secret);
    let request = Request::builder()
        .method("POST")
        .uri(format!("/api/v1/integrations/events/{binding}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-z8-timestamp", timestamp.to_string())
        .header("x-z8-nonce", nonce)
        .header("x-z8-key-id", key_id)
        .header("x-z8-signature", signature)
        .body(Body::from(body.to_vec()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn wait_for_checkpoint(storage: &dyn FlowRepository, run_id: Uuid) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let now = Utc::now();
            if let Some(job) = storage
                .claim_waiting_external_flow_job(
                    "blueprint-checkpoint-observer",
                    now,
                    now + chrono::Duration::seconds(30),
                )
                .await
                .expect("read waiting continuation")
            {
                assert_eq!(job.integration_run_id, Some(run_id));
                let checkpoint = job.checkpoint.expect("encrypted continuation checkpoint");
                let now = Utc::now();
                assert!(storage
                    .defer_waiting_external_flow_job(
                        job.job_id,
                        "blueprint-checkpoint-observer",
                        checkpoint,
                        now,
                        now,
                    )
                    .await
                    .expect("release checkpoint observer claim"));
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("Flyte continuation must be persisted before restart");
}

async fn wait_for_count(counter: &AtomicUsize, expected: usize, label: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while counter.load(Ordering::Relaxed) < expected {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out waiting for {label}: expected {expected}, got {}",
            counter.load(Ordering::Relaxed)
        )
    });
}

async fn wait_for_flyte_reconciliation(
    fake: &FakeFlyte,
    state_c: &AppState,
    state_d: &AppState,
    trace_id: Uuid,
) {
    let mut events_c = state_c.engine.subscribe_events();
    let mut events_d = state_d.engine.subscribe_events();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if fake.detail_calls.load(Ordering::Relaxed) >= 2 {
                return;
            }
            for receiver in [&mut events_c, &mut events_d] {
                while let Ok(event) = receiver.try_recv() {
                    if let z8run_core::engine::EngineEvent::FlowError {
                        trace_id: event_trace,
                        error,
                        ..
                    } = event
                    {
                        if event_trace == trace_id {
                            panic!("resumed continuation failed: {error}");
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out waiting for post-restart Flyte reconciliation: got {} details calls",
            fake.detail_calls.load(Ordering::Relaxed)
        )
    });
}

async fn stop_workers(workers: [tokio::task::JoinHandle<()>; 3]) {
    for worker in workers {
        worker.abort();
        let _ = worker.await;
    }
}

#[tokio::test]
async fn blueprint_pipeline_deduplicates_restarts_and_resolves_signed_approval() {
    for (name, value) in [
        ("Z8_EGRESS_ALLOW", "127.0.0.1"),
        ("Z8_PUBLIC_BASE_URL", "http://localhost:5173"),
        ("Z8_RATE_LIMIT_API", "0"),
        ("Z8_RATE_LIMIT_AUTH", "0"),
        ("Z8_RATE_LIMIT_HOOK", "0"),
    ] {
        std::env::set_var(name, value);
    }

    let duckle_token = Uuid::now_v7().to_string();
    let flyte_token = Uuid::now_v7().to_string();
    let resonate_token = Uuid::now_v7().to_string();
    let hook_secret = Uuid::now_v7().to_string();
    let fake_duckle = FakeDuckle {
        token: duckle_token.clone(),
        calls: Arc::new(AtomicUsize::new(0)),
        requests: Arc::new(Mutex::new(Vec::new())),
        authorizations: Arc::new(Mutex::new(Vec::new())),
    };
    let fake_flyte = FakeFlyte {
        token: flyte_token.clone(),
        complete: Arc::new(AtomicBool::new(false)),
        create_calls: Arc::new(AtomicUsize::new(0)),
        detail_calls: Arc::new(AtomicUsize::new(0)),
        create_requests: Arc::new(Mutex::new(Vec::new())),
        authorizations: Arc::new(Mutex::new(Vec::new())),
    };
    let fake_resonate = FakeResonate {
        token: resonate_token.clone(),
        promises: Arc::new(Mutex::new(HashMap::new())),
        requests: Arc::new(Mutex::new(Vec::new())),
        create_calls: Arc::new(AtomicUsize::new(0)),
        settle_calls: Arc::new(AtomicUsize::new(0)),
    };

    let (duckle_url, duckle_server) = spawn_server(
        Router::new()
            .route("/api/run", post(handle_duckle))
            .with_state(fake_duckle.clone()),
    )
    .await;

    let (flyte_url, flyte_server) = spawn_server(
        Router::new()
            .route(
                "/flyteidl2.workflow.RunService/CreateRun",
                post(fake_flyte_create),
            )
            .route(
                "/flyteidl2.workflow.RunService/GetRunDetails",
                post(fake_flyte_details),
            )
            .with_state(fake_flyte.clone()),
    )
    .await;
    let (resonate_url, resonate_server) = spawn_server(
        Router::new()
            .route("/", post(handle_resonate))
            .with_state(fake_resonate.clone()),
    )
    .await;

    let backends = backends().await;
    let state_a = app_state(&backends, None).await;
    let app_a = build_router(Arc::clone(&state_a));
    let (owner_token, owner_id) = register(&app_a, "blueprint-owner").await;
    let owner_workspace = personal_workspace_id(owner_id);
    for (name, value) in [
        ("hook-secret", hook_secret.as_str()),
        ("duckle-token", duckle_token.as_str()),
        ("flyte-token", flyte_token.as_str()),
        ("resonate-token", resonate_token.as_str()),
    ] {
        state_a
            .vault
            .store_in_workspace(owner_workspace, name, value, Some(owner_id))
            .await
            .unwrap();
    }

    let flow_id = create_empty_flow(&app_a, &owner_token, "blueprint-pipeline").await;
    let flow_uuid = Uuid::parse_str(&flow_id).unwrap();
    let (nodes, edges, child_promise_id) = pipeline_nodes(
        owner_workspace,
        flow_uuid,
        &duckle_url,
        &flyte_url,
        &resonate_url,
    );
    save_flow(&app_a, &owner_token, &flow_id, nodes, edges).await;
    let flow_id = flow_uuid;
    let (status, deployment) = send(
        &app_a,
        "POST",
        &format!("/api/v1/flows/{flow_id}/start"),
        Some(&owner_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "deploy blueprint: {deployment}");
    let revision_id = deployment["deployment_revision_id"]
        .as_str()
        .expect("deployment revision");

    let (status, binding) = send(
        &app_a,
        "POST",
        "/api/v1/integrations/connectors/blueprint/bindings",
        Some(&owner_token),
        Some(json!({
            "external_account_id":"blueprint-account",
            "source":{"kind":"queue","ref":"source-1"},
            "flow_id":flow_id,
            "deployment_revision_id":revision_id
        })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create connector binding: {binding}"
    );
    let binding_id = Uuid::parse_str(binding["z8_binding_id"].as_str().unwrap()).unwrap();
    let key_id = binding["key_id"].as_str().unwrap().to_string();
    let event_secret = binding["secret"].as_str().unwrap().to_string();

    let false_body = br#"{"data":{"rows":1}}"#;
    let false_timestamp = Utc::now().timestamp().to_string();
    let false_nonce = "pipeline-false-0001";
    let (status, body) = post_hook(
        &app_a,
        flow_id,
        "/pipeline",
        &hook_secret,
        &false_timestamp,
        false_nonce,
        false_body,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "false gate response: {body}");
    assert_eq!(fake_duckle.calls.load(Ordering::Relaxed), 1);
    assert_eq!(fake_flyte.create_calls.load(Ordering::Relaxed), 0);
    assert_eq!(
        post_hook(
            &app_a,
            flow_id,
            "/pipeline",
            &hook_secret,
            &false_timestamp,
            false_nonce,
            false_body,
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED,
        "replayed webhook must be rejected before side effects"
    );
    assert_eq!(fake_duckle.calls.load(Ordering::Relaxed), 1);

    let responders = state_a.webhook_responders.clone();
    let state_b = app_state(&backends, Some(&responders)).await;
    let app_b = build_router(Arc::clone(&state_b));
    let event = event_payload("blueprint-event-1", 10);
    let timestamp = Utc::now().timestamp();
    let binding_text = binding_id.to_string();
    let (left, right) = tokio::join!(
        post_ingress(
            &app_a,
            &binding_text,
            &key_id,
            &event_secret,
            timestamp,
            "00000000000000000000000000000001",
            &event,
        ),
        post_ingress(
            &app_b,
            &binding_text,
            &key_id,
            &event_secret,
            timestamp,
            "00000000000000000000000000000002",
            &event,
        )
    );
    let mut outcomes = [left, right];
    outcomes.sort_by_key(|(status, _)| status.as_u16());
    assert_eq!(
        outcomes[0].0,
        StatusCode::OK,
        "duplicate event: {}",
        outcomes[0].1
    );
    assert_eq!(
        outcomes[1].0,
        StatusCode::ACCEPTED,
        "new event: {}",
        outcomes[1].1
    );
    assert_eq!(outcomes[0].1["run_id"], outcomes[1].1["run_id"]);
    let integration_run_id = Uuid::parse_str(outcomes[0].1["run_id"].as_str().unwrap()).unwrap();
    let (pipeline_response_tx, mut pipeline_response_rx) = tokio::sync::oneshot::channel();
    state_a
        .webhook_responders
        .write()
        .await
        .insert(integration_run_id, pipeline_response_tx);

    let integration_worker_a = z8run_api::integrations::spawn_worker(Arc::clone(&state_a));
    let integration_worker_b = z8run_api::integrations::spawn_worker(Arc::clone(&state_b));
    wait_for_count(&fake_duckle.calls, 2, "one accepted connector execution").await;
    assert_eq!(
        fake_duckle.requests.lock().unwrap()[1]["params"]["rows"],
        10,
        "connector event body must reach Duckle as a numeric row count"
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if fake_flyte.create_calls.load(Ordering::Relaxed) > 0 {
                return;
            }
            let (status, run) = send(
                &app_a,
                "GET",
                &format!("/api/v1/integrations/runs/{integration_run_id}"),
                Some(&owner_token),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "integration status: {run}");
            if matches!(
                run["status"].as_str(),
                Some("failed" | "completed" | "indeterminate")
            ) {
                panic!(
                    "integration run stopped before Flyte CreateRun: {run}; output response: {:?}",
                    pipeline_response_rx.try_recv()
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("pipeline must reach Flyte CreateRun");
    wait_for_checkpoint(backends.flows.as_ref(), integration_run_id).await;
    integration_worker_a.abort();
    integration_worker_b.abort();
    let _ = integration_worker_a.await;
    let _ = integration_worker_b.await;
    drop(app_a);
    drop(state_a);
    drop(app_b);
    drop(state_b);

    let state_c = app_state(&backends, Some(&responders)).await;
    let app_c = build_router(Arc::clone(&state_c));
    let state_d = app_state(&backends, Some(&responders)).await;
    let flow_workers_c = z8run_api::flow_jobs::spawn_workers(Arc::clone(&state_c));
    let flow_workers_d = z8run_api::flow_jobs::spawn_workers(Arc::clone(&state_d));
    wait_for_flyte_reconciliation(&fake_flyte, &state_c, &state_d, integration_run_id).await;
    assert_eq!(
        fake_duckle.calls.load(Ordering::Relaxed),
        2,
        "resume must not rerun Duckle"
    );
    fake_flyte.complete.store(true, Ordering::Relaxed);
    wait_for_count(
        &fake_resonate.create_calls,
        1,
        "Resonate invoke after restart",
    )
    .await;
    let pipeline_response = tokio::time::timeout(Duration::from_secs(10), pipeline_response_rx)
        .await
        .expect("pipeline must send its final HTTP output")
        .expect("pipeline response channel must remain open");
    assert_eq!(
        pipeline_response.status, 200,
        "pipeline output: {pipeline_response:?}"
    );
    assert_eq!(
        fake_duckle.calls.load(Ordering::Relaxed),
        2,
        "ETL must run once"
    );
    assert_eq!(fake_flyte.create_calls.load(Ordering::Relaxed), 1);
    assert_eq!(fake_resonate.create_calls.load(Ordering::Relaxed), 1);
    assert_eq!(fake_resonate.settle_calls.load(Ordering::Relaxed), 0);

    let flyte_create = fake_flyte.create_requests.lock().unwrap()[0].clone();
    assert_eq!(flyte_create["taskId"]["version"], "v1");
    assert_eq!(
        flyte_create["inputs"]["literals"][0]["value"]["scalar"]["primitive"]["booleanValue"],
        true
    );
    assert!(fake_flyte
        .authorizations
        .lock()
        .unwrap()
        .iter()
        .all(|value| value == &format!("Bearer {flyte_token}")));
    assert!(fake_duckle
        .authorizations
        .lock()
        .unwrap()
        .iter()
        .all(|value| value == &format!("Bearer {duckle_token}")));
    assert!(fake_resonate
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|request| request["head"]["version"] == "2026-04-01"));
    let invoke = fake_resonate
        .requests
        .lock()
        .unwrap()
        .iter()
        .find(|request| request["kind"] == "promise.create")
        .cloned()
        .expect("Resonate invoke request");
    let encoded_args = invoke["data"]["param"]["data"].as_str().unwrap();
    let decoded_args: Value = serde_json::from_slice(
        &base64::Engine::decode(&base64::engine::general_purpose::STANDARD, encoded_args).unwrap(),
    )
    .unwrap();
    assert_eq!(decoded_args["args"]["phase"], "ACTION_PHASE_SUCCEEDED");
    assert_eq!(decoded_args["args"]["output_uri"], "s3://blueprint/final");

    let parent_promise_id = invoke["data"]["id"].as_str().unwrap().to_string();
    fake_resonate.promises.lock().unwrap().insert(
        child_promise_id.clone(),
        json!({"id":child_promise_id,"state":"pending"}),
    );
    let register_body = serde_json::to_vec(&json!({
        "action":"register",
        "parent_promise_id":parent_promise_id,
        "approval_promise_id":child_promise_id
    }))
    .unwrap();
    let register_timestamp = Utc::now().timestamp().to_string();
    let (status, _) = post_hook(
        &app_c,
        flow_id,
        "/pipeline",
        &hook_secret,
        &register_timestamp,
        "approval-register-0001",
        &register_body,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "register approval child");

    let approval_body = br#"{"approval":true}"#;
    let approval_timestamp = Utc::now().timestamp().to_string();
    let approval_nonce = "approval-resolve-0001";
    let (status, response) = post_hook(
        &app_c,
        flow_id,
        "/pipeline",
        &hook_secret,
        &approval_timestamp,
        approval_nonce,
        approval_body,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "approval response: {response}");
    assert_eq!(response["promiseId"], child_promise_id);
    assert_eq!(response["state"], "resolved");
    let (status, _) = post_hook(
        &app_c,
        flow_id,
        "/pipeline",
        &hook_secret,
        &approval_timestamp,
        approval_nonce,
        approval_body,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "approval replay");
    assert_eq!(fake_resonate.settle_calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        fake_resonate.promises.lock().unwrap()[&child_promise_id]["state"],
        "resolved"
    );

    let (reviewer_token, reviewer_id) = register(&app_c, "blueprint-reviewer").await;
    let reviewer_workspace = personal_workspace_id(reviewer_id);
    let reviewer_secret = Uuid::now_v7().to_string();
    state_c
        .vault
        .store_in_workspace(
            reviewer_workspace,
            "review-hook-secret",
            &reviewer_secret,
            Some(reviewer_id),
        )
        .await
        .unwrap();
    let reviewer_nodes = vec![
        canvas_node(
            "review-trigger",
            "webhook-trigger",
            json!({
                "method":"POST",
                "path":"/approve",
                "authType":"hmac-sha256-replay",
                "authToken":"vault:review-hook-secret"
            }),
            &["output"],
        ),
        canvas_node(
            "foreign-resolve",
            "resonate",
            json!({
                "action":"resolve",
                "promiseId":child_promise_id,
                "resolution":"resolved",
                "value":{"approved":false}
            }),
            &["output", "error"],
        ),
        canvas_node("review-response", "http-out", json!({}), &["output"]),
    ];
    let reviewer_flow = create_flow(
        &app_c,
        &reviewer_token,
        "foreign-promise-attempt",
        reviewer_nodes,
        vec![
            canvas_edge("review-trigger", "output", "foreign-resolve"),
            canvas_edge("foreign-resolve", "output", "review-response"),
        ],
    )
    .await;
    let (status, _) = send(
        &app_c,
        "POST",
        &format!("/api/v1/flows/{reviewer_flow}/start"),
        Some(&reviewer_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let foreign_resolution = serde_json::to_vec(&json!({
        "action":"resolve",
        "approval_promise_id":child_promise_id,
        "state":"resolved",
        "value":{"approved":false}
    }))
    .unwrap();
    let foreign_timestamp = Utc::now().timestamp().to_string();
    let (status, _) = post_hook(
        &app_c,
        Uuid::parse_str(&reviewer_flow).unwrap(),
        "/approve",
        &reviewer_secret,
        &foreign_timestamp,
        "foreign-resolve-0001",
        &foreign_resolution,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "foreign workspace cannot resolve promise"
    );
    assert_eq!(fake_resonate.settle_calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        send(
            &app_c,
            "GET",
            &format!("/api/v1/flows/{flow_id}"),
            Some(&reviewer_token),
            None,
        )
        .await
        .0,
        StatusCode::NOT_FOUND,
        "foreign workspace cannot read flow"
    );
    assert!(state_c
        .vault
        .retrieve_in_workspace(reviewer_workspace, "hook-secret")
        .await
        .is_err());

    stop_workers(flow_workers_c).await;
    stop_workers(flow_workers_d).await;
    duckle_server.abort();
    flyte_server.abort();
    resonate_server.abort();
}
