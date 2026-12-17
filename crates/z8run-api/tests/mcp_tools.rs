//! POST /api/v1/mcp/tools fails closed without echoing the token or URL.

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

use z8run_api::{build_router, state::AppState};
use z8run_storage::credential_vault::SqliteCredentialVault;
use z8run_storage::sqlite::SqliteStorage;

async fn test_app() -> Router {
    std::env::set_var("Z8_RATE_LIMIT_AUTH", "0");
    std::env::set_var("Z8_RATE_LIMIT_API", "0");
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let storage = Arc::new(SqliteStorage::from_pool(pool.clone()));
    storage.migrate().await.unwrap();
    let vault = Arc::new(SqliteCredentialVault::new(pool, "test-vault-secret"));
    build_router(Arc::new(AppState::new(
        storage.clone(),
        storage.clone(),
        storage.clone(),
        storage,
        vault,
        z8run_api::state::AppStateConfig {
            jwt_secret: "mcp-tools-test-jwt-secret".to_string(),
            port: 0,
            cluster: None,
        },
    )))
}

async fn send_request(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> axum::response::Response {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    if body.is_some() {
        request = request.header("content-type", "application/json");
    }
    let body = body.map_or_else(String::new, |body| body.to_string());
    app.clone()
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap()
}

async fn send_json(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let response = send_request(app, method, uri, Some(token), body).await;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn register_user(app: &Router, email: &str, username: &str) -> String {
    let response = send_request(
        app,
        "POST",
        "/auth/register",
        None,
        Some(json!({"email": email, "username": username, "password": "password123"})),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .split_once('=')
        .unwrap()
        .1
        .to_string()
}

#[tokio::test]
async fn unsupported_scheme_returns_sanitized_502() {
    let app = test_app().await;
    let token = register_user(&app, "mcp@example.com", "mcpuser").await;
    let (status, body) = send_json(
        &app,
        "POST",
        "/api/v1/mcp/tools",
        &token,
        Some(json!({
            "serverUrl": "ftp://127.0.0.1:1/private-path",
            "bearerToken": "mcp-test-token"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    for leaked in ["mcp-test-token", "127.0.0.1", "private-path"] {
        assert!(
            !body.to_string().contains(leaked),
            "leaked {leaked}: {body}"
        );
    }
}

#[tokio::test]
async fn vault_tokens_are_workspace_scoped_and_raw_tokens_are_not_persisted() {
    let app = test_app().await;
    let alice = register_user(&app, "mcp-a@example.com", "mcpa").await;
    let bob = register_user(&app, "mcp-b@example.com", "mcpb").await;
    assert_eq!(
        send_json(
            &app,
            "POST",
            "/api/v1/vault",
            &bob,
            Some(json!({"key": "mcp-shared", "value": "mcp-vault-secret"})),
        )
        .await
        .0,
        StatusCode::OK
    );

    let (status, body) = send_json(
        &app,
        "POST",
        "/api/v1/mcp/tools",
        &alice,
        Some(json!({
            "serverUrl": "ftp://127.0.0.1:1/mcp",
            "bearerToken": "vault:mcp-shared"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!body.to_string().contains("mcp-vault-secret"));

    assert_eq!(
        send_json(
            &app,
            "POST",
            "/api/v1/mcp/tools",
            &alice,
            Some(json!({
                "serverUrl": "ftp://127.0.0.1:1/mcp",
                "bearerToken": "vault:__integrations/secret"
            })),
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    let (status, flow) = send_json(
        &app,
        "POST",
        "/api/v1/flows",
        &alice,
        Some(json!({"name": "MCP credentials"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let flow_id = flow["id"].as_str().unwrap();
    let raw_node = json!({
        "id": "mcp-node",
        "data": {"type": "mcp", "config": {"bearerToken": "mcp-test-token"}}
    });
    assert_eq!(
        send_json(
            &app,
            "PUT",
            &format!("/api/v1/flows/{flow_id}"),
            &alice,
            Some(json!({
                "expected_revision": 1,
                "canvas_nodes": [raw_node],
                "canvas_edges": []
            })),
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        send_json(
            &app,
            "POST",
            "/api/v1/flows/import",
            &alice,
            Some(json!({
                "flow": {
                    "name": "Imported MCP flow",
                    "canvas_nodes": [raw_node],
                    "canvas_edges": []
                }
            })),
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
}
