//! Workspace authorization end to end: signed workspace sessions, live
//! membership, roles, workspace-scoped vault/hook resolution, cookie Origin
//! checks and WebSocket isolation/revocation.
//!
//! One test on one `AppState` (the `http-out` responder map and rate limiters
//! are process-wide), so the whole scenario is a single function.

use std::future::IntoFuture;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tower::ServiceExt;

use z8run_api::{build_router, state::AppState};
use z8run_storage::credential_vault::SqliteCredentialVault;
use z8run_storage::repository::personal_workspace_id;
use z8run_storage::sqlite::SqliteStorage;

const JWT_SECRET: &str = "workspace-auth-test-jwt-secret";

struct Resp {
    status: StatusCode,
    body: Value,
    headers: HeaderMap,
    body_text: String,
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
    let headers = res.headers().clone();
    let cookie_token = res
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|c| c.split(';').next())
        .and_then(|kv| kv.strip_prefix("z8_session="))
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    let body_text = String::from_utf8_lossy(&bytes).into_owned();
    Resp {
        status,
        headers,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        body_text,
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

/// Cookie-authenticated request with explicit `Host`/`Origin` headers.
async fn send_cookie(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    origin: Option<&str>,
    body: Option<Value>,
) -> Resp {
    let mut b = json_request(method, uri, body.clone())
        .header("cookie", format!("z8_session={token}"))
        .header("host", "localhost:7700");
    if let Some(o) = origin {
        b = b.header("origin", o);
    }
    call(
        app,
        b.body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap(),
    )
    .await
}

async fn flows_with_workspace(app: &Router, token: &str, workspace: &str) -> Resp {
    let req = json_request("GET", "/api/v1/flows", None)
        .header("cookie", format!("z8_session={token}"))
        .header("host", "localhost:7700")
        .header("x-z8-workspace", workspace)
        .body(Body::empty())
        .unwrap();
    call(app, req).await
}

/// Registers a user; returns `(session token, user id)`.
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

/// Switches the session workspace; returns the response (new token in `cookie_token`).
async fn switch(app: &Router, token: &str, workspace_id: &str) -> Resp {
    let body = json!({ "workspace_id": workspace_id });
    let req = json_request("POST", "/auth/workspace", Some(body.clone()))
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(body.to_string()))
        .unwrap();
    call(app, req).await
}

async fn switch_for_flow(app: &Router, token: &str, flow_id: &str) -> Resp {
    let req = json_request("POST", &format!("/auth/workspace/for-flow/{flow_id}"), None)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    call(app, req).await
}

fn hook_trigger(auth: Value) -> Value {
    let mut config = json!({"method": "POST", "path": "/"});
    config
        .as_object_mut()
        .unwrap()
        .extend(auth.as_object().unwrap().clone());
    json!({"id": "t", "data": {"type": "webhook-trigger", "label": "t", "config": config}})
}

fn http_out_node() -> Value {
    json!({"id": "o", "data": {"type": "http-out", "label": "o", "config": {"statusCode": 202}}})
}

fn debug_node() -> Value {
    json!({"id": "d", "data": {"type": "debug", "label": "d", "config": {}}})
}

