//! Flow-job API contract: manual starts enqueue, scheduled starts validate and persist,
//! and stopping a scheduled flow retires its deployment atomically.

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;
use z8run_api::{build_router, state::AppState};
use z8run_storage::credential_vault::SqliteCredentialVault;
use z8run_storage::sqlite::SqliteStorage;

async fn test_app() -> (Router, sqlx::SqlitePool) {
    for var in [
        "Z8_RATE_LIMIT_API",
        "Z8_RATE_LIMIT_AUTH",
        "Z8_RATE_LIMIT_HOOK",
    ] {
        std::env::set_var(var, "0");
    }
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let storage = Arc::new(SqliteStorage::from_pool(pool.clone()));
    storage.migrate().await.unwrap();
    let vault = Arc::new(SqliteCredentialVault::new(
        pool.clone(),
        "flow-job-test-vault",
    ));
    let state = Arc::new(AppState::new(
        storage.clone(),
        storage.clone(),
        storage.clone(),
        storage,
        vault,
        z8run_api::state::AppStateConfig {
            jwt_secret: "flow-job-test-jwt-secret".to_string(),
            port: 0,
            cluster: None,
        },
    ));
    z8run_core::nodes::register_builtin_nodes(&state.engine).await;
    state.register_resonate_node().await;
    (build_router(state), pool)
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
        request = request.header("authorization", format!("Bearer {token}"));
    }
    if body.is_some() {
        request = request.header("content-type", "application/json");
    }
    let request = request
        .body(body.map_or_else(Body::empty, |value| Body::from(value.to_string())))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn register(app: &Router) -> String {
    let request = Request::builder()
        .method("POST")
        .uri("/auth/register")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "email": "flow-jobs@example.com",
                "username": "flow-jobs",
                "password": "password123"
            })
            .to_string(),
        ))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response
        .headers()
        .get("set-cookie")
        .and_then(|value| value.to_str().ok())
        .and_then(|cookie| cookie.split(';').next())
        .and_then(|cookie| cookie.strip_prefix("z8_session="))
        .expect("session cookie")
        .to_string()
}

async fn create_flow(app: &Router, token: &str, name: &str, nodes: Vec<Value>) -> String {
    let (status, body) = send(
        app,
        "POST",
        "/api/v1/flows",
        Some(token),
        Some(json!({"name": name})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create flow: {body}");
    let id = body["id"].as_str().unwrap().to_string();
    let (status, current) = send(
        app,
        "GET",
        &format!("/api/v1/flows/{id}"),
        Some(token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "get flow: {current}");
    let (status, body) = send(
        app,
        "PUT",
        &format!("/api/v1/flows/{id}"),
        Some(token),
        Some(json!({
            "expected_revision": current["revision"],
            "canvas_nodes": nodes,
            "canvas_edges": []
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "save flow: {body}");
    id
}

fn node(id: &str, kind: &str, config: Value) -> Value {
    json!({"id": id, "data": {"type": kind, "label": id, "config": config}})
}

#[tokio::test]
async fn flow_jobs_queue_manual_runs_validate_schedules_and_stop_atomically() {
    let (app, pool) = test_app().await;
    let token = register(&app).await;

    let manual = create_flow(
        &app,
        &token,
        "manual",
        vec![node("work", "debug", json!({}))],
    )
    .await;
    let (status, body) = send(
        &app,
        "POST",
        &format!("/api/v1/flows/{manual}/start"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "start manual flow: {body}");
    assert_eq!(body["status"], "queued");
    let queued: (String, String, String) =
        sqlx::query_as("SELECT job_id, status, trace_id FROM flow_jobs WHERE flow_id = ?1")
            .bind(&manual)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(queued.0, body["trace_id"].as_str().unwrap());
    assert_eq!(queued.1, "queued");
    assert_eq!(queued.2, body["trace_id"].as_str().unwrap());

    for (name, kind, config) in [
        (
            "bad-cron",
            "cron-trigger",
            json!({"cron": "60 60 32 13 8", "timezone": "UTC"}),
        ),
        (
            "bad-zone",
            "cron-trigger",
            json!({"cron": "0 * * * *", "timezone": "Not/AZone"}),
        ),
        (
            "short-timer",
            "timer",
            json!({"interval": 50, "unit": "ms"}),
        ),
        (
            "bad-timer-unit",
            "timer",
            json!({"interval": 5000, "unit": "hours"}),
        ),
    ] {
        let id = create_flow(&app, &token, name, vec![node("trigger", kind, config)]).await;
        let (status, _) = send(
            &app,
            "POST",
            &format!("/api/v1/flows/{id}/start"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "invalid schedule {name}");
    }

    let scheduled = create_flow(
        &app,
        &token,
        "scheduled",
        vec![node(
            "trigger",
            "cron-trigger",
            json!({"cron": "0 * * * *", "timezone": "UTC"}),
        )],
    )
    .await;
    let (status, body) = send(
        &app,
        "POST",
        &format!("/api/v1/flows/{scheduled}/start"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "start scheduled flow: {body}");
    assert_eq!(body["status"], "scheduled");
    let schedule_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM flow_schedules WHERE flow_id = ?1")
            .bind(&scheduled)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(schedule_count, 1);

    let (status, body) = send(
        &app,
        "POST",
        &format!("/api/v1/flows/{scheduled}/stop"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "stop scheduled flow: {body}");
    let schedule_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM flow_schedules WHERE flow_id = ?1")
            .bind(&scheduled)
            .fetch_one(&pool)
            .await
            .unwrap();
    let deployment_revision: Option<String> =
        sqlx::query_scalar("SELECT revision_id FROM flow_deployments WHERE flow_id = ?1")
            .bind(&scheduled)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(schedule_count, 0);
    assert_eq!(deployment_revision, None);
}
