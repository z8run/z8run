//! Generic connector binding provisioning end to end: pinned revisions, owner-only
//! one-time secrets, key rotation/retirement, flow retention and the
//! host-only vault namespace.
//!
//! One test on one `AppState` (rate limiters and `http-out` state are
//! process-wide), so the whole scenario is a single function.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use uuid::Uuid;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;

use z8run_api::{build_router, state::AppState};
use z8run_storage::credential_vault::SqliteCredentialVault;
use z8run_storage::sqlite::SqliteStorage;

const JWT_SECRET: &str = "binding-api-test-jwt-secret";
const BINDINGS: &str = "/api/v1/integrations/connectors/sample/bindings";

async fn test_app() -> (Router, sqlx::SqlitePool, Arc<AppState>) {
    for var in [
        "Z8_RATE_LIMIT_API",
        "Z8_RATE_LIMIT_AUTH",
        "Z8_RATE_LIMIT_HOOK",
    ] {
        std::env::set_var(var, "0");
    }
    std::env::set_var("Z8_PUBLIC_BASE_URL", "http://localhost:5173");

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let storage = Arc::new(SqliteStorage::from_pool(pool.clone()));
    storage.migrate().await.unwrap();
    let vault = Arc::new(SqliteCredentialVault::new(
        pool.clone(),
        "test-vault-secret",
    ));
    let state = Arc::new(AppState::new(
        storage.clone(),
        storage.clone(),
        storage.clone(),
        storage,
        vault,
        z8run_api::state::AppStateConfig {
            jwt_secret: JWT_SECRET.to_string(),
            port: 0,
            cluster: None,
        },
    ));
    let connector = z8run_runtime::PluginManifest::from_toml(
        r#"
name = "sample"
version = "0.1.0"
description = "Test connector"
author = "test"
category = "transform"
wasm_file = "plugin.wasm"
inputs = []
outputs = []

[[events]]
type = "record.created"
source_kind = "queue"
subject_fields = ["record_id"]
"#,
    )
    .unwrap();
    state.add_plugin_connectors(&[connector]);
    z8run_core::nodes::register_builtin_nodes(&state.engine).await;
    state.register_resonate_node().await;
    (build_router(Arc::clone(&state)), pool, state)
}

/// Bearer request; returns `(status, headers' cache-control, body)`.
async fn send_full(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Option<String>, Value, String) {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    if body.is_some() {
        b = b.header("content-type", "application/json");
    }
    let req = b
        .body(body.map_or_else(Body::empty, |v| Body::from(v.to_string())))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let cache = res
        .headers()
        .get("cache-control")
        .map(|v| v.to_str().unwrap().to_string());
    let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    (
        status,
        cache,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        text,
    )
}

/// Like `send_full`, but records the raw response text for the final
/// "secrets only appear in one-time responses" sweep.
struct Client {
    app: Router,
    /// Raw bodies of every response that must never contain a secret.
    quiet: std::cell::RefCell<Vec<String>>,
}

impl Client {
    async fn send(
        &self,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let (status, _, json, text) = send_full(&self.app, method, uri, token, body).await;
        self.quiet.borrow_mut().push(text);
        (status, json)
    }
}

async fn register(app: &Router, name: &str) -> (String, String) {
    let req = Request::builder()
        .method("POST")
        .uri("/auth/register")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"email": format!("{name}@example.com"), "username": name, "password": "password123"})
                .to_string(),
        ))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK, "register {name}");
    let token = res
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .strip_prefix("z8_session=")
        .unwrap()
        .to_string();
    let body: Value =
        serde_json::from_slice(&to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap();
    (token, body["user"]["id"].as_str().unwrap().to_string())
}

fn hook_nodes() -> Vec<Value> {
    vec![
        json!({"id": "t", "data": {"type": "webhook-trigger", "label": "t",
            "config": {"method": "POST", "path": "/", "authType": "none"}}}),
        json!({"id": "d", "data": {"type": "debug", "label": "d", "config": {}}}),
    ]
}