/// Creates a flow with `canvas_nodes` through the API; returns its id.
async fn create_flow(app: &Router, token: &str, nodes: Vec<Value>, edges: Vec<Value>) -> String {
    let (status, body) = send(
        app,
        "POST",
        "/api/v1/flows",
        token,
        Some(json!({"name": "f"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create flow: {body}");
    let id = body["id"].as_str().unwrap().to_string();
    let (status, body) = send(
        app,
        "PUT",
        &format!("/api/v1/flows/{id}"),
        token,
        Some(json!({"expected_revision": 1, "canvas_nodes": nodes, "canvas_edges": edges})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "save canvas: {body}");
    id
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

enum WsEvent {
    Text(Value),
    Closed,
    Quiet,
}

async fn ws_connect_with_origin(
    addr: std::net::SocketAddr,
    token: &str,
    origin: Option<&str>,
) -> Result<Ws, tokio_tungstenite::tungstenite::Error> {
    let mut req = format!("ws://{addr}/ws/engine")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("cookie", format!("z8_session={token}").parse().unwrap());
    if let Some(origin) = origin {
        req.headers_mut().insert("origin", origin.parse().unwrap());
    }
    tokio_tungstenite::connect_async(req)
        .await
        .map(|(ws, _)| ws)
}

async fn ws_connect(
    addr: std::net::SocketAddr,
    token: &str,
) -> Result<Ws, tokio_tungstenite::tungstenite::Error> {
    let origin = format!("http://{addr}");
    ws_connect_with_origin(addr, token, Some(&origin)).await
}

async fn ws_connect_subprotocol(
    addr: std::net::SocketAddr,
    token: &str,
) -> Result<Ws, tokio_tungstenite::tungstenite::Error> {
    let mut req = format!("ws://{addr}/ws/engine")
        .into_client_request()
        .unwrap();
    req.headers_mut().insert(
        "sec-websocket-protocol",
        format!("{}, {token}", z8run_api::ws::AUTH_PROTOCOL)
            .parse()
            .unwrap(),
    );
    tokio_tungstenite::connect_async(req)
        .await
        .map(|(ws, _)| ws)
}

async fn ws_next(ws: &mut Ws, wait: Duration) -> WsEvent {
    loop {
        match tokio::time::timeout(wait, ws.next()).await {
            Err(_) => return WsEvent::Quiet,
            Ok(None) | Ok(Some(Err(_))) | Ok(Some(Ok(Message::Close(_)))) => {
                return WsEvent::Closed
            }
            Ok(Some(Ok(Message::Text(t)))) => {
                return WsEvent::Text(serde_json::from_str(t.as_str()).unwrap())
            }
            Ok(Some(Ok(_))) => {} // ping/pong
        }
    }
}

/// Reads until quiet or closed; returns whether the socket closed.
async fn ws_drain(ws: &mut Ws) -> bool {
    loop {
        match ws_next(ws, Duration::from_millis(500)).await {
            WsEvent::Text(_) => {}
            WsEvent::Quiet => return false,
            WsEvent::Closed => return true,
        }
    }
}

#[tokio::test]
async fn workspace_authorization() {
    let (app, _state, pool) = test_app().await;

    let (alice_p, alice_id) = register(&app, "alice").await;
    let (bob_p, bob_id) = register(&app, "bob").await;
    let (carol_p, carol_id) = register(&app, "carol").await;
    let (eve_p, _eve_id) = register(&app, "eve").await;
    let (dave_p, dave_id) = register(&app, "dave").await;
    let alice_ws = personal_workspace_id(alice_id.parse().unwrap()).to_string();
    let bob_ws = personal_workspace_id(bob_id.parse().unwrap()).to_string();

    // ── Sessions carry the workspace; /auth/session and /auth/me expose it.
    let (status, body) = send(&app, "GET", "/auth/me", &alice_p, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["active_workspace_id"], alice_ws.as_str());
    assert_eq!(body["workspace_role"], "owner");
    let (_, body) = send(&app, "GET", "/auth/session", &alice_p, None).await;
    assert_eq!(body["user"]["active_workspace_id"], alice_ws.as_str());
    assert_eq!(body["user"]["workspace_role"], "owner");

    // ── A token without the signed workspace claim (pre-workspace) is 401.
    let now = chrono::Utc::now().timestamp();
    let legacy = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &json!({"sub": alice_id, "name": "alice", "email": "alice@example.com",
                "roles": ["user"], "exp": now + 3600, "iat": now}),
        &jsonwebtoken::EncodingKey::from_secret(JWT_SECRET.as_bytes()),
    )
    .unwrap();
    assert_eq!(
        send(&app, "GET", "/api/v1/flows", &legacy, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(&app, "GET", "/auth/me", &legacy, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (_, body) = send(&app, "GET", "/auth/session", &legacy, None).await;
    assert!(body["user"].is_null());

    // ── Workspace creation, listing and owner-only member management.
    let (status, team) = send(
        &app,
        "POST",
        "/api/v1/workspaces",
        &alice_p,
        Some(json!({"name": "team"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{team}");
    assert_eq!(team["role"], "owner");
    let team_ws = team["id"].as_str().unwrap().to_string();
    assert_eq!(
        send(
            &app,
            "POST",
            "/api/v1/workspaces",
            &alice_p,
            Some(json!({"name": "  "}))
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let (_, list) = send(&app, "GET", "/api/v1/workspaces", &alice_p, None).await;
    let names: Vec<&str> = list["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 2);
    assert!(names.contains(&"team"));

    let members = format!("/api/v1/workspaces/{team_ws}/members");
    let add = |email: &str, role: &str| Some(json!({"email": email, "role": role}));
    assert_eq!(
        send(
            &app,
            "POST",
            &members,
            &alice_p,
            add("bob@example.com", "viewer")
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        send(
            &app,
            "POST",
            &members,
            &alice_p,
            add("carol@example.com", "editor")
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        send(
            &app,
            "POST",
            &members,
            &alice_p,
            add("bob@example.com", "editor")
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let missing_email = "nobody@example.com";
    let missing_body = json!({"email": missing_email, "role": "viewer"});
    let missing_user = call(
        &app,
        json_request("POST", &members, Some(missing_body.clone()))
            .header("authorization", format!("Bearer {alice_p}"))
            .body(Body::from(missing_body.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(missing_user.status, StatusCode::NOT_FOUND);
    assert!(!missing_user.body_text.contains(missing_email));
    assert_eq!(
        send(
            &app,
            "POST",
            &members,
            &alice_p,
            add("eve@example.com", "owner")
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    // Only owners administer; a non-member can't even tell the workspace exists.
    let (carol_team_probe, _) = (switch(&app, &carol_p, &team_ws).await, ());
    assert_eq!(carol_team_probe.status, StatusCode::OK);
    let carol_t = carol_team_probe.cookie_token.unwrap();
    assert_eq!(
        send(
            &app,
            "POST",
            &members,
            &carol_t,
            add("eve@example.com", "viewer")
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(
            &app,
            "POST",
            &members,
            &eve_p,
            add("eve@example.com", "viewer")
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            &app,
            "DELETE",
            &format!("{members}/{bob_id}"),
            &carol_t,
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    // ── Switching: membership-checked, reissues the signed workspace.
    let r = switch(&app, &alice_p, &team_ws).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["user"]["active_workspace_id"], team_ws.as_str());
    assert_eq!(r.body["user"]["workspace_role"], "owner");
    let cookie = r.headers.get("set-cookie").unwrap().to_str().unwrap();
    assert!(
        cookie.contains("HttpOnly") && cookie.contains("SameSite=Lax") && cookie.contains("Path=/"),
        "{cookie}"
    );
    let alice_t = r.cookie_token.unwrap();
    assert_eq!(
        switch(&app, &bob_p, &alice_ws).await.status,
        StatusCode::NOT_FOUND,
        "bob is not in alice's personal workspace"
    );
    assert_eq!(
        switch(&app, &bob_p, &uuid::Uuid::now_v7().to_string())
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let r = switch(&app, &bob_p, &team_ws).await;
    assert_eq!(r.body["user"]["workspace_role"], "viewer");
    let bob_t = r.cookie_token.unwrap();

    let mismatch = flows_with_workspace(&app, &alice_t, &alice_ws).await;
    assert_eq!(mismatch.status, StatusCode::CONFLICT);
    assert_eq!(
        mismatch
            .headers
            .get("x-z8-workspace-mismatch")
            .and_then(|value| value.to_str().ok()),
        Some("1")
    );
    assert_eq!(
        flows_with_workspace(&app, &alice_t, &team_ws).await.status,
        StatusCode::OK
    );
    assert_eq!(
        flows_with_workspace(&app, &alice_t, "not-a-uuid")
            .await
            .status,
        StatusCode::BAD_REQUEST
    );

    // Optimistic saves expose the current revision to both editors.
    let (status, created) = send(
        &app,
        "POST",
        "/api/v1/flows",
        &alice_t,
        Some(json!({"name": "revision check"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create revision flow: {created}");
    let revision_flow = created["id"].as_str().unwrap();
    let (_, alice_flow) = send(
        &app,
        "GET",
        &format!("/api/v1/flows/{revision_flow}"),
        &alice_t,
        None,
    )
    .await;
    let (_, carol_flow) = send(
        &app,
        "GET",
        &format!("/api/v1/flows/{revision_flow}"),
        &carol_t,
        None,
    )
    .await;
    assert_eq!(alice_flow["revision"], 1);
    assert_eq!(carol_flow["revision"], 1);
    assert_eq!(alice_flow["updated_by"].as_str(), Some(alice_id.as_str()));

    let (status, saved) = send(
        &app,
        "PUT",
        &format!("/api/v1/flows/{revision_flow}"),
        &alice_t,
        Some(json!({"expected_revision": 1, "name": "saved by alice"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "save flow: {saved}");
    assert_eq!(saved["revision"], 2);

    let (status, conflict) = send(
        &app,
        "PUT",
        &format!("/api/v1/flows/{revision_flow}"),
        &carol_t,
        Some(json!({"expected_revision": 1, "name": "stale save"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict["error"], "Flow was changed by someone else");
    assert_eq!(conflict["current_revision"], 2);
    assert_eq!(conflict["updated_by"].as_str(), Some(alice_id.as_str()));
    assert_eq!(
        send(
            &app,
            "PUT",
            &format!("/api/v1/flows/{revision_flow}"),
            &carol_t,
            Some(json!({"name": "missing revision"})),
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        send(
            &app,
            "PUT",
            &format!("/api/v1/flows/{revision_flow}"),
            &carol_t,
            Some(json!({"expected_revision": 0, "name": "zero revision"})),
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    // ── Flows: team flow (M manual, T hook) and alice's personal flow P.
    let manual = create_flow(&app, &alice_t, vec![debug_node()], vec![]).await;
    let team_hook = create_flow(
        &app,
        &alice_t,
        vec![
            hook_trigger(json!({"authType": "bearer", "authToken": "vault:tok"})),
            http_out_node(),
        ],
        vec![json!({"source": "t", "target": "o"})],
    )
    .await;
    let personal = create_flow(&app, &alice_p, vec![debug_node()], vec![]).await;

    // Lists are per active workspace.
    let (_, l) = send(&app, "GET", "/api/v1/flows", &alice_t, None).await;
    assert_eq!(l["total"], 3);
    let revision_summary = l["flows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|flow| flow["id"] == revision_flow)
        .unwrap();
    assert_eq!(revision_summary["revision"], 2);
    assert_eq!(
        revision_summary["updated_by"].as_str(),
        Some(alice_id.as_str())
    );
    let (_, l) = send(&app, "GET", "/api/v1/flows", &alice_p, None).await;
    assert_eq!(l["total"], 1);
    assert_eq!(l["flows"][0]["id"], personal.as_str());

    // ── Viewer: reads flow + history, mutates nothing, no vault.
    for uri in [
        format!("/api/v1/flows/{manual}"),
        format!("/api/v1/flows/{manual}/export"),
        format!("/api/v1/flows/{manual}/executions"),
        "/api/v1/flows".to_string(),
    ] {
        assert_eq!(
            send(&app, "GET", &uri, &bob_t, None).await.0,
            StatusCode::OK,
            "viewer GET {uri}"
        );
    }
    let canvas = Some(json!({"expected_revision": 1, "canvas_nodes": [], "canvas_edges": []}));
    let viewer_denied = [
        (
            "POST",
            "/api/v1/flows".to_string(),
            Some(json!({"name": "x"})),
        ),
        ("PUT", format!("/api/v1/flows/{manual}"), canvas.clone()),
        ("DELETE", format!("/api/v1/flows/{manual}"), None),
        ("POST", format!("/api/v1/flows/{manual}/start"), None),
        ("POST", format!("/api/v1/flows/{manual}/stop"), None),
        (
            "POST",
            "/api/v1/flows/import".to_string(),
            Some(json!({"flow": {"name": "x"}})),
        ),
        (
            "POST",
            "/api/v1/mcp/tools".to_string(),
            Some(json!({"serverUrl": "http://127.0.0.1:1/mcp"})),
        ),
        ("GET", "/api/v1/vault".to_string(), None),
        (
            "POST",
            "/api/v1/vault".to_string(),
            Some(json!({"key": "k", "value": "v"})),
        ),
        ("GET", "/api/v1/vault/k".to_string(), None),
        ("DELETE", "/api/v1/vault/k".to_string(), None),
        // Role is checked before the id, so a foreign id leaks nothing either.
        ("PUT", format!("/api/v1/flows/{personal}"), canvas.clone()),
    ];
    for (method, uri, body) in viewer_denied {
        assert_eq!(
            send(&app, method, &uri, &bob_t, body).await.0,
            StatusCode::FORBIDDEN,
            "viewer {method} {uri}"
        );
    }
    // Reads of another workspace's flow are 404, not 403.
    for suffix in ["", "/export", "/executions"] {
        assert_eq!(
            send(
                &app,
                "GET",
                &format!("/api/v1/flows/{personal}{suffix}"),
                &bob_t,
                None
            )
            .await
            .0,
            StatusCode::NOT_FOUND,
            "foreign flow GET {suffix}"
        );
    }

    // ── Editor: mutates flows and the vault, cannot administer members.
    let editor_flow = create_flow(&app, &carol_t, vec![debug_node()], vec![]).await;
    assert_eq!(
        send(
            &app,
            "GET",
            &format!("/api/v1/flows/{editor_flow}"),
            &alice_t,
            None
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        send(
            &app,
            "POST",
            "/api/v1/vault",
            &carol_t,
            Some(json!({"key": "shared", "value": "team-value"}))
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, v) = send(&app, "GET", "/api/v1/vault/shared", &alice_t, None).await;
    assert_eq!(
        v["value"], "team-value",
        "vault entries are shared inside the workspace"
    );

    // ── An editor of another workspace gets 404 on foreign ids and changes nothing.
    let (eve_t, eve_ws) = {
        let r = send(
            &app,
            "POST",
            "/api/v1/workspaces",
            &eve_p,
            Some(json!({"name": "eve-team"})),
        )
        .await;
        let id = r.1["id"].as_str().unwrap().to_string();
        (switch(&app, &eve_p, &id).await.cookie_token.unwrap(), id)
    };
    let _ = eve_ws;
    for (method, uri, body) in [
        ("GET", format!("/api/v1/flows/{personal}"), None),
        ("PUT", format!("/api/v1/flows/{personal}"), canvas.clone()),
        ("DELETE", format!("/api/v1/flows/{personal}"), None),
        ("POST", format!("/api/v1/flows/{personal}/start"), None),
        ("POST", format!("/api/v1/flows/{personal}/stop"), None),
        ("GET", format!("/api/v1/flows/{personal}/executions"), None),
    ] {
        assert_eq!(
            send(&app, method, &uri, &eve_t, body).await.0,
            StatusCode::NOT_FOUND,
            "foreign {method} {uri}"
        );
    }
    assert_eq!(
        send(
            &app,
            "GET",
            &format!("/api/v1/flows/{personal}"),
            &alice_p,
            None
        )
        .await
        .0,
        StatusCode::OK
    );

    // ── Vault and hooks resolve in the flow's workspace, not the deployer's.
    assert_eq!(
        send(
            &app,
            "POST",
            "/api/v1/vault",
            &alice_p,
            Some(json!({"key": "tok", "value": "personal-wrong"}))
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        send(
            &app,
            "POST",
            "/api/v1/vault",
            &alice_t,
            Some(json!({"key": "tok", "value": "team-s3cret"}))
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, keys) = send(&app, "GET", "/api/v1/vault", &alice_t, None).await;
    assert_eq!(keys["keys"], json!(["shared", "tok"]));
    let (status, body) = send(
        &app,
        "POST",
        &format!("/api/v1/flows/{team_hook}/start"),
        &alice_t,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "deployed");
    let hook = |bearer: &'static str| {
        let app = app.clone();
        let uri = format!("/hook/{team_hook}");
        async move {
            call(
                &app,
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("authorization", format!("Bearer {bearer}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .status
        }
    };
    assert_eq!(hook("team-s3cret").await, StatusCode::ACCEPTED);
    assert_eq!(
        hook("personal-wrong").await,
        StatusCode::UNAUTHORIZED,
        "the deployer's personal vault must not be consulted"
    );

    // ── for-flow: deep link switches to the flow's workspace for members only.
    let r = switch_for_flow(&app, &bob_p, &team_hook).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["user"]["active_workspace_id"], team_ws.as_str());
    assert_eq!(r.body["user"]["workspace_role"], "viewer");
    let foreign = switch_for_flow(&app, &bob_p, &personal).await;
    let missing = switch_for_flow(&app, &bob_p, &uuid::Uuid::now_v7().to_string()).await;
    assert_eq!(foreign.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(foreign.body_text, missing.body_text);

    // ── WebSocket: workspace filter, then live revocation.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(axum::serve(listener, app.clone()).into_future());
    let mut bob_ws_conn = ws_connect(addr, &bob_t).await.expect("member connects");
    let mut eve_ws_conn = ws_connect(addr, &eve_t)
        .await
        .expect("other workspace connects");
    assert!(
        ws_connect_with_origin(addr, &alice_t, Some("http://evil.test"))
            .await
            .is_err()
    );
    assert!(ws_connect_with_origin(addr, &alice_t, None).await.is_err());
    let bearer_ws = ws_connect_subprotocol(addr, &alice_t)
        .await
        .expect("subprotocol-authenticated client needs no cookie Origin");
    drop(bearer_ws);
    // An old-style or foreign token never upgrades.
    assert!(ws_connect(addr, &legacy).await.is_err());

    let (status, _) = send(
        &app,
        "POST",
        &format!("/api/v1/flows/{manual}/start"),
        &alice_t,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    match ws_next(&mut bob_ws_conn, Duration::from_secs(3)).await {
        WsEvent::Text(v) => assert_eq!(v["flow_id"], manual.as_str()),
        _ => panic!("a workspace member must receive its workspace's execution events"),
    }
    assert!(
        matches!(
            ws_next(&mut eve_ws_conn, Duration::from_millis(700)).await,
            WsEvent::Quiet
        ),
        "a member of another workspace must receive nothing"
    );
    assert!(!ws_drain(&mut bob_ws_conn).await);

    // ── Revoking bob: REST 403, session keeps identity, socket closes, can switch away.
    assert_eq!(
        send(
            &app,
            "DELETE",
            &format!("{members}/{bob_id}"),
            &alice_t,
            None
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        send(&app, "GET", "/api/v1/flows", &bob_t, None).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(
            &app,
            "GET",
            &format!("/api/v1/flows/{manual}"),
            &bob_t,
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (_, s) = send(&app, "GET", "/auth/session", &bob_t, None).await;
    assert_eq!(s["user"]["username"], "bob");
    assert_eq!(s["user"]["active_workspace_id"], team_ws.as_str());
    assert!(
        s["user"]["workspace_role"].is_null(),
        "removed membership grants nothing: {s}"
    );
    assert_eq!(
        switch(&app, &bob_t, &team_ws).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        switch_for_flow(&app, &bob_t, &team_hook).await.status,
        StatusCode::NOT_FOUND
    );
    assert!(
        ws_connect(addr, &bob_t).await.is_err(),
        "a revoked member can't open a socket"
    );

    let (status, _) = send(
        &app,
        "POST",
        &format!("/api/v1/flows/{manual}/start"),
        &alice_t,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    match ws_next(&mut bob_ws_conn, Duration::from_secs(8)).await {
        WsEvent::Closed => {}
        WsEvent::Text(v) => panic!("revoked member received an event: {v}"),
        WsEvent::Quiet => panic!("revoked member's socket was not closed"),
    }
    // Bob can still work in his own workspace with a re-issued session.
    let r = switch(&app, &bob_t, &bob_ws).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        send(&app, "GET", "/api/v1/flows", &r.cookie_token.unwrap(), None)
            .await
            .0,
        StatusCode::OK
    );
    server.abort();

    // ── The final owner can't be removed; non-members 404.
    assert_eq!(
        send(
            &app,
            "DELETE",
            &format!("{members}/{alice_id}"),
            &alice_t,
            None
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        send(
            &app,
            "DELETE",
            &format!("{members}/{bob_id}"),
            &alice_t,
            None
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            &app,
            "DELETE",
            &format!("{members}/{carol_id}"),
            &alice_t,
            None
        )
        .await
        .0,
        StatusCode::OK
    );

    // ── Cookie-authenticated auth/workspace mutations need an allowed Origin.
    let body = Some(json!({"workspace_id": alice_ws}));
    for origin in [
        None,
        Some("http://evil.test"),
        Some("null"),
        Some("https://localhost:7700"),
    ] {
        let r = send_cookie(
            &app,
            "POST",
            "/auth/workspace",
            &alice_t,
            origin,
            body.clone(),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "origin {origin:?}");
    }
    for origin in ["http://localhost:7700", "http://allowed.test"] {
        let r = send_cookie(
            &app,
            "POST",
            "/auth/workspace",
            &alice_t,
            Some(origin),
            body.clone(),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "origin {origin}: {}", r.body);
        assert!(r.cookie_token.is_some());
    }
    assert_eq!(
        send_cookie(
            &app,
            "POST",
            "/api/v1/workspaces",
            &alice_t,
            None,
            Some(json!({"name": "csrf"}))
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send_cookie(&app, "POST", "/auth/logout", &alice_t, None, None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send_cookie(&app, "GET", "/api/v1/workspaces", &alice_t, None, None)
            .await
            .status,
        StatusCode::OK,
        "safe methods need no Origin"
    );
    let (_, before_cookie_save) = send(
        &app,
        "GET",
        &format!("/api/v1/flows/{manual}"),
        &alice_t,
        None,
    )
    .await;
    let cookie_revision = before_cookie_save["revision"].as_i64().unwrap();
    // Cookie-authenticated flow and vault mutations also require Origin.
    assert_eq!(
        send_cookie(
            &app,
            "PUT",
            &format!("/api/v1/flows/{manual}"),
            &alice_t,
            None,
            Some(json!({"expected_revision": cookie_revision, "canvas_nodes": [], "canvas_edges": []}))
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send_cookie(
            &app,
            "POST",
            "/api/v1/vault",
            &alice_t,
            Some("http://evil.test"),
            Some(json!({"key": "csrf-test", "value": "secret"}))
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send_cookie(
            &app,
            "PUT",
            &format!("/api/v1/flows/{manual}"),
            &alice_t,
            Some("http://allowed.test"),
            Some(json!({"expected_revision": cookie_revision, "canvas_nodes": [], "canvas_edges": []}))
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(
        send_cookie(
            &app,
            "POST",
            "/api/v1/vault",
            &alice_t,
            Some("http://allowed.test"),
            Some(json!({"key": "csrf-test", "value": "secret"}))
        )
        .await
        .status,
        StatusCode::OK
    );

    // ── A deleted user's tokens die at once, everywhere.
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM users WHERE id = ?1")
        .bind(&dave_id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        send(&app, "GET", "/api/v1/flows", &dave_p, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(&app, "GET", "/api/v1/workspaces", &dave_p, None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(&app, "GET", "/auth/me", &dave_p, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, _) = send(&app, "GET", "/auth/session", &dave_p, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}
