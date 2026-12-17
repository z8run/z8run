//! OpenAPI spec library routes.

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;

use z8run_api::{build_router, state::AppState};
use z8run_storage::credential_vault::SqliteCredentialVault;
use z8run_storage::sqlite::SqliteStorage;

async fn test_app() -> Router {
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
    let vault = Arc::new(SqliteCredentialVault::new(pool, "test-vault-secret"));
    let state = Arc::new(AppState::new(
        storage.clone(),
        storage.clone(),
        storage.clone(),
        storage,
        vault,
        z8run_api::state::AppStateConfig {
            jwt_secret: "openapi-specs-test-jwt-secret".to_string(),
            port: 0,
            cluster: None,
        },
    ));
    build_router(state)
}

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value, Option<String>) {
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
    let cookie = res
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|c| c.split(';').next())
        .and_then(|kv| kv.strip_prefix("z8_session="))
        .map(str::to_string);
    let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        cookie,
    )
}

/// Registers a user; returns `(session token, user id)`.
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
    assert_eq!(res.status(), StatusCode::OK);
    let token = res
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|c| c.split(';').next())
        .and_then(|kv| kv.strip_prefix("z8_session="))
        .unwrap()
        .to_string();
    let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    (token, body["user"]["id"].as_str().unwrap().to_string())
}

fn spec() -> Value {
    json!({
        "openapi": "3.0.3",
        "info": {"title": "Pets", "version": "1.0"},
        "servers": [{"url": "https://pets.example.com"}],
        "paths": {"/pets/{id}": {"get": {
            "operationId": "getPet",
            "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
            "responses": {"200": {"description": "ok"}}
        }}}
    })
}

#[tokio::test]
async fn openapi_spec_library() {
    let app = test_app().await;
    let (alice, _) = register(&app, "alice").await;
    let (bob, _) = register(&app, "bob").await;

    // Alice's team workspace: bob is a viewer.
    let (_, team, _) = send(
        &app,
        "POST",
        "/api/v1/workspaces",
        &alice,
        Some(json!({"name": "team"})),
    )
    .await;
    let team_id = team["id"].as_str().unwrap().to_string();
    let (status, ..) = send(
        &app,
        "POST",
        &format!("/api/v1/workspaces/{team_id}/members"),
        &alice,
        Some(json!({"email": "bob@example.com", "role": "viewer"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, _, cookie) = send(
        &app,
        "POST",
        "/auth/workspace",
        &alice,
        Some(json!({"workspace_id": team_id})),
    )
    .await;
    let alice_t = cookie.unwrap();
    let (_, _, cookie) = send(
        &app,
        "POST",
        "/auth/workspace",
        &bob,
        Some(json!({"workspace_id": team_id})),
    )
    .await;
    let bob_t = cookie.unwrap();

    // Viewer cannot create; editor/owner can.
    let body = json!({"name": "  pets  ", "spec": spec()});
    let (status, ..) = send(
        &app,
        "POST",
        "/api/v1/openapi-specs",
        &bob_t,
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, created, _) = send(
        &app,
        "POST",
        "/api/v1/openapi-specs",
        &alice_t,
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["name"], "pets");
    assert_eq!(created["title"], "Pets");
    assert_eq!(created["operationCount"], 1);
    let id = created["id"].as_str().unwrap().to_string();

    // Duplicate name, bad name, bad spec.
    let (status, ..) = send(&app, "POST", "/api/v1/openapi-specs", &alice_t, Some(body)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, ..) = send(
        &app,
        "POST",
        "/api/v1/openapi-specs",
        &alice_t,
        Some(json!({"name": " ", "spec": spec()})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, ..) = send(
        &app,
        "POST",
        "/api/v1/openapi-specs",
        &alice_t,
        Some(json!({"name": "old", "spec": {"swagger": "2.0"}})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Viewer reads; operations carry camelCase fields.
    let (status, list, _) = send(&app, "GET", "/api/v1/openapi-specs", &bob_t, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["specs"].as_array().unwrap().len(), 1);
    let (status, ops, _) = send(
        &app,
        "GET",
        &format!("/api/v1/openapi-specs/{id}/operations"),
        &bob_t,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ops["servers"][0], "https://pets.example.com");
    assert_eq!(ops["operations"][0]["operationId"], "getPet");
    assert_eq!(ops["operations"][0]["parameters"][0]["location"], "path");

    // Workspace scoping: bob's personal workspace cannot see or delete it.
    let (status, ..) = send(
        &app,
        "GET",
        &format!("/api/v1/openapi-specs/{id}/operations"),
        &bob,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, ..) = send(
        &app,
        "DELETE",
        &format!("/api/v1/openapi-specs/{id}"),
        &bob,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Viewer cannot delete; editor can.
    let (status, ..) = send(
        &app,
        "DELETE",
        &format!("/api/v1/openapi-specs/{id}"),
        &bob_t,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, ..) = send(
        &app,
        "DELETE",
        &format!("/api/v1/openapi-specs/{id}"),
        &alice_t,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, list, _) = send(&app, "GET", "/api/v1/openapi-specs", &alice_t, None).await;
    assert!(list["specs"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn openapi_node_rejects_raw_auth_token() {
    let app = test_app().await;
    let (alice, _) = register(&app, "alice").await;
    let (_, flow, _) = send(
        &app,
        "POST",
        "/api/v1/flows",
        &alice,
        Some(json!({"name": "f"})),
    )
    .await;
    let uri = format!("/api/v1/flows/{}", flow["id"].as_str().unwrap());
    let save = |token: &str| {
        json!({"expected_revision": 1, "canvas_nodes": [{"id": "n", "data": {
            "type": "openapi", "config": {"auth": {"type": "bearer", "token": token}}}}],
            "canvas_edges": []})
    };
    for bad in ["raw-secret", "vault:"] {
        let (status, ..) = send(&app, "PUT", &uri, &alice, Some(save(bad))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }
    let (status, body, _) = send(&app, "PUT", &uri, &alice, Some(save("vault:api-key"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn openapi_spec_over_2_mib_is_rejected() {
    let app = test_app().await;
    let (alice, _) = register(&app, "alice").await;
    let mut spec = spec();
    spec["x-padding"] = json!("a".repeat(2 * 1024 * 1024 + 1));
    let (status, ..) = send(
        &app,
        "POST",
        "/api/v1/openapi-specs",
        &alice,
        Some(json!({"name": "big", "spec": spec})),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}
