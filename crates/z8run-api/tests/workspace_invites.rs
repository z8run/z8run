//! Workspace member list and invite links end to end. One test: `AppState`
//! and the rate limiters are process-wide.

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;

use z8run_api::{build_router, state::AppState};
use z8run_storage::credential_vault::SqliteCredentialVault;
use z8run_storage::sqlite::SqliteStorage;

const JWT_SECRET: &str = "workspace-invites-test-jwt-secret";

struct Resp {
    status: StatusCode,
    body: Value,
    cookie_token: Option<String>,
}

async fn test_app() -> (Router, Arc<AppState>, sqlx::SqlitePool) {
    for var in [
        "Z8_RATE_LIMIT_API",
        "Z8_RATE_LIMIT_AUTH",
        "Z8_RATE_LIMIT_HOOK",
    ] {
        std::env::set_var(var, "0");
    }
    std::env::set_var("Z8_CORS_ORIGINS", "http://allowed.test");
    std::env::remove_var("Z8_COOKIE_SECURE");
    std::env::remove_var("Z8_PUBLIC_BASE_URL");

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
    z8run_core::nodes::register_builtin_nodes(&state.engine).await;
    state.register_resonate_node().await;
    (build_router(Arc::clone(&state)), state, pool)
}

async fn call(app: &Router, req: Request<Body>) -> Resp {
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let cookie_token = res
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|c| c.split(';').next())
        .and_then(|kv| kv.strip_prefix("z8_session="))
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    Resp {
        status,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        cookie_token,
    }
}

fn json_request(method: &str, uri: &str, body: Option<Value>) -> axum::http::request::Builder {
    let b = Request::builder().method(method).uri(uri);
    if body.is_some() {
        b.header("content-type", "application/json")
    } else {
        b
    }
}

/// Bearer-authenticated request.
async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let req = json_request(method, uri, body.clone())
        .header("authorization", format!("Bearer {token}"))
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let r = call(app, req).await;
    (r.status, r.body)
}

async fn register(app: &Router, name: &str) -> (String, String) {
    let req = json_request(
        "POST",
        "/auth/register",
        Some(json!({})),
    )
    .body(Body::from(
        json!({"email": format!("{name}@example.com"), "username": name, "password": "password123"})
            .to_string(),
    ))
    .unwrap();
    let r = call(app, req).await;
    assert_eq!(r.status, StatusCode::OK, "register {name}: {}", r.body);
    (
        r.cookie_token.unwrap(),
        r.body["user"]["id"].as_str().unwrap().to_string(),
    )
}

#[tokio::test]
async fn invite_links_grant_membership() {
    let (app, _state, _pool) = test_app().await;
    let (owner, owner_id) = register(&app, "inv_owner").await;
    let (bob, bob_id) = register(&app, "inv_bob").await;
    let (carol, _) = register(&app, "inv_carol").await;
    let (_, ws_list) = send(&app, "GET", "/api/v1/workspaces", &owner, None).await;
    let ws = ws_list["workspaces"][0]["id"].as_str().unwrap().to_string();

    // Owner creates a single-use editor invite.
    let (st, inv) = send(
        &app,
        "POST",
        &format!("/api/v1/workspaces/{ws}/invites"),
        &owner,
        Some(json!({"role": "editor"})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{inv}");
    let token = inv["token"].as_str().unwrap().to_string();
    assert!(token.starts_with("z8inv_") && token.len() == 49);
    assert_eq!(inv["url"], format!("/invite/{token}"));
    assert_eq!(inv["max_uses"], 1);

    // Preview, accept, and membership appears with the role.
    let (st, prev) = send(&app, "GET", &format!("/api/v1/invites/{token}"), &bob, None).await;
    assert_eq!(st, StatusCode::OK, "{prev}");
    assert_eq!(prev["role"], "editor");
    let (st, acc) = send(
        &app,
        "POST",
        &format!("/api/v1/invites/{token}/accept"),
        &bob,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{acc}");
    assert_eq!(acc["workspace_id"], ws);
    let (st, members) = send(
        &app,
        "GET",
        &format!("/api/v1/workspaces/{ws}/members"),
        &bob,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(members["members"].as_array().unwrap().iter().any(|m| {
        m["user_id"] == bob_id.as_str() && m["role"] == "editor" && m["source"] == "manual"
    }));
    assert!(members["members"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["user_id"] == owner_id.as_str() && m["role"] == "owner"));

    // Exhausted: a third user gets the uniform 404; already-member is 409
    // only for a still-valid invite.
    let (st, body) = send(
        &app,
        "POST",
        &format!("/api/v1/invites/{token}/accept"),
        &carol,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"]["message"], "Invite is invalid or expired");
    let (_, listed) = send(
        &app,
        "GET",
        &format!("/api/v1/workspaces/{ws}/invites"),
        &owner,
        None,
    )
    .await;
    assert_eq!(listed["invites"][0]["status"], "exhausted");
    assert!(listed["invites"][0].get("token").is_none());

    // Email-pinned invite: wrong user 403; unlimited needs no email.
    let (st, pinned) = send(
        &app,
        "POST",
        &format!("/api/v1/workspaces/{ws}/invites"),
        &owner,
        Some(json!({"role": "viewer", "email": "inv_carol@example.com", "max_uses": null})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{pinned}");
    let (_, pinned) = send(
        &app,
        "POST",
        &format!("/api/v1/workspaces/{ws}/invites"),
        &owner,
        Some(json!({"role": "viewer", "email": "INV_Carol@example.com"})),
    )
    .await;
    let ptoken = pinned["token"].as_str().unwrap();
    let wrong = register(&app, "inv_dave").await.0;
    let (st, body) = send(
        &app,
        "POST",
        &format!("/api/v1/invites/{ptoken}/accept"),
        &wrong,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{body}");
    let (st, _) = send(
        &app,
        "POST",
        &format!("/api/v1/invites/{ptoken}/accept"),
        &carol,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Revoked invites die; non-owners cannot create or list them.
    let (_, rev) = send(
        &app,
        "POST",
        &format!("/api/v1/workspaces/{ws}/invites"),
        &owner,
        Some(json!({"role": "viewer"})),
    )
    .await;
    let rev_token = rev["token"].as_str().unwrap();
    let (st, _) = send(
        &app,
        "DELETE",
        &format!(
            "/api/v1/workspaces/{ws}/invites/{}",
            rev["id"].as_str().unwrap()
        ),
        &owner,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = send(
        &app,
        "GET",
        &format!("/api/v1/invites/{rev_token}"),
        &wrong,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = send(
        &app,
        "POST",
        &format!("/api/v1/workspaces/{ws}/invites"),
        &bob,
        Some(json!({"role": "viewer"})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Malformed or unknown tokens: uniform 404.
    let (st, _) = send(&app, "GET", "/api/v1/invites/not-a-token", &wrong, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let unknown = format!("z8inv_{}", "A".repeat(43));
    let (st, _) = send(
        &app,
        "GET",
        &format!("/api/v1/invites/{unknown}"),
        &wrong,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    // Members list is 404 for non-members.
    let (st, _) = send(
        &app,
        "GET",
        &format!("/api/v1/workspaces/{ws}/members"),
        &wrong,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}