async fn create_flow(c: &Client, token: &str, nodes: Vec<Value>) -> String {
    let (status, body) = c
        .send("POST", "/api/v1/flows", token, Some(json!({"name": "f"})))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().unwrap().to_string();
    let (status, body) = c
        .send(
            "PUT",
            &format!("/api/v1/flows/{id}"),
            token,
            Some(json!({"expected_revision": 1, "canvas_nodes": nodes, "canvas_edges": []})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    id
}

async fn deploy(c: &Client, token: &str, flow: &str) -> String {
    let (status, body) = c
        .send("POST", &format!("/api/v1/flows/{flow}/start"), token, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "deployed");
    body["deployment_revision_id"].as_str().unwrap().to_string()
}

fn event_payload(event_id: &str, source_ref: &str, answer: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "schema_version": 2,
        "event_id": event_id,
        "type": "record.created",
        "occurred_at": Utc::now().to_rfc3339(),
        "source": {"kind": "queue", "ref": source_ref},
        "subject": {"record_id": "record-1"},
        "data": {"answer": answer},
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

fn nonce(n: u32) -> String {
    format!("{n:032x}")
}

#[allow(clippy::too_many_arguments)] // The helper assembles the full signed ingress request.
async fn post_ingress(
    app: &Router,
    binding: &str,
    key_id: &str,
    secret: &str,
    timestamp: i64,
    nonce: &str,
    body: &[u8],
    signature_override: Option<&str>,
) -> (StatusCode, Value) {
    let signature = event_signature(timestamp, nonce, binding, body, secret);
    let signature = signature_override.unwrap_or(&signature);
    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/v1/integrations/events/{binding}"))
        .header("content-type", "application/json")
        .header("x-z8-timestamp", timestamp.to_string())
        .header("x-z8-nonce", nonce)
        .header("x-z8-key-id", key_id)
        .header("x-z8-signature", signature)
        .body(Body::from(body.to_vec()))
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn integration_binding_api() {
    let (app, pool, state) = test_app().await;
    let c = Client {
        app: app.clone(),
        quiet: Default::default(),
    };
    let (alice, _) = register(&app, "alice").await;
    let (eve, _) = register(&app, "eve").await;
    let (bob, _) = register(&app, "bob").await;

    // Provisioning needs a loopback or HTTPS public base URL.
    let flow = create_flow(&c, &alice, hook_nodes()).await;
    let r1 = deploy(&c, &alice, &flow).await;
    let bind_body = |tenant: &str, source_ref: &str, flow: &str, rev: &str| {
        json!({"external_account_id": tenant,
               "source": {"kind": "queue", "ref": source_ref},
               "flow_id": flow, "deployment_revision_id": rev})
    };
    std::env::set_var("Z8_PUBLIC_BASE_URL", "http://public.example");
    let (status, _) = c
        .send(
            "POST",
            BINDINGS,
            &alice,
            Some(bind_body("t1", "source-1", &flow, &r1)),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "plain HTTP non-loopback");
    std::env::set_var("Z8_PUBLIC_BASE_URL", "http://localhost:5173");

    // Connector IDs and source kinds are resolved against the active registry.
    let (status, _) = c
        .send(
            "POST",
            "/api/v1/integrations/connectors/unknown/bindings",
            &alice,
            Some(bind_body("t-unknown", "source-1", &flow, &r1)),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown connector");
    let mut unsupported_source = bind_body("t-page", "source-1", &flow, &r1);
    unsupported_source["source"]["kind"] = json!("page");
    let (status, _) = c
        .send("POST", BINDINGS, &alice, Some(unsupported_source))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "unsupported source kind");
    let mut missing_source = bind_body("t-missing", "source-1", &flow, &r1);
    missing_source.as_object_mut().unwrap().remove("source");
    let (status, _) = c.send("POST", BINDINGS, &alice, Some(missing_source)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "missing source");

    // A different workspace cannot bind or rotate a foreign revision.
    let (status, _) = c
        .send(
            "POST",
            BINDINGS,
            &eve,
            Some(bind_body("t-eve", "source-1", &flow, &r1)),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Bind source-1 to r1: 201, no-store, one-time key + 64-hex secret.
    let (status, cache, created, _) = send_full(
        &app,
        "POST",
        BINDINGS,
        &alice,
        Some(bind_body("t1", "source-1", &flow, &r1)),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(cache.as_deref(), Some("no-store"));
    let binding = created["z8_binding_id"].as_str().unwrap().to_string();
    let key1 = created["key_id"].as_str().unwrap().to_string();
    let secret1 = created["secret"].as_str().unwrap().to_string();
    assert_eq!(secret1.len(), 64);
    assert!(secret1
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
    let (status, _) = c
        .send("POST", &format!("{BINDINGS}/{binding}/rotate"), &eve, None)
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "foreign workspace cannot rotate"
    );

    // Duplicate source binding conflicts.
    let (status, _) = c
        .send(
            "POST",
            BINDINGS,
            &alice,
            Some(bind_body("t1", "source-1", &flow, &r1)),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Redeploy r2: the binding stays pinned to r1.
    let r2 = deploy(&c, &alice, &flow).await;
    assert_ne!(r1, r2);
    let (pinned,): (String,) = sqlx::query_as(
        "SELECT deployment_revision_id FROM integration_bindings WHERE z8_binding_id = ?1",
    )
    .bind(&binding)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pinned, r1);

    // Signed ingress persists one run, deduplicates exact retries, and rejects
    // altered bodies, nonce replay, stale timestamps, and unauthenticated JSON.
    let timestamp = Utc::now().timestamp();
    let event = event_payload("event-1", "source-1", "first");
    let (status, accepted) = post_ingress(
        &app,
        &binding,
        &key1,
        &secret1,
        timestamp,
        &nonce(1),
        &event,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let run_id = accepted["run_id"].as_str().unwrap().to_string();
    assert!(!accepted.to_string().contains(&secret1));
    let (status, duplicate) = post_ingress(
        &app,
        &binding,
        &key1,
        &secret1,
        timestamp,
        &nonce(2),
        &event,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{duplicate}");
    assert_eq!(duplicate["run_id"], run_id);
    assert!(!duplicate.to_string().contains(&secret1));
    let (status, _) = post_ingress(
        &app,
        &binding,
        &key1,
        &secret1,
        timestamp,
        &nonce(1),
        &event,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "nonce replay");
    let conflict = event_payload("event-1", "source-1", "changed");
    let (status, _) = post_ingress(
        &app,
        &binding,
        &key1,
        &secret1,
        timestamp,
        &nonce(3),
        &conflict,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "changed raw body");
    let bad_signature = format!("sha256={}", "00".repeat(32));
    let (status, _) = post_ingress(
        &app,
        &binding,
        &key1,
        &secret1,
        timestamp,
        &nonce(4),
        &event,
        Some(&bad_signature),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "bad signature");
    let invalid_nonce = "g".repeat(32);
    let (status, _) = post_ingress(
        &app,
        &binding,
        &key1,
        &secret1,
        timestamp,
        &invalid_nonce,
        &event,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "invalid nonce");
    let (status, _) = post_ingress(
        &app,
        &binding,
        &key1,
        &secret1,
        timestamp - 301,
        &nonce(5),
        &event,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "stale timestamp");
    let (status, _) = post_ingress(
        &app,
        &binding,
        &key1,
        &secret1,
        timestamp,
        &nonce(6),
        b"not-json",
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "authenticated invalid JSON"
    );
    let wrong_source_ref = event_payload("event-wrong-source", "source-2", "first");
    let (status, _) = post_ingress(
        &app,
        &binding,
        &key1,
        &secret1,
        timestamp,
        &nonce(7),
        &wrong_source_ref,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "source reference mismatch");
    let v1_event = serde_json::to_vec(&json!({
        "schema_version": 1,
        "event_id": "legacy-event",
        "type": "record.created",
        "occurred_at": Utc::now().to_rfc3339(),
        "source": {"kind": "queue", "ref": "source-1"},
        "subject": {"record_id": "record-1"},
        "data": {},
    }))
    .unwrap();
    let (status, _) = post_ingress(
        &app,
        &binding,
        &key1,
        &secret1,
        timestamp,
        &nonce(12),
        &v1_event,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "legacy v1 envelope");

    let mut wrong_type: Value = serde_json::from_slice(&event).unwrap();
    wrong_type["type"] = json!("record.updated");
    let wrong_type = serde_json::to_vec(&wrong_type).unwrap();
    let (status, _) = post_ingress(
        &app,
        &binding,
        &key1,
        &secret1,
        timestamp,
        &nonce(13),
        &wrong_type,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "undeclared event type");

    let mut wrong_source: Value = serde_json::from_slice(&event).unwrap();
    wrong_source["source"]["kind"] = json!("page");
    let wrong_source = serde_json::to_vec(&wrong_source).unwrap();
    let (status, _) = post_ingress(
        &app,
        &binding,
        &key1,
        &secret1,
        timestamp,
        &nonce(14),
        &wrong_source,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "wrong source kind");

    let mut extra_subject: Value = serde_json::from_slice(&event).unwrap();
    extra_subject["subject"]["extra"] = json!("not declared");
    let extra_subject = serde_json::to_vec(&extra_subject).unwrap();
    let (status, _) = post_ingress(
        &app,
        &binding,
        &key1,
        &secret1,
        timestamp,
        &nonce(15),
        &extra_subject,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "extra subject field");

    let unknown_binding = Uuid::now_v7().to_string();
    let (status, _) = post_ingress(
        &app,
        &unknown_binding,
        &key1,
        &secret1,
        timestamp,
        &nonce(8),
        &event,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown binding");
    let oversized = vec![b'a'; 256 * 1024 + 1];
    let (status, _) = post_ingress(
        &app,
        &binding,
        &key1,
        &secret1,
        timestamp,
        &nonce(9),
        &oversized,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    // Fill the pending queue through SQLite to exercise the HTTP 429 path.
    let (workspace_text,): (String,) =
        sqlx::query_as("SELECT workspace_id FROM integration_bindings WHERE z8_binding_id = ?1")
            .bind(&binding)
            .fetch_one(&pool)
            .await
            .unwrap();
    let inserted = sqlx::query(
        "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 999) INSERT INTO integration_runs (run_id, workspace_id, binding_id, revision_id, event_body, status, created_at) SELECT printf('00000000-0000-0000-0000-%012x', n), ?1, ?2, ?3, '{}', 'queued', 'test' FROM seq",
    )
    .bind(&workspace_text)
    .bind(&binding)
    .bind(&r1)
    .execute(&pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(inserted, 999);
    let full_event = event_payload("event-full", "source-1", "first");
    let (status, _) = post_ingress(
        &app,
        &binding,
        &key1,
        &secret1,
        timestamp,
        &nonce(10),
        &full_event,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let removed = sqlx::query(
        "DELETE FROM integration_runs WHERE binding_id = ?1 AND workspace_id = ?2 AND event_body = '{}'",
    )
    .bind(&binding)
    .bind(&workspace_text)
    .execute(&pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(removed, 999);

    let workspace_id = Uuid::parse_str(&workspace_text).unwrap();
    let run_id_uuid = Uuid::parse_str(&run_id).unwrap();
    let worker = z8run_api::integrations::spawn_worker(Arc::clone(&state));
    let completed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = state
                .storage
                .integration_run_status_in_workspace(workspace_id, run_id_uuid)
                .await
                .unwrap()
                .unwrap();
            if matches!(
                status.status,
                z8run_storage::repository::IntegrationRunState::Completed
                    | z8run_storage::repository::IntegrationRunState::Failed
                    | z8run_storage::repository::IntegrationRunState::Indeterminate
            ) {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Integration worker did not finish the accepted run");
    assert_eq!(
        completed.status,
        z8run_storage::repository::IntegrationRunState::Completed,
        "{completed:?}"
    );
    assert_eq!(completed.revision_id, Uuid::parse_str(&r1).unwrap());
    let run_status_path = format!("/api/v1/integrations/runs/{run_id}");
    let (status, body) = c.send("GET", &run_status_path, &alice, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["revision_id"], r1);
    assert!(body.get("event_body").is_none());
    let (status, _) = c.send("GET", &run_status_path, &eve, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "foreign workspace run");

    // A legacy deployed snapshot without a webhook trigger is rejected.
    let manual = create_flow(
        &c,
        &alice,
        vec![json!({"id": "d", "data": {"type": "debug", "label": "d", "config": {}}})],
    )
    .await;
    let empty_revision = uuid::Uuid::now_v7().to_string();
    let inserted = sqlx::query(
        "INSERT INTO deployment_revisions (revision_id, flow_id, workspace_id, snapshot, created_at) SELECT ?1, id, workspace_id, data, 'test' FROM flows WHERE id = ?2",
    )
    .bind(&empty_revision)
    .bind(&manual)
    .execute(&pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(inserted, 1);
    let (status, body) = c
        .send(
            "POST",
            BINDINGS,
            &alice,
            Some(bind_body("t1", "source-empty", &manual, &empty_revision)),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["error"]["message"],
        "Pinned deployment must contain exactly one webhook trigger"
    );
    let (status, _) = c
        .send(
            "POST",
            BINDINGS,
            &alice,
            Some(bind_body("t1", "source-2", &manual, &r1)),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "foreign revision for flow");
    // A revision with multiple webhook triggers is ambiguous and cannot bind.
    let multiple = create_flow(
        &c,
        &alice,
        vec![
            json!({"id": "t1", "data": {"type": "webhook-trigger", "label": "one",
                "config": {"method": "POST", "path": "/one", "authType": "none"}}}),
            json!({"id": "t2", "data": {"type": "webhook-trigger", "label": "two",
                "config": {"method": "POST", "path": "/two", "authType": "none"}}}),
        ],
    )
    .await;
    let multiple_revision = deploy(&c, &alice, &multiple).await;
    let (status, _) = c
        .send(
            "POST",
            BINDINGS,
            &alice,
            Some(bind_body(
                "t1",
                "source-multiple",
                &multiple,
                &multiple_revision,
            )),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "multiple webhook triggers");

    // Rotate: new key once; a second rotation before retiring is 409.
    let rotate = format!("{BINDINGS}/{binding}/rotate");
    let (status, cache, rotated, _) = send_full(&app, "POST", &rotate, &alice, None).await;
    assert_eq!(status, StatusCode::CREATED, "{rotated}");
    assert_eq!(cache.as_deref(), Some("no-store"));
    let key2 = rotated["key_id"].as_str().unwrap().to_string();
    let secret2 = rotated["secret"].as_str().unwrap().to_string();
    assert_ne!(key1, key2);
    assert_ne!(secret1, secret2);
    let (status, _) = c.send("POST", &rotate, &alice, None).await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Only the retiring key can be retired; the active one stays usable.
    let (status, _) = c
        .send(
            "DELETE",
            &format!("{BINDINGS}/{binding}/keys/{key2}"),
            &alice,
            None,
        )
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "active key is not retireable"
    );
    let (status, body) = c
        .send(
            "DELETE",
            &format!("{BINDINGS}/{binding}/keys/{key1}"),
            &alice,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let retired_event = event_payload("event-retired-key", "source-1", "first");
    let (status, _) = post_ingress(
        &app,
        &binding,
        &key1,
        &secret1,
        Utc::now().timestamp(),
        &nonce(11),
        &retired_event,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "retired key");
    let states: Vec<(String, String)> =
        sqlx::query_as("SELECT key_id, state FROM integration_keys WHERE binding_id = ?1")
            .bind(&binding)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(states.contains(&(key1.clone(), "disabled".into())));
    assert!(states.contains(&(key2.clone(), "active".into())));
    // With the old key retired, rotation works again.
    let (status, again, _, _) = send_full(&app, "POST", &rotate, &alice, None).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(again.as_deref(), Some("no-store"));

    // Owner-only: an editor member gets 403 on every provisioning route.
    let (_, _, alice_session, _) = send_full(&app, "GET", "/auth/me", &alice, None).await;
    let alice_ws = alice_session["active_workspace_id"].as_str().unwrap();
    let (status, _) = c
        .send(
            "POST",
            &format!("/api/v1/workspaces/{alice_ws}/members"),
            &alice,
            Some(json!({"email": "bob@example.com", "role": "editor"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let req = Request::builder()
        .method("POST")
        .uri("/auth/workspace")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bob}"))
        .body(Body::from(json!({"workspace_id": alice_ws}).to_string()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let bob_editor = res
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .strip_prefix("z8_session=")
        .unwrap()
        .to_string();
    let (status, body) = c.send("GET", &run_status_path, &bob_editor, None).await;
    assert_eq!(status, StatusCode::OK, "workspace member status: {body}");
    assert_eq!(body["status"], "completed");
    let (status, _) = c
        .send(
            "POST",
            &format!("/api/v1/workspaces/{alice_ws}/members"),
            &alice,
            Some(json!({"email": "eve@example.com", "role": "viewer"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let req = Request::builder()
        .method("POST")
        .uri("/auth/workspace")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {eve}"))
        .body(Body::from(json!({"workspace_id": alice_ws}).to_string()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let eve_viewer = res
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .strip_prefix("z8_session=")
        .unwrap()
        .to_string();
    let (status, body) = c.send("GET", &run_status_path, &eve_viewer, None).await;
    assert_eq!(status, StatusCode::OK, "viewer status: {body}");
    assert_eq!(body["status"], "completed");
    for (method, uri, body) in [
        (
            "POST",
            BINDINGS.to_string(),
            Some(bind_body("t1", "v9", &flow, &r1)),
        ),
        ("POST", rotate.clone(), None),
        ("DELETE", format!("{BINDINGS}/{binding}/keys/{key1}"), None),
        ("DELETE", format!("{BINDINGS}/{binding}"), None),
    ] {
        let (status, _) = c.send(method, &uri, &bob_editor, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
    }

    // Host-only secrets: hidden from listing, 404 on read/write/delete for
    // owner and editor, and a canvas `vault:` reference fails generic 400.
    let (status, ordinary) = c
        .send(
            "POST",
            "/api/v1/vault",
            &alice,
            Some(json!({"key": "ordinary", "value": "plain"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{ordinary}");
    for token in [&alice, &bob_editor] {
        let (status, list) = c.send("GET", "/api/v1/vault", token, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list["keys"], json!(["ordinary"]));
        for key in [format!(
            "__integrations/sample/bindings/{binding}/keys/{key2}"
        )] {
            let encoded = key.replace('/', "%2F");
            for (method, uri, body) in [
                ("GET", format!("/api/v1/vault/{encoded}"), None),
                ("DELETE", format!("/api/v1/vault/{encoded}"), None),
                (
                    "POST",
                    "/api/v1/vault".to_string(),
                    Some(json!({"key": key, "value": "overwrite"})),
                ),
            ] {
                let (status, _) = c.send(method, &uri, token, body).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
            }
        }
    }

    let nested = vec![
        json!({"id": "t", "data": {"type": "webhook-trigger", "label": "t",
        "config": {"method": "POST", "path": "/", "authType": "none",
                   "headers": [{"v": format!("vault:__integrations/sample/bindings/{binding}/keys/{key2}")}]}}}),
        json!({"id": "d", "data": {"type": "debug", "label": "d", "config": {}}}),
    ];
    let leaky = create_flow(&c, &alice, nested).await;
    let (status, body) = c
        .send(
            "POST",
            &format!("/api/v1/flows/{leaky}/start"),
            &alice,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["message"], "Reserved vault reference");

    // An active bound flow cannot be deleted; r1 survives the attempt.
    let (status, _) = c
        .send("DELETE", &format!("/api/v1/flows/{flow}"), &alice, None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (revisions,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM deployment_revisions WHERE revision_id = ?1")
            .bind(&r1)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(revisions, 1);

    // Disabling the binding retires all keys and removes their secrets; a
    // disabled binding cannot rotate.
    let (status, body) = c
        .send("DELETE", &format!("{BINDINGS}/{binding}"), &alice, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (live,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM integration_keys WHERE binding_id = ?1 AND state != 'disabled'",
    )
    .bind(&binding)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(live, 0);
    let (secrets,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM credentials WHERE key LIKE '__integrations/sample/bindings/%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(secrets, 0);
    let (status, _) = c.send("POST", &rotate, &alice, None).await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Secrets only ever appear in the one-time creation/rotation responses.
    for text in c.quiet.borrow().iter() {
        for secret in [&secret1, &secret2] {
            assert!(!text.contains(secret.as_str()), "secret leaked: {text}");
        }
    }
    worker.abort();
}
