use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::{to_bytes, Body};
use axum::extract::State;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use tower::ServiceExt;
use uuid::Uuid;
use z8run_api::resonate::ApiResonateGateway;
use z8run_api::state::AppStateConfig;
use z8run_api::{build_router, state::AppState};
use z8run_core::egress::{EgressClient, EgressPolicy};
use z8run_core::flow::Flow;
use z8run_core::resonate::{ResonateGateway, ResonateInvokeRequest};
use z8run_storage::credential_vault::{CredentialVault, SqliteCredentialVault};
use z8run_storage::repository::{
    personal_workspace_id, ExecutionRepository, FlowRepository, HookRoute, UserRecord,
    UserRepository, WorkspaceRepository,
};
use z8run_storage::sqlite::SqliteStorage;

#[derive(Clone, Default)]
struct FakeResonate {
    promises: Arc<Mutex<HashMap<String, Value>>>,
    requests: Arc<Mutex<Vec<Value>>>,
}

async fn handle_envelope(
    State(state): State<FakeResonate>,
    headers: HeaderMap,
    Json(envelope): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let corr_id = envelope["head"]["corrId"].as_str().unwrap_or("");
    let kind = envelope["kind"].as_str().unwrap_or("");
    let version = envelope["head"]["version"].as_str().unwrap_or("");
    state.requests.lock().unwrap().push(envelope.clone());
    if version != "2026-04-01"
        || headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            != Some("Bearer resonate-token")
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"kind": kind, "head": {"corrId": corr_id, "status": 401}})),
        );
    }

    let data = envelope.get("data").cloned().unwrap_or(Value::Null);
    let (status, promise) = match kind {
        "promise.create" => {
            let id = data["id"].as_str().unwrap_or("").to_string();
            let mut promises = state.promises.lock().unwrap();
            let promise = promises.entry(id.clone()).or_insert_with(|| {
                json!({
                    "id": id,
                    "state": "pending",
                    "param": data["param"],
                    "tags": data["tags"],
                })
            });
            (200, Some(promise.clone()))
        }
        "promise.get" => {
            let promises = state.promises.lock().unwrap();
            let promise = promises.get(data["id"].as_str().unwrap_or("")).cloned();
            (if promise.is_some() { 200 } else { 404 }, promise)
        }
        "promise.settle" => {
            let mut promises = state.promises.lock().unwrap();
            if let Some(promise) = promises.get_mut(data["id"].as_str().unwrap_or("")) {
                promise["state"] = data["state"].clone();
                promise["value"] = data["value"].clone();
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
        "data": {},
    });
    if let Some(promise) = promise {
        body["data"]["promise"] = promise;
    }
    (StatusCode::OK, Json(body))
}

