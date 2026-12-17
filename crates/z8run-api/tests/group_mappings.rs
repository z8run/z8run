//! OIDC group -> workspace role mapping end to end against the local mock
//! provider. One test: `AppState` and the rate limiters are process-wide.

#[path = "common/oidc_mock.rs"]
mod oidc_mock;

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;

use oidc_mock::{Identity, MockConfig, MockOidc};
use z8run_api::oidc::{OidcConfig, OidcProvider};
use z8run_api::{build_router, state::AppState};
use z8run_storage::credential_vault::SqliteCredentialVault;
use z8run_storage::sqlite::SqliteStorage;

const BASE: &str = "http://localhost:7700";
const CLIENT_ID: &str = "test-client";
const CLIENT_SECRET: &str = "mock-only-value";

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    cookie: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost:7700");
    if body.is_some() {
        b = b.header("content-type", "application/json");
    }
    if let Some(t) = token {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    if let Some(c) = cookie {
        b = b.header("cookie", c);
    }
    let req = b
        .body(body.map_or_else(Body::empty, |v| Body::from(v.to_string())))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let (status, headers) = (res.status(), res.headers().clone());
    let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    (
        status,
        headers,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn api(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let (s, _, b) = call(app, method, uri, Some(token), None, body).await;
    (s, b)
}

async fn sso_login(app: &Router, mock: &MockOidc, id: &Identity) -> String {
    let (status, headers, _) = call(
        app,
        "GET",
        "/auth/oidc/start?return_to=%2F",
        None,
        None,
        None,
    )
    .await;
    assert!(status.is_redirection());
    let authorize = headers["location"].to_str().unwrap().to_owned();
    let q: std::collections::HashMap<_, _> = url::Url::parse(&authorize)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect();
    let cookie_name = format!(
        "z8_oidc_state_{}",
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
            q["state"].as_bytes()
        ))
    );
    let cb = mock.approve(&authorize, id).await;
    let (status, headers, _) = call(
        app,
        "GET",
        cb.strip_prefix(BASE).unwrap(),
        None,
        Some(&format!("{cookie_name}=1")),
        None,
    )
    .await;
    assert!(status.is_redirection(), "callback: {status}");
    headers
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|c| {
            c.strip_prefix("z8_session=")?
                .split(';')
                .next()
                .map(str::to_owned)
        })
        .filter(|t| !t.is_empty())
        .expect("callback issued a session")
}