fn callback_signature(secret: &str, timestamp: &str, nonce: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(timestamp.as_bytes());
    mac.update(b"\n");
    mac.update(nonce.as_bytes());
    mac.update(b"\n");
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

async fn post_callback(
    app: &Router,
    flow_id: Uuid,
    body: &str,
    timestamp: &str,
    nonce: &str,
    signature: &str,
) -> StatusCode {
    let request = Request::builder()
        .method("POST")
        .uri(format!("/hook/{flow_id}/resonate"))
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-z8-timestamp", timestamp)
        .header("x-z8-nonce", nonce)
        .header("x-z8-signature", signature)
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let _ = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    status
}

#[tokio::test]
async fn invoke_is_stable_and_child_settlement_is_workspace_scoped() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let storage = Arc::new(SqliteStorage::from_pool(pool.clone()));
    storage.migrate().await.unwrap();
    let vault = Arc::new(SqliteCredentialVault::new(pool, "resonate-test-vault-key"));

    let owner_id = Uuid::now_v7();
    storage
        .create_user(&UserRecord {
            id: owner_id,
            email: format!("{owner_id}@example.test"),
            username: format!("owner-{}", owner_id.simple()),
            password_hash: "unused".into(),
            roles: vec!["user".into()],
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        })
        .await
        .unwrap();
    let workspace_id = personal_workspace_id(owner_id);
    let flow = Flow::new("Resonate contract");
    storage
        .save_flow_in_workspace(workspace_id, &flow, Some(owner_id))
        .await
        .unwrap();
    vault
        .store_in_workspace(
            workspace_id,
            "resonate-token",
            "resonate-token",
            Some(owner_id),
        )
        .await
        .unwrap();
    let other_owner_id = Uuid::now_v7();
    storage
        .create_user(&UserRecord {
            id: other_owner_id,
            email: format!("{other_owner_id}@example.test"),
            username: format!("other-{}", other_owner_id.simple()),
            password_hash: "unused".into(),
            roles: vec!["user".into()],
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        })
        .await
        .unwrap();
    let other_workspace_id = personal_workspace_id(other_owner_id);

    let fake = FakeResonate::default();
    let app = Router::new()
        .route("/", post(handle_envelope))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let storage_trait: Arc<dyn FlowRepository> = storage.clone();
    let vault_trait: Arc<dyn CredentialVault> = vault.clone();
    let client = Arc::new(EgressClient::new_no_redirects(EgressPolicy::permissive()));
    let gateway = ApiResonateGateway::with_client(storage_trait, vault_trait, client);
    let trace_id = Uuid::now_v7();
    let node_id = Uuid::now_v7();
    let request = ResonateInvokeRequest {
        server_url: format!("http://{address}"),
        bearer_token_ref: "vault:resonate-token".into(),
        function: "approve".into(),
        group: "workers".into(),
        args: json!({"item": "order-7"}),
        timeout_ms: 10_000,
    };

    let first = gateway
        .invoke(workspace_id, flow.id, trace_id, node_id, request.clone())
        .await
        .unwrap();
    let repeat = gateway
        .invoke(workspace_id, flow.id, trace_id, node_id, request.clone())
        .await
        .unwrap();
    assert_eq!(first, repeat);
    assert_eq!(
        first.promise_id,
        format!("z8/{workspace_id}/{}/{trace_id}/{node_id}", flow.id)
    );
    let changed = ResonateInvokeRequest {
        args: json!({"item": "order-8"}),
        ..request
    };
    assert!(gateway
        .invoke(workspace_id, flow.id, trace_id, node_id, changed)
        .await
        .is_err());

    let requests = fake.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "changed input must conflict before HTTP");
    for request in &requests {
        assert_eq!(request["kind"], "promise.create");
        assert_eq!(request["head"]["version"], "2026-04-01");
        assert_eq!(request["data"]["id"], first.promise_id);
        assert_eq!(
            request["data"]["tags"]["resonate:target"],
            "poll://any@workers"
        );
        let encoded = request["data"]["param"]["data"].as_str().unwrap();
        let decoded: Value = serde_json::from_slice(&BASE64.decode(encoded).unwrap()).unwrap();
        assert_eq!(
            decoded,
            json!({"func": "approve", "args": {"item": "order-7"}})
        );
    }
    assert_eq!(fake.promises.lock().unwrap().len(), 1);

    let child_id = format!("z8/{workspace_id}/{}/approval-1", flow.id);
    fake.promises.lock().unwrap().insert(
        child_id.clone(),
        json!({"id": child_id, "state": "pending"}),
    );
    gateway
        .register_child_for_flow(workspace_id, flow.id, &first.promise_id, &child_id)
        .await
        .unwrap();
    assert!(gateway
        .resolve_callback(
            other_workspace_id,
            flow.id,
            &child_id,
            "resolved",
            json!({"approved": true}),
        )
        .await
        .is_err());
    assert_eq!(
        gateway
            .resolve_callback(
                workspace_id,
                flow.id,
                &child_id,
                "resolved",
                json!({"approved": true}),
            )
            .await
            .unwrap(),
        "resolved"
    );
    assert_eq!(
        gateway
            .resolve_callback(
                workspace_id,
                flow.id,
                &child_id,
                "resolved",
                json!({"approved": true}),
            )
            .await
            .unwrap(),
        "resolved"
    );
    assert!(gateway
        .resolve_callback(
            workspace_id,
            flow.id,
            &child_id,
            "rejected",
            json!({"approved": false}),
        )
        .await
        .is_err());
    assert_eq!(
        fake.promises.lock().unwrap()[&child_id]["state"],
        "resolved"
    );
    let encoded_value = fake.promises.lock().unwrap()[&child_id]["value"]["data"]
        .as_str()
        .unwrap()
        .to_string();
    let decoded: Value = serde_json::from_slice(&BASE64.decode(encoded_value).unwrap()).unwrap();
    assert_eq!(decoded, json!({"approved": true}));

    vault
        .store_in_workspace(
            workspace_id,
            "callback-secret",
            "callback-test-secret",
            Some(owner_id),
        )
        .await
        .unwrap();
    let mut callback_snapshot = flow.clone();
    callback_snapshot.metadata.positions.insert(
        "canvas_nodes".into(),
        json!([
            {
                "id": "callback",
                "data": {
                    "type": "webhook-trigger",
                    "config": {
                        "method": "POST",
                        "path": "/resonate",
                        "authType": "hmac-sha256-replay",
                        "authToken": "vault:callback-secret"
                    }
                }
            },
            {
                "id": "resolve",
                "data": {
                    "type": "resonate",
                    "config": {"action": "resolve", "promiseId": "approval"}
                }
            }
        ]),
    );
    callback_snapshot.metadata.positions.insert(
        "canvas_edges".into(),
        json!([{"source": "callback", "target": "resolve"}]),
    );
    storage
        .deploy_flow_in_workspace(
            workspace_id,
            flow.id,
            Some(owner_id),
            &callback_snapshot,
            &[HookRoute {
                method: "POST".into(),
                path: "/resonate".into(),
                node_id: "callback".into(),
                node_type: "webhook-trigger".into(),
            }],
        )
        .await
        .unwrap();

    for variable in [
        "Z8_RATE_LIMIT_API",
        "Z8_RATE_LIMIT_AUTH",
        "Z8_RATE_LIMIT_HOOK",
    ] {
        std::env::set_var(variable, "0");
    }
    let flow_repository: Arc<dyn FlowRepository> = storage.clone();
    let users: Arc<dyn UserRepository> = storage.clone();
    let workspaces: Arc<dyn WorkspaceRepository> = storage.clone();
    let executions: Arc<dyn ExecutionRepository> = storage.clone();
    let vault_repository: Arc<dyn CredentialVault> = vault.clone();
    let state = Arc::new(AppState::new(
        flow_repository,
        users,
        workspaces,
        executions,
        vault_repository,
        AppStateConfig {
            jwt_secret: "resonate-bridge-test-jwt-secret".into(),
            port: 0,
            cluster: None,
        },
    ));
    z8run_core::nodes::register_builtin_nodes(&state.engine).await;
    state.register_resonate_node().await;
    let app = build_router(state);

    let callback_body = json!({
        "action": "register",
        "parent_promise_id": first.promise_id,
        "approval_promise_id": format!("z8/{workspace_id}/{}/callback-child", flow.id),
    })
    .to_string();
    let timestamp = chrono::Utc::now().timestamp().to_string();
    let nonce = "callback-nonce-0001";
    assert_eq!(
        post_callback(&app, flow.id, &callback_body, &timestamp, nonce, "00").await,
        StatusCode::UNAUTHORIZED
    );
    assert!(storage
        .get_resonate_promise_in_workspace(
            workspace_id,
            &format!("z8/{workspace_id}/{}/callback-child", flow.id),
        )
        .await
        .unwrap()
        .is_none());

    let expired_timestamp = (chrono::Utc::now().timestamp() - 301).to_string();
    let expired_nonce = "callback-nonce-expired";
    let expired_signature = callback_signature(
        "callback-test-secret",
        &expired_timestamp,
        expired_nonce,
        callback_body.as_bytes(),
    );
    assert_eq!(
        post_callback(
            &app,
            flow.id,
            &callback_body,
            &expired_timestamp,
            expired_nonce,
            &expired_signature,
        )
        .await,
        StatusCode::UNAUTHORIZED
    );

    let signature = callback_signature(
        "callback-test-secret",
        &timestamp,
        nonce,
        callback_body.as_bytes(),
    );
    assert_eq!(
        post_callback(&app, flow.id, &callback_body, &timestamp, nonce, &signature).await,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        post_callback(&app, flow.id, &callback_body, &timestamp, nonce, &signature).await,
        StatusCode::UNAUTHORIZED
    );
    let child = storage
        .get_resonate_promise_in_workspace(
            workspace_id,
            &format!("z8/{workspace_id}/{}/callback-child", flow.id),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        child.parent_promise_id.as_deref(),
        Some(first.promise_id.as_str())
    );

    server.abort();
    let _ = server.await;
}