#[tokio::test]
async fn group_mapping_grants_and_revokes_access() {
    for var in [
        "Z8_RATE_LIMIT_API",
        "Z8_RATE_LIMIT_AUTH",
        "Z8_RATE_LIMIT_HOOK",
    ] {
        std::env::set_var(var, "0");
    }
    std::env::remove_var("Z8_COOKIE_SECURE");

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
    let mut state = Arc::new(AppState::new(
        storage.clone(),
        storage.clone(),
        storage.clone(),
        storage,
        vault,
        z8run_api::state::AppStateConfig {
            jwt_secret: "group-mappings-test-jwt-secret".to_string(),
            port: 0,
            cluster: None,
        },
    ));
    z8run_core::nodes::register_builtin_nodes(&state.engine).await;
    state.register_resonate_node().await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    let mock = MockOidc::start(
        listener,
        issuer.clone(),
        MockConfig {
            client_id: CLIENT_ID.into(),
            client_secret: CLIENT_SECRET.into(),
            redirect_uri: format!("{BASE}/auth/oidc/callback"),
        },
    )
    .await;
    for (k, v) in [
        ("Z8_OIDC_ISSUER", issuer.as_str()),
        ("Z8_OIDC_CLIENT_ID", CLIENT_ID),
        ("Z8_OIDC_CLIENT_SECRET", CLIENT_SECRET),
        ("Z8_PUBLIC_BASE_URL", BASE),
        (
            "Z8_OIDC_REDIRECT_URI",
            &format!("{BASE}/auth/oidc/callback"),
        ),
    ] {
        std::env::set_var(k, v);
    }
    let provider = OidcProvider::discover(OidcConfig::from_env().unwrap().unwrap())
        .await
        .unwrap();
    Arc::get_mut(&mut state).unwrap().oidc = Some(Arc::new(provider));
    let app = build_router(Arc::clone(&state));

    // Owner: local user with a shared team workspace.
    let (s, _, body) = call(
        &app,
        "POST",
        "/auth/register",
        None,
        None,
        Some(json!({"email": "owner@example.com", "username": "owner", "password": "password123"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let owner = body["token"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_default();
    let owner = if owner.is_empty() {
        let (_, h, _) = call(
            &app,
            "POST",
            "/auth/login",
            None,
            None,
            Some(json!({"email":"owner@example.com","password":"password123"})),
        )
        .await;
        h["set-cookie"]
            .to_str()
            .unwrap()
            .strip_prefix("z8_session=")
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    } else {
        owner
    };
    let (s, team) = api(
        &app,
        "POST",
        "/api/v1/workspaces",
        &owner,
        Some(json!({"name": "team"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{team}");
    let team_id = team["id"].as_str().unwrap().to_owned();
    let maps = format!("/api/v1/workspaces/{team_id}/group-mappings");

    // Validation: owner role and empty group are rejected.
    for bad in [
        json!({"oidc_group": "eng", "role": "owner"}),
        json!({"oidc_group": "  ", "role": "viewer"}),
    ] {
        assert_eq!(
            api(&app, "POST", &maps, &owner, Some(bad)).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    let (s, m) = api(
        &app,
        "POST",
        &maps,
        &owner,
        Some(json!({"oidc_group": "eng", "role": "editor"})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{m}");
    let mapping_id = m["id"].as_str().unwrap().to_owned();
    assert_eq!(
        api(
            &app,
            "POST",
            &maps,
            &owner,
            Some(json!({"oidc_group": "eng", "role": "viewer"}))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let (s, list) = api(&app, "GET", &maps, &owner, None).await;
    assert_eq!(
        (s, list["mappings"].as_array().unwrap().len()),
        (StatusCode::OK, 1)
    );

    // SSO user in group "eng" becomes an editor of the team workspace.
    let user = sso_login(
        &app,
        &mock,
        &Identity::new("sub-eng", "eng@idp.example").with_groups(json!(["eng"])),
    )
    .await;
    let (s, ws) = api(&app, "GET", "/api/v1/workspaces", &user, None).await;
    assert_eq!(s, StatusCode::OK);
    let entry = ws["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["id"] == team_id.as_str())
        .expect("mapped workspace listed");
    assert_eq!(entry["role"], "editor");
    let (s, b) = api(
        &app,
        "POST",
        "/auth/workspace",
        &user,
        Some(json!({"workspace_id": team_id})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (_, headers, _) = call(
        &app,
        "POST",
        "/auth/workspace",
        Some(&user),
        None,
        Some(json!({"workspace_id": team_id})),
    )
    .await;
    let team_token = headers
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|c| {
            c.strip_prefix("z8_session=")?
                .split(';')
                .next()
                .map(str::to_owned)
        })
        .expect("switch issues a session");
    let (s, b) = api(
        &app,
        "POST",
        "/api/v1/flows",
        &team_token,
        Some(json!({"name": "f"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");

    // Non-owners cannot use the mapping API (member -> 403, outsider -> 404).
    assert_eq!(
        api(&app, "GET", &maps, &team_token, None).await.0,
        StatusCode::FORBIDDEN
    );
    let outsider = sso_login(&app, &mock, &Identity::new("sub-out", "out@idp.example")).await;
    assert_eq!(
        api(&app, "GET", &maps, &outsider, None).await.0,
        StatusCode::NOT_FOUND
    );

    // Deleting the mapping revokes access immediately.
    let (s, b) = api(
        &app,
        "DELETE",
        &format!("{maps}/{mapping_id}"),
        &owner,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = api(&app, "GET", "/api/v1/flows", &team_token, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(
        b["error"]["message"],
        "Not a member of the active workspace"
    );
    assert_eq!(
        api(
            &app,
            "DELETE",
            &format!("{maps}/{mapping_id}"),
            &owner,
            None
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}
