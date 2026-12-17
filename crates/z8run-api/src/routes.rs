//! REST API v1 routes.

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
    routing::{delete, get, post},
    Json, Router,
};
use rand::rngs::OsRng;
use rand::RngCore;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;
use crate::workspace::WorkspaceContext;
use tracing::{error, info, warn};
use z8run_core::engine::ExecutionOutcome;
use z8run_core::flow::{Edge, Flow};
use z8run_core::message::FlowMessage;
use z8run_core::node::{Node, PortType};
use z8run_storage::credential_vault::CredentialVault;
use z8run_storage::repository::{
    HookRoute, NewFlowContinuation, NewFlowJob, NewOpenApiSpec, WorkspaceRole,
};

static MCP_INSPECTOR_LIMIT: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(4));
/// Mounts the workspace-scoped REST API routes (flows, vault). Mounted behind
/// the JWT and live workspace-membership middlewares.
pub fn api_routes() -> Router<Arc<AppState>> {
    Router::new()
        // Flows
        .route("/flows", get(list_flows).post(create_flow))
        .route(
            "/flows/{id}",
            get(get_flow).put(update_flow).delete(delete_flow),
        )
        .route("/flows/{id}/start", post(start_flow))
        .route("/flows/{id}/stop", post(stop_flow))
        .route("/flows/{id}/export", get(export_flow))
        .route("/flows/{id}/executions", get(get_executions))
        .route("/flows/import", post(import_flow))
        .route("/mcp/tools", post(list_mcp_tools))
        .route(
            "/openapi-specs",
            get(list_openapi_specs)
                .post(create_openapi_spec)
                .layer(axum::extract::DefaultBodyLimit::max(OPENAPI_BODY_LIMIT)),
        )
        .route("/openapi-specs/{id}/operations", get(openapi_operations))
        .route("/openapi-specs/{id}", delete(delete_openapi_spec))
        // Vault
        .route("/vault", get(list_credentials).post(store_credential))
        .route(
            "/integrations/connectors/{connector}/bindings",
            post(create_integration_binding),
        )
        .route(
            "/integrations/connectors/{connector}/bindings/{id}/rotate",
            post(rotate_integration_binding_key),
        )
        .route(
            "/integrations/connectors/{connector}/bindings/{id}/keys/{key_id}",
            delete(retire_integration_binding_key),
        )
        .route(
            "/integrations/connectors/{connector}/bindings/{id}",
            delete(disable_integration_binding),
        )
        .route(
            "/vault/{key}",
            get(get_credential).delete(delete_credential),
        )
}

/// Mounts routes that only need a user session (no active-workspace data).
pub fn user_routes() -> Router<Arc<AppState>> {
    // Plugin nodes for the editor palette
    Router::new().route("/plugins", get(list_plugins))
}

/// Mounts public API routes (no authentication required).
pub fn public_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/health", get(health_check))
        .route("/ready", get(readiness_check))
        .route("/info", get(server_info))
}

/// Mounts hook routes: /hook/{flow_id} and /hook/{flow_id}/{*path}
///
/// Every flow gets a unique namespace under /hook/{flow_id}.
/// The http-in node's path becomes a sub-route within that namespace.
/// Examples:
///   POST /hook/{flow_id}           → triggers the flow directly
///   POST /hook/{flow_id}/branch    → matches http-in with path="/branch"
///   GET  /hook/{flow_id}/users/123 → matches http-in with path="/users/123"
pub fn hook_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/{flow_id}", axum::routing::any(hook_handler))
        .route("/{flow_id}/{*path}", axum::routing::any(hook_handler))
}

/// GET /api/v1/ready — 200 only while the database answers.
async fn readiness_check(
    State(state): State<Arc<AppState>>,
) -> (StatusCode, Json<serde_json::Value>) {
    match state.storage.ping().await {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({"status": "ready"}))),
        Err(e) => {
            warn!("readiness check failed: {e}");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"status": "unavailable"})),
            )
        }
    }
}

/// GET /api/v1/health
async fn health_check() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "status": "ok",
        "service": "z8run",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

/// Port types the editor knows; anything else is shown as `any`.
const EDITOR_PORT_TYPES: &[&str] = &[
    "any", "string", "number", "boolean", "object", "array", "binary",
];

/// GET /api/v1/plugins
///
/// Plugins registered with the engine, shaped like the editor's node
/// definitions so they can be dragged onto the canvas.
async fn list_plugins(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let ports = |ports: &[z8run_runtime::ManifestPort]| -> Vec<serde_json::Value> {
        ports
            .iter()
            .map(|p| {
                let port_type = if EDITOR_PORT_TYPES.contains(&p.port_type.as_str()) {
                    p.port_type.as_str()
                } else {
                    "any"
                };
                serde_json::json!({
                    "id": p.name,
                    "name": p.name,
                    "type": port_type,
                    "required": p.required,
                })
            })
            .collect()
    };
    let mut plugins = state.plugin_nodes();
    plugins.sort_by(|a, b| a.name.cmp(&b.name));
    let mut plugins: Vec<serde_json::Value> = plugins
        .iter()
        .map(|m| {
            serde_json::json!({
                "type": m.name,
                "label": m.name,
                "description": m.description,
                "version": m.version,
                "author": m.author,
                "icon": m.icon,
                "inputs": ports(&m.inputs),
                "outputs": ports(&m.outputs),
                "defaultConfig": if m.config.is_object() { m.config.clone() } else { serde_json::json!({}) },
            })
        })
        .collect();
    plugins.sort_by(|a, b| a["type"].as_str().cmp(&b["type"].as_str()));
    Json(serde_json::json!({ "plugins": plugins }))
}

/// GET /api/v1/info
async fn server_info(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let active_flows = state.engine.active_flow_ids().await;
    Json(serde_json::json!({
        "service": "z8run",
        "version": env!("CARGO_PKG_VERSION"),
        "port": state.port,
        "active_flows": active_flows.len(),
    }))
}

/// GET /api/v1/flows
async fn list_flows(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let flows = state
        .storage
        .list_flows_in_workspace(ctx.workspace_id)
        .await
        .map_err(ApiError::from)?;

    let mut flow_summaries: Vec<serde_json::Value> = Vec::with_capacity(flows.len());
    for item in &flows {
        let f = &item.flow;
        // Count canvas nodes/edges from metadata (where the frontend stores them)
        let canvas_node_count = f
            .metadata
            .positions
            .get("canvas_nodes")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(f.nodes.len());
        let canvas_edge_count = f
            .metadata
            .positions
            .get("canvas_edges")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(f.edges.len());

        // Derive the shown status from the last persisted execution (FUNC-008),
        // falling back to the flow's stored status when it has never run.
        let last_run = state
            .executions
            .get_history_in_workspace(ctx.workspace_id, f.id, 1)
            .await
            .ok()
            .and_then(|v| v.into_iter().next());
        let (status, last_run_at) = match last_run {
            Some(rec) => (rec.status, Some(rec.started_at.to_rfc3339())),
            None => (f.status.to_string(), None),
        };

        flow_summaries.push(serde_json::json!({
            "id": f.id.to_string(),
            "name": f.name,
            "description": f.description,
            "status": status,
            "last_run_at": last_run_at,
            "nodes": canvas_node_count,
            "edges": canvas_edge_count,
            "created_at": f.created_at.to_rfc3339(),
            "updated_at": f.updated_at.to_rfc3339(),
            "revision": item.revision,
            "updated_by": item.updated_by.map(|user_id| user_id.to_string()),
        }));
    }

    Ok(Json(serde_json::json!({
        "flows": flow_summaries,
        "total": flow_summaries.len(),
    })))
}

/// POST /api/v1/flows
async fn create_flow(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
    Json(payload): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, ApiError> {
    ctx.require_editor()?;
    let name = payload["name"]
        .as_str()
        .ok_or_else(|| ApiError::bad_request("Field 'name' is required"))?;

    let description = payload["description"].as_str().unwrap_or("");

    let mut flow = Flow::new(name);
    flow.description = description.to_string();

    // Persist to the active workspace (the creator is attribution only)
    state
        .storage
        .save_flow_in_workspace(ctx.workspace_id, &flow, Some(ctx.user_id))
        .await
        .map_err(ApiError::from)?;

    Ok(Json(serde_json::json!({
        "id": flow.id.to_string(),
        "name": flow.name,
        "description": flow.description,
        "status": "idle",
        "created_at": flow.created_at.to_rfc3339(),
    })))
}

/// Validates canvas structure and sensitive node configuration before storage.
///
/// Malformed nodes/edges fail with actionable errors instead of degrading at
/// execution; MCP and OpenAPI credentials must be workspace vault references.
fn validate_canvas(payload: &serde_json::Value) -> Result<(), ApiError> {
    if let Some(nodes) = payload.get("canvas_nodes") {
        let arr = nodes
            .as_array()
            .ok_or_else(|| ApiError::bad_request("'canvas_nodes' must be an array"))?;
        for (i, node) in arr.iter().enumerate() {
            if !node.is_object() {
                return Err(ApiError::bad_request(format!(
                    "canvas node at index {i} must be an object"
                )));
            }
            let id_ok = node
                .get("id")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty());
            if !id_ok {
                return Err(ApiError::bad_request(format!(
                    "canvas node at index {i} is missing a non-empty string 'id'"
                )));
            }
            let data = &node["data"];
            let node_type = data
                .get("type")
                .or_else(|| data.get("nodeType"))
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    ApiError::bad_request(format!(
                        "canvas node '{}' is missing a string 'data.type'",
                        node["id"].as_str().unwrap_or("?")
                    ))
                })?;
            if node_type == "webhook-trigger"
                && data["config"]["authType"].as_str() == Some("hmac-sha256-replay")
            {
                let token = data["config"]["authToken"].as_str().unwrap_or("");
                if token.strip_prefix("vault:").is_none_or(|key| {
                    key.is_empty() || key.starts_with(crate::integrations::INTEGRATION_VAULT_PREFIX)
                }) {
                    return Err(ApiError::bad_request(
                        "Replay-protected webhook authToken must be a non-reserved workspace vault reference",
                    ));
                }
            }
            if node_type == "mcp" {
                if let Some(token) = data
                    .get("config")
                    .and_then(|config| config.get("bearerToken"))
                    .and_then(serde_json::Value::as_str)
                {
                    if !token.is_empty() && !token.starts_with("vault:") {
                        return Err(ApiError::bad_request(
                            "MCP bearerToken must be empty or a workspace vault reference",
                        ));
                    }
                    if token == "vault:" {
                        return Err(ApiError::bad_request(
                            "MCP bearerToken vault reference requires a credential key",
                        ));
                    }
                }
            }
            if node_type == "openapi" {
                if let Some(token) = data
                    .get("config")
                    .and_then(|config| config.get("auth"))
                    .and_then(|auth| auth.get("token"))
                    .and_then(serde_json::Value::as_str)
                {
                    if !token.is_empty() && !token.starts_with("vault:") {
                        return Err(ApiError::bad_request(
                            "OpenAPI auth token must be empty or a workspace vault reference",
                        ));
                    }
                    if token == "vault:" {
                        return Err(ApiError::bad_request(
                            "OpenAPI auth token vault reference requires a credential key",
                        ));
                    }
                }
            }
            if node_type == "duckle" {
                validate_duckle_node_config(
                    data.get("config").unwrap_or(&serde_json::Value::Null),
                )?;
            }
            if node_type == "zen_decision" {
                z8run_core::nodes::zen_decision::validate_zen_decision_config(
                    data.get("config").unwrap_or(&serde_json::Value::Null),
                )
                .map_err(ApiError::bad_request)?;
            }
            if node_type == "script" {
                validate_script_canvas_config(
                    data.get("config").unwrap_or(&serde_json::Value::Null),
                )?;
            }
            if node_type == "resonate" {
                let config = data.get("config").unwrap_or(&serde_json::Value::Null);
                let action = config
                    .get("action")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("invoke");
                if !matches!(action, "invoke" | "resolve") {
                    return Err(ApiError::bad_request(
                        "Resonate action must be invoke or resolve",
                    ));
                }
                let bearer = config
                    .get("bearerToken")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                if !bearer.is_empty()
                    && bearer.strip_prefix("vault:").is_none_or(|key| {
                        key.is_empty()
                            || key.starts_with(crate::integrations::INTEGRATION_VAULT_PREFIX)
                    })
                {
                    return Err(ApiError::bad_request(
                        "Resonate bearerToken must be a non-reserved workspace vault reference",
                    ));
                }
                if action == "invoke" && bearer.is_empty() {
                    return Err(ApiError::bad_request(
                        "Resonate invoke requires a workspace vault bearerToken reference",
                    ));
                }
                if action == "resolve"
                    && config
                        .get("promiseId")
                        .and_then(serde_json::Value::as_str)
                        .is_none_or(str::is_empty)
                {
                    return Err(ApiError::bad_request(
                        "Resonate resolve requires a configured promiseId",
                    ));
                }
            }
        }
    }

    if let Some(edges) = payload.get("canvas_edges") {
        let arr = edges
            .as_array()
            .ok_or_else(|| ApiError::bad_request("'canvas_edges' must be an array"))?;
        for (i, edge) in arr.iter().enumerate() {
            let src_ok = edge
                .get("source")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty());
            let tgt_ok = edge
                .get("target")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty());
            if !src_ok || !tgt_ok {
                return Err(ApiError::bad_request(format!(
                    "canvas edge at index {i} must have string 'source' and 'target'"
                )));
            }
        }
    }

    validate_resonate_callback_origins(payload)?;
    Ok(())
}
fn validate_duckle_node_config(config: &serde_json::Value) -> Result<(), ApiError> {
    z8run_core::nodes::duckle::validate_duckle_config(config).map_err(ApiError::bad_request)?;
    let bearer_token = config
        .get("bearerToken")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if bearer_token.strip_prefix("vault:").is_none_or(|key| {
        key.is_empty() || key.starts_with(crate::integrations::INTEGRATION_VAULT_PREFIX)
    }) {
        return Err(ApiError::bad_request(
            "Duckle bearerToken must be a non-reserved workspace vault reference",
        ));
    }
    Ok(())
}

fn validate_script_canvas_config(config: &serde_json::Value) -> Result<(), ApiError> {
    z8run_core::script::validate_script_config(config).map_err(ApiError::bad_request)?;
    if let Some(secret_env) = config
        .get("secretEnv")
        .and_then(serde_json::Value::as_object)
    {
        for reference in secret_env.values() {
            let key = reference
                .as_str()
                .and_then(|reference| reference.strip_prefix("vault:"))
                .filter(|key| !key.is_empty())
                .ok_or_else(|| {
                    ApiError::bad_request("Script secrets must be workspace vault references")
                })?;
            if key.starts_with(crate::integrations::INTEGRATION_VAULT_PREFIX) {
                return Err(ApiError::bad_request(
                    "Script secrets must use non-reserved workspace vault references",
                ));
            }
        }
    }
    Ok(())
}

fn validate_resonate_callback_origins(payload: &serde_json::Value) -> Result<(), ApiError> {
    let Some(nodes) = payload
        .get("canvas_nodes")
        .and_then(serde_json::Value::as_array)
    else {
        return Ok(());
    };
    let ids: HashMap<&str, &serde_json::Value> = nodes
        .iter()
        .filter_map(|node| Some((node.get("id")?.as_str()?, node)))
        .collect();
    let mut incoming: HashMap<&str, Vec<&str>> = HashMap::new();
    if let Some(edges) = payload
        .get("canvas_edges")
        .and_then(serde_json::Value::as_array)
    {
        for edge in edges {
            if let (Some(source), Some(target)) = (edge["source"].as_str(), edge["target"].as_str())
            {
                incoming.entry(target).or_default().push(source);
            }
        }
    }

    for node in nodes {
        let node_type = node["data"]
            .get("type")
            .or_else(|| node["data"].get("nodeType"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let config = &node["data"]["config"];
        if node_type != "resonate" || config["action"].as_str().unwrap_or("invoke") != "resolve" {
            continue;
        }
        let start = node["id"].as_str().unwrap_or("");
        let mut ancestors = std::collections::HashSet::from([start]);
        let mut queue = std::collections::VecDeque::from([start]);
        while let Some(target) = queue.pop_front() {
            if let Some(sources) = incoming.get(target) {
                for source in sources {
                    if ancestors.insert(*source) {
                        queue.push_back(source);
                    }
                }
            }
        }
        let roots: Vec<_> = ancestors
            .iter()
            .filter(|id| {
                !incoming
                    .get(**id)
                    .is_some_and(|sources| sources.iter().any(|source| ancestors.contains(source)))
            })
            .collect();
        if roots.is_empty() {
            return Err(ApiError::bad_request(
                "Resonate resolve requires an upstream replay-protected webhook trigger",
            ));
        }
        for root in roots {
            let Some(origin) = ids.get(*root) else {
                return Err(ApiError::bad_request(
                    "Resonate resolve callback path contains an unknown node",
                ));
            };
            let origin_type = origin["data"]
                .get("type")
                .or_else(|| origin["data"].get("nodeType"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if origin_type != "webhook-trigger"
                || origin["data"]["config"]["authType"].as_str() != Some("hmac-sha256-replay")
            {
                return Err(ApiError::bad_request("Every upstream root of a Resonate resolve path must be a replay-protected HMAC webhook trigger"));
            }
        }
    }
    Ok(())
}

/// PUT /api/v1/flows/:id - Update flow with canvas state (nodes, edges, metadata)
async fn update_flow(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
    Path(id): Path<Uuid>,
    Json(payload): Json<serde_json::Value>,
) -> Result<axum::response::Response, ApiError> {
    ctx.require_editor()?;
    let expected_revision = payload
        .get("expected_revision")
        .and_then(|value| value.as_i64())
        .filter(|revision| *revision >= 1)
        .ok_or_else(|| ApiError::bad_request("expected_revision is required"))?;
    // Reject structurally malformed canvas data with actionable errors (FUNC-009)
    validate_canvas(&payload)?;

    // Load existing flow (only if it belongs to the active workspace)
    let mut flow = state
        .storage
        .get_flow_in_workspace(ctx.workspace_id, id)
        .await
        .map_err(ApiError::from)?;

    // Update name if provided
    if let Some(name) = payload["name"].as_str() {
        flow.name = name.to_string();
    }

    // Update description if provided
    if let Some(desc) = payload["description"].as_str() {
        flow.description = desc.to_string();
    }

    // Store the React Flow canvas state in metadata
    // This preserves the full frontend state (positions, data, selections)
    if let Some(canvas_nodes) = payload.get("canvas_nodes") {
        flow.metadata
            .positions
            .insert("canvas_nodes".to_string(), canvas_nodes.clone());
    }

    if let Some(canvas_edges) = payload.get("canvas_edges") {
        flow.metadata
            .positions
            .insert("canvas_edges".to_string(), canvas_edges.clone());
    }

    if let Some(viewport) = payload.get("viewport") {
        flow.metadata
            .positions
            .insert("viewport".to_string(), viewport.clone());
    }

    flow.updated_at = chrono::Utc::now();
    let revision = match state
        .storage
        .update_flow_in_workspace(ctx.workspace_id, &flow, expected_revision, ctx.user_id)
        .await
    {
        Ok(revision) => revision,
        Err(z8run_storage::StorageError::Conflict(_)) => {
            let (current_revision, updated_by) = state
                .storage
                .get_flow_revision_in_workspace(ctx.workspace_id, id)
                .await
                .map_err(ApiError::from)?;
            return Ok((
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": "Flow was changed by someone else",
                    "current_revision": current_revision,
                    "updated_by": updated_by.map(|user_id| user_id.to_string()),
                })),
            )
                .into_response());
        }
        Err(error) => return Err(ApiError::from(error)),
    };

    Ok(Json(serde_json::json!({
        "id": flow.id.to_string(),
        "name": flow.name,
        "status": flow.status.to_string(),
        "updated_at": flow.updated_at.to_rfc3339(),
        "revision": revision,
    }))
    .into_response())
}

/// GET /api/v1/flows/:id
async fn get_flow(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let z8run_storage::repository::FlowWithRevision {
        flow,
        revision,
        updated_by,
    } = state
        .storage
        .get_flow_with_revision_in_workspace(ctx.workspace_id, id)
        .await
        .map_err(ApiError::from)?;

    // Extract canvas state from metadata for the frontend
    let canvas_nodes = flow
        .metadata
        .positions
        .get("canvas_nodes")
        .cloned()
        .unwrap_or(serde_json::json!([]));
    let canvas_edges = flow
        .metadata
        .positions
        .get("canvas_edges")
        .cloned()
        .unwrap_or(serde_json::json!([]));
    let viewport = flow
        .metadata
        .positions
        .get("viewport")
        .cloned()
        .unwrap_or(serde_json::json!({"x": 0, "y": 0, "zoom": 1}));

    // Whether this flow's public hooks are live, so the UI can offer to stop
    // them (a deployed hook flow is idle between requests, not "running").
    let deployed = state
        .storage
        .get_deployment_in_workspace(ctx.workspace_id, id)
        .await
        .map_err(ApiError::from)?
        .is_some();

    Ok(Json(serde_json::json!({
        "id": flow.id.to_string(),
        "name": flow.name,
        "description": flow.description,
        "version": flow.version,
        "status": flow.status.to_string(),
        "deployed": deployed,
        "nodes": flow.nodes,
        "edges": flow.edges,
        "canvas_nodes": canvas_nodes,
        "canvas_edges": canvas_edges,
        "viewport": viewport,
        "config": flow.config,
        "created_at": flow.created_at.to_rfc3339(),
        "updated_at": flow.updated_at.to_rfc3339(),
        "revision": revision,
        "updated_by": updated_by.map(|user_id| user_id.to_string()),
    })))
}

/// DELETE /api/v1/flows/:id
async fn delete_flow(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    ctx.require_editor()?;
    state
        .storage
        .delete_flow_in_workspace(ctx.workspace_id, id)
        .await
        .map_err(ApiError::from)?;
    state.hook_limits.release(id);

    Ok(Json(serde_json::json!({
        "deleted": id.to_string(),
    })))
}

/// POST /api/v1/flows/:id/start
async fn start_flow(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    ctx.require_editor()?;
    let stored_flow = state
        .storage
        .get_flow_in_workspace(ctx.workspace_id, id)
        .await
        .map_err(ApiError::from)?;

    // Build an executable Flow from canvas state (returns id_map for frontend feedback)
    let (exec_flow, id_map) = canvas_to_flow(
        &stored_flow,
        ctx.workspace_id,
        state.vault.as_ref(),
        &state.plugin_nodes(),
    )
    .await?;

    info!(
        flow_id = %id,
        nodes = exec_flow.nodes.len(),
        edges = exec_flow.edges.len(),
        "Starting flow execution"
    );

    // Scheduled triggers and hook entry points are durable deployments; manual starts are durable jobs.
    let hook_routes = collect_hook_routes(&stored_flow)?;
    let schedule_now = state
        .storage
        .flow_scheduler_now()
        .await
        .map_err(ApiError::from)?;
    let schedules = crate::flow_jobs::schedules_from_snapshot(
        &stored_flow,
        ctx.workspace_id,
        id,
        schedule_now,
    )?;
    let has_schedules = !schedules.is_empty();
    let has_input_nodes = !hook_routes.is_empty() || has_schedules;

    // Return canvas_id → core UUID mapping so the frontend can correlate engine events.
    let node_map: serde_json::Map<String, serde_json::Value> = id_map
        .into_iter()
        .map(|(canvas_id, uuid)| (canvas_id, serde_json::Value::String(uuid.to_string())))
        .collect();

    if has_input_nodes {
        let deployment_revision_id = state
            .storage
            .deploy_flow_with_schedules_in_workspace(
                ctx.workspace_id,
                id,
                Some(ctx.user_id),
                &stored_flow,
                &hook_routes,
                &schedules,
            )
            .await
            .map_err(ApiError::from)?;
        let registered_routes = hook_route_urls(&hook_routes, id);
        let status = if has_schedules {
            "scheduled"
        } else {
            "deployed"
        };
        info!(flow_id = %id, routes = hook_routes.len(), schedules = schedules.len(), "Flow deployment updated");
        Ok(Json(serde_json::json!({
            "flow_id": id.to_string(),
            "status": status,
            "node_map": node_map,
            "routes": registered_routes,
            "deployment_revision_id": deployment_revision_id.to_string(),
        })))
    } else {
        let job_id = Uuid::now_v7();
        state
            .storage
            .enqueue_flow_job(NewFlowJob {
                job_id,
                workspace_id: ctx.workspace_id,
                flow_id: id,
                snapshot: stored_flow,
                trigger_node_id: None,
                trigger_payload: None,
                scheduled_at: None,
            })
            .await
            .map_err(ApiError::from)?;
        state.hook_limits.release(id);
        Ok(Json(serde_json::json!({
            "flow_id": id.to_string(),
            "trace_id": job_id.to_string(),
            "status": "queued",
            "node_map": node_map,
        })))
    }
}

/// Canvas node types that expose an HTTP hook entry point.
const HOOK_NODE_TYPES: [&str; 3] = ["http-in", "webhook", "webhook-trigger"];

/// Normalizes a configured hook path to the sub-path form used for matching:
/// empty or `"/"` becomes `"/"`, otherwise a single leading slash is ensured
/// (e.g. `"branch"` → `"/branch"`). This must mirror how `hook_handler`
/// derives the incoming sub-path so persisted routes and requests compare equal.
fn normalize_hook_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" {
        "/".to_string()
    } else {
        format!("/{}", trimmed.trim_start_matches('/'))
    }
}

/// Scans canvas_nodes for HTTP-trigger nodes and returns their exact routes.
/// Each flow gets its own namespace: /hook/{flow_id}/{path}.
///
/// Each route is bound to the canvas id of the trigger that declared it, so a
/// request is later authorized and executed against that node only (A-01).
/// Two triggers declaring the same method + path would make the route
/// ambiguous, so the deploy is rejected instead of picking one silently.
pub(crate) fn collect_hook_routes(stored: &Flow) -> Result<Vec<HookRoute>, ApiError> {
    let mut routes: Vec<HookRoute> = Vec::new();

    let canvas_nodes = match stored
        .metadata
        .positions
        .get("canvas_nodes")
        .and_then(|v| v.as_array())
    {
        Some(nodes) => nodes,
        None => return Ok(routes),
    };

    for node in canvas_nodes {
        let data = &node["data"];
        let node_type = data["type"].as_str().unwrap_or("");
        if !HOOK_NODE_TYPES.contains(&node_type) {
            continue;
        }

        // A trigger without an id cannot be bound to its route; skipping it
        // leaves no route, which fails closed.
        let Some(node_id) = node["id"].as_str().filter(|s| !s.is_empty()) else {
            warn!(node_type, "Skipping hook trigger without a canvas id");
            continue;
        };

        let config = &data["config"];
        let method = config["method"].as_str().unwrap_or("POST").to_uppercase();
        let path = normalize_hook_path(config["path"].as_str().unwrap_or("/"));

        if let Some(existing) = routes.iter().find(|r| r.method == method && r.path == path) {
            return Err(ApiError::bad_request(format!(
                "Duplicate hook route {method} {path}: declared by nodes '{}' and '{node_id}'",
                existing.node_id
            )));
        }

        routes.push(HookRoute {
            method,
            path,
            node_id: node_id.to_string(),
            node_type: node_type.to_string(),
        });
    }

    Ok(routes)
}

/// Builds the user-facing hook URLs (`/hook/{flow_id}{path}`) for display.
fn hook_route_urls(routes: &[HookRoute], flow_id: Uuid) -> Vec<serde_json::Value> {
    routes
        .iter()
        .map(|r| {
            let hook_path = if r.path == "/" {
                format!("/hook/{}", flow_id)
            } else {
                format!("/hook/{}{}", flow_id, r.path)
            };
            serde_json::json!({ "method": r.method, "path": hook_path })
        })
        .collect()
}

const OPENAPI_BODY_LIMIT: usize = 2 * 1024 * 1024;

fn openapi_summary_json(
    s: &z8run_storage::repository::OpenApiSpecSummary,
    operation_count: Option<usize>,
) -> serde_json::Value {
    let mut v = serde_json::json!({
        "id": s.id,
        "name": s.name,
        "title": s.title,
        "specVersion": s.spec_version,
        "createdAt": s.created_at,
    });
    if let Some(n) = operation_count {
        v["operationCount"] = n.into();
    }
    v
}

async fn parse_openapi(
    spec: serde_json::Value,
) -> Result<(serde_json::Value, z8run_core::openapi::ParsedSpec), ApiError> {
    let (spec, parsed) = tokio::task::spawn_blocking(move || {
        let parsed = z8run_core::openapi::parse_operations(&spec);
        (spec, parsed)
    })
    .await
    .map_err(|_| ApiError::internal("OpenAPI parser task failed"))?;
    let parsed = parsed.map_err(|error| ApiError {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        message: error.to_string(),
    })?;
    Ok((spec, parsed))
}

#[derive(serde::Deserialize)]
struct CreateOpenApiSpecRequest {
    name: String,
    spec: serde_json::Value,
}

/// GET /api/v1/openapi-specs — summaries for any workspace member.
async fn list_openapi_specs(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let specs = state
        .workspaces
        .list_openapi_specs(ctx.workspace_id)
        .await?;
    let specs: Vec<_> = specs
        .iter()
        .map(|s| openapi_summary_json(s, None))
        .collect();
    Ok(Json(serde_json::json!({ "specs": specs })))
}

/// POST /api/v1/openapi-specs — editor-only; parser failures are 422.
async fn create_openapi_spec(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
    Json(req): Json<CreateOpenApiSpecRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    ctx.require_editor()?;
    let name = req.name.trim().to_string();
    if name.is_empty() || name.chars().count() > 100 {
        return Err(ApiError::bad_request("name must be 1-100 characters"));
    }
    if !req.spec.is_object() {
        return Err(ApiError::bad_request("spec must be a JSON object"));
    }
    let (spec, parsed) = parse_openapi(req.spec).await?;
    let bytes = serde_json::to_vec(&spec).map_err(|e| ApiError::internal(e.to_string()))?;
    let sha256 = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bytes));
    let operation_count = parsed.operations.len();
    let summary = state
        .workspaces
        .create_openapi_spec(NewOpenApiSpec {
            workspace_id: ctx.workspace_id,
            name,
            title: parsed.title,
            spec_version: parsed.version,
            spec,
            sha256,
            created_by: Some(ctx.user_id),
        })
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(openapi_summary_json(&summary, Some(operation_count))),
    ))
}

/// GET /api/v1/openapi-specs/{id}/operations
async fn openapi_operations(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let spec = state
        .workspaces
        .get_openapi_spec(ctx.workspace_id, id)
        .await?
        .ok_or_else(|| ApiError::not_found("OpenAPI spec not found"))?;
    let (_, parsed) = parse_openapi(spec).await?;
    let operations: Vec<_> = parsed
        .operations
        .iter()
        .map(|o| {
            serde_json::json!({
                "operationId": o.operation_id,
                "method": o.method,
                "path": o.path,
                "summary": o.summary,
                "parameters": o.parameters,
                "requestBody": o.request_body,
                "securitySchemes": o.security_schemes,
            })
        })
        .collect();
    Ok(Json(
        serde_json::json!({ "servers": parsed.servers, "operations": operations }),
    ))
}

/// DELETE /api/v1/openapi-specs/{id} — editor-only.
async fn delete_openapi_spec(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    ctx.require_editor()?;
    if !state
        .workspaces
        .delete_openapi_spec(ctx.workspace_id, id)
        .await?
    {
        return Err(ApiError::not_found("OpenAPI spec not found"));
    }
    Ok(Json(serde_json::json!({ "removed": id })))
}

#[derive(serde::Deserialize)]
struct McpToolsRequest {
    #[serde(rename = "serverUrl")]
    server_url: String,
    #[serde(rename = "bearerToken")]
    bearer_token: Option<String>,
}

/// POST /api/v1/mcp/tools — editor-only tool inspector for the MCP node.
/// Errors never echo the token or the server URL.
async fn list_mcp_tools(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
    Json(req): Json<McpToolsRequest>,
) -> Result<axum::response::Response, ApiError> {
    ctx.require_editor()?;
    let Ok(_permit) = MCP_INSPECTOR_LIMIT.try_acquire() else {
        return Ok((
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({ "error": "MCP tool discovery is busy" })),
        )
            .into_response());
    };
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
    let server_url = req.server_url.trim().to_string();
    if server_url.is_empty() {
        return Err(ApiError::bad_request("serverUrl is required"));
    }
    let bearer_token = match req.bearer_token.filter(|t| !t.is_empty()) {
        Some(t) => match resolve_vault_refs(
            serde_json::Value::String(t),
            ctx.workspace_id,
            &*state.vault,
        )
        .await?
        {
            serde_json::Value::String(t) if t.starts_with("vault:") => {
                return Err(ApiError::bad_request("Vault credential not found"));
            }
            serde_json::Value::String(t) => Some(t),
            _ => None,
        },
        None => None,
    };
    let target = z8run_core::mcp::McpTarget {
        url: server_url,
        bearer_token,
        timeout: TIMEOUT,
    };
    let listed = z8run_core::mcp::list_tools(z8run_core::egress::client(), &target).await;
    Ok(match listed {
        Ok(tools) => Json(serde_json::json!({ "tools": tools })).into_response(),
        Err(error) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({ "error": error.to_string() })),
        )
            .into_response(),
    })
}

/// Recursively resolves `"vault:key-name"` references in a JSON value.
/// Strings starting with `"vault:"` are replaced with the decrypted value
/// from the credential vault. Other values pass through unchanged.
async fn resolve_vault_refs(
    value: serde_json::Value,
    workspace_id: Uuid,
    vault: &dyn CredentialVault,
) -> Result<serde_json::Value, ApiError> {
    match value {
        serde_json::Value::String(s) if s.starts_with("vault:") => {
            let key = &s[6..];
            if key.starts_with(crate::integrations::INTEGRATION_VAULT_PREFIX) {
                return Err(ApiError::bad_request("Reserved vault reference"));
            }
            match vault.retrieve_in_workspace(workspace_id, key).await {
                Ok(secret) => Ok(serde_json::Value::String(secret)),
                Err(e) => {
                    warn!(vault_key = key, error = %e, "Failed to resolve vault reference");
                    Ok(serde_json::Value::String(s))
                }
            }
        }
        serde_json::Value::Object(map) => {
            let mut resolved = serde_json::Map::new();
            for (k, v) in map {
                resolved.insert(
                    k,
                    Box::pin(resolve_vault_refs(v, workspace_id, vault)).await?,
                );
            }
            Ok(serde_json::Value::Object(resolved))
        }
        serde_json::Value::Array(values) => {
            let mut resolved = Vec::with_capacity(values.len());
            for value in values {
                resolved.push(Box::pin(resolve_vault_refs(value, workspace_id, vault)).await?);
            }
            Ok(serde_json::Value::Array(resolved))
        }
        other => Ok(other),
    }
}

async fn plugin_node_config(
    config: serde_json::Value,
    manifest: &z8run_runtime::PluginManifest,
    workspace_id: Uuid,
    vault: &dyn CredentialVault,
) -> Result<serde_json::Value, ApiError> {
    fn contains_vault_reference(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::String(value) => value.starts_with("vault:"),
            serde_json::Value::Array(values) => values.iter().any(contains_vault_reference),
            serde_json::Value::Object(values) => values.values().any(contains_vault_reference),
            _ => false,
        }
    }

    let mut config = match config {
        serde_json::Value::Null => serde_json::json!({}),
        serde_json::Value::Object(_) => config,
        _ => {
            return Err(ApiError::bad_request(
                "Plugin node config must be an object",
            ))
        }
    };
    let object = config.as_object_mut().expect("config is an object");
    if object.contains_key("__credentials") {
        return Err(ApiError::bad_request(
            "Reserved plugin config key '__credentials'",
        ));
    }
    let credentials = object
        .remove("credentials")
        .unwrap_or_else(|| serde_json::json!({}));
    let credentials = credentials
        .as_object()
        .ok_or_else(|| ApiError::bad_request("'credentials' must be an object"))?;
    if contains_vault_reference(&config) {
        return Err(ApiError::bad_request(
            "Plugin nodes may use vault secrets only through declared credentials",
        ));
    }

    let mut bound = serde_json::Map::new();
    for (name, value) in credentials {
        if !manifest
            .credentials
            .iter()
            .any(|credential| credential.name == *name)
        {
            return Err(ApiError::bad_request(format!(
                "Unknown plugin credential '{name}'"
            )));
        }
        let Some(reference) = value.as_str().filter(|value| value.starts_with("vault:")) else {
            return Err(ApiError::bad_request(format!(
                "Credential '{name}' must be a vault reference"
            )));
        };
        let key = &reference[6..];
        if key.starts_with("__integrations/") {
            return Err(ApiError::bad_request("Reserved vault reference"));
        }
        let secret = vault
            .retrieve_in_workspace(workspace_id, key)
            .await
            .map_err(|_| ApiError::bad_request(format!("Credential '{name}' is unavailable")))?;
        bound.insert(name.clone(), serde_json::Value::String(secret));
    }
    if !bound.is_empty() {
        config.as_object_mut().expect("config is an object").insert(
            "__credentials".to_string(),
            serde_json::Value::Object(bound),
        );
    }
    Ok(config)
}

/// Converts the frontend canvas state (stored in metadata) into
/// an executable core Flow with proper Nodes and Edges.
pub(crate) async fn canvas_to_flow(
    stored: &Flow,
    workspace_id: Uuid,
    vault: &dyn CredentialVault,
    plugins: &[z8run_runtime::PluginManifest],
) -> Result<(Flow, std::collections::HashMap<String, Uuid>), ApiError> {
    let canvas_nodes = stored
        .metadata
        .positions
        .get("canvas_nodes")
        .and_then(|v| v.as_array())
        .ok_or_else(|| ApiError::bad_request("No canvas nodes found. Save the flow first."))?;

    let canvas_edges = stored
        .metadata
        .positions
        .get("canvas_edges")
        .and_then(|v| v.as_array())
        .unwrap_or(&Vec::new())
        .clone();

    let mut flow = Flow::new(&stored.name);
    flow.id = stored.id;
    flow.description = stored.description.clone();

    // Namespace UUID for deterministic ID generation.
    // Same flow_id + canvas_id always produces the same core UUID,
    // so Deploy and hook trigger share the same node mapping.
    let namespace = stored.id;

    // Map canvas node IDs (strings like "node_123") to core UUIDs
    let mut id_map: std::collections::HashMap<String, Uuid> = std::collections::HashMap::new();

    for canvas_node in canvas_nodes {
        let canvas_id = canvas_node["id"].as_str().unwrap_or("unknown").to_string();
        let data = &canvas_node["data"];

        // Extract the node type (try "type" first, then "nodeType" for curl-created nodes)
        let node_type_str = data["type"]
            .as_str()
            .or_else(|| data["nodeType"].as_str())
            .unwrap_or("function");
        let label = data["label"].as_str().unwrap_or("Node");

        // Build core Node with appropriate ports based on type
        let mut core_node = Node::new(label, node_type_str);

        // Override with deterministic UUID: same canvas_id always → same core UUID
        core_node.id = Uuid::new_v5(&namespace, canvas_id.as_bytes());

        // Add input ports based on canvas data
        if let Some(inputs) = data["inputs"].as_array() {
            for input in inputs {
                let port_name = input["id"].as_str().unwrap_or("input");
                let port_type = parse_port_type(input["type"].as_str().unwrap_or("any"));
                core_node = core_node.with_input(port_name, port_type);
            }
        } else {
            // Default: single input
            core_node = core_node.with_input("input", PortType::Any);
        }

        // Add output ports based on canvas data
        if let Some(outputs) = data["outputs"].as_array() {
            for output in outputs {
                let port_name = output["id"].as_str().unwrap_or("output");
                let port_type = parse_port_type(output["type"].as_str().unwrap_or("any"));
                core_node = core_node.with_output(port_name, port_type);
            }
        } else {
            // Default: single output
            core_node = core_node.with_output("output", PortType::Any);
        }

        if let Some(manifest) = plugins
            .iter()
            .find(|manifest| manifest.name == node_type_str)
        {
            core_node = core_node.with_config(
                plugin_node_config(
                    data.get("config")
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!({})),
                    manifest,
                    workspace_id,
                    vault,
                )
                .await?,
            );
        } else if node_type_str == "script" {
            let mut config = data
                .get("config")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            validate_script_canvas_config(&config)?;
            let object = config
                .as_object_mut()
                .ok_or_else(|| ApiError::bad_request("Script node config must be an object"))?;
            object.insert(
                "__z8_workspace".into(),
                serde_json::Value::String(workspace_id.to_string()),
            );
            core_node = core_node.with_config(config);
        } else if node_type_str == "duckle" {
            let config = data
                .get("config")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            validate_duckle_node_config(&config)?;
            let resolved = resolve_vault_refs(config, workspace_id, vault).await?;
            core_node = core_node.with_config(resolved);
        } else if node_type_str == "flyte2" {
            let mut config = data
                .get("config")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            z8run_core::nodes::flyte2::validate_flyte2_config(&config)
                .map_err(ApiError::bad_request)?;
            let object = config
                .as_object_mut()
                .ok_or_else(|| ApiError::bad_request("Flyte 2 node config must be an object"))?;
            let token = object
                .get("bearerToken")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if token.strip_prefix("vault:").is_none_or(|key| {
                let key = key.trim();
                key.is_empty() || key.starts_with(crate::integrations::INTEGRATION_VAULT_PREFIX)
            }) {
                return Err(ApiError::bad_request(
                    "Flyte 2 bearerToken must be a non-reserved workspace vault reference",
                ));
            }
            object.insert(
                "__z8_workspace".into(),
                serde_json::Value::String(workspace_id.to_string()),
            );
            object.insert(
                "__z8_flow".into(),
                serde_json::Value::String(stored.id.to_string()),
            );
            object.insert(
                "__z8_node".into(),
                serde_json::Value::String(core_node.id.to_string()),
            );
            core_node = core_node.with_config(config);
        } else if node_type_str == "zen_decision" {
            let config = data
                .get("config")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            z8run_core::nodes::zen_decision::validate_zen_decision_config(&config)
                .map_err(ApiError::bad_request)?;
            core_node = core_node.with_config(config);
        } else if let Some(config) = data.get("config") {
            if node_type_str == "resonate" {
                let mut config = config.clone();
                let object = config.as_object_mut().ok_or_else(|| {
                    ApiError::bad_request("Resonate node config must be an object")
                })?;
                let action = object
                    .get("action")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("invoke");
                let token = object
                    .get("bearerToken")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                if !token.is_empty()
                    && token.strip_prefix("vault:").is_none_or(|key| {
                        key.is_empty()
                            || key.starts_with(crate::integrations::INTEGRATION_VAULT_PREFIX)
                    })
                {
                    return Err(ApiError::bad_request(
                        "Resonate bearerToken must be a non-reserved workspace vault reference",
                    ));
                }
                if action == "invoke" && token.is_empty() {
                    return Err(ApiError::bad_request(
                        "Resonate invoke requires a workspace vault bearerToken reference",
                    ));
                }
                object.insert(
                    "__z8_workspace".into(),
                    serde_json::Value::String(workspace_id.to_string()),
                );
                object.insert(
                    "__z8_flow".into(),
                    serde_json::Value::String(stored.id.to_string()),
                );
                object.insert(
                    "__z8_node".into(),
                    serde_json::Value::String(core_node.id.to_string()),
                );
                core_node = core_node.with_config(config);
            } else {
                let resolved = resolve_vault_refs(config.clone(), workspace_id, vault).await?;
                core_node = core_node.with_config(resolved);
            }
        }

        id_map.insert(canvas_id, core_node.id);
        flow.nodes.push(core_node);
    }

    // Convert canvas edges to core Edges
    for canvas_edge in &canvas_edges {
        let source = canvas_edge["source"].as_str().unwrap_or("");
        let target = canvas_edge["target"].as_str().unwrap_or("");
        let source_handle = canvas_edge["sourceHandle"].as_str().unwrap_or("output");
        let target_handle = canvas_edge["targetHandle"].as_str().unwrap_or("input");

        if let (Some(&from_id), Some(&to_id)) = (id_map.get(source), id_map.get(target)) {
            let edge = Edge::new(from_id, source_handle, to_id, target_handle);
            flow.edges.push(edge);
        } else {
            warn!(
                source = source,
                target = target,
                "Skipping edge with unknown nodes"
            );
        }
    }

    Ok((flow, id_map))
}

fn parse_port_type(s: &str) -> PortType {
    match s {
        "string" => PortType::String,
        "number" => PortType::Number,
        "boolean" => PortType::Boolean,
        "object" => PortType::Object,
        "array" => PortType::Array,
        "binary" => PortType::Binary,
        _ => PortType::Any,
    }
}

fn require_integration_owner(ctx: &WorkspaceContext) -> Result<(), ApiError> {
    if ctx.role == WorkspaceRole::Owner {
        Ok(())
    } else {
        Err(ApiError::forbidden("Owner role required"))
    }
}

fn integration_provisioning_allowed() -> Result<(), ApiError> {
    let base = std::env::var("Z8_PUBLIC_BASE_URL").map_err(|_| {
        ApiError::bad_request("Integration provisioning requires Z8_PUBLIC_BASE_URL")
    })?;
    let url = url::Url::parse(&base)
        .map_err(|_| ApiError::bad_request("Z8_PUBLIC_BASE_URL is invalid"))?;
    let loopback = url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    });
    if url.scheme() == "https" || (url.scheme() == "http" && loopback) {
        // HTTPS termination and backend network isolation are operator responsibilities.
        Ok(())
    } else {
        Err(ApiError::bad_request(
            "Integration provisioning requires HTTPS except on loopback",
        ))
    }
}

fn required_integration_text<'a>(
    body: &'a serde_json::Value,
    field: &str,
    max_bytes: usize,
) -> Result<&'a str, ApiError> {
    let value = body
        .get(field)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| ApiError::bad_request(format!("Missing '{field}' field")))?;
    if value.trim().is_empty() || value.len() > max_bytes {
        return Err(ApiError::bad_request(format!(
            "'{field}' must be 1-{max_bytes} bytes"
        )));
    }
    Ok(value)
}

fn random_integration_secret() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn no_store_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    headers
}

async fn cleanup_integration_secret(state: &AppState, workspace_id: Uuid, key: &str) {
    if let Err(error) = state.vault.delete_in_workspace(workspace_id, key).await {
        warn!(vault_key = key, error = %error, "Failed to clean up integration secret");
    }
}

async fn delete_integration_secret(
    state: &AppState,
    workspace_id: Uuid,
    key: &str,
) -> Result<(), ApiError> {
    state
        .vault
        .delete_in_workspace(workspace_id, key)
        .await
        .map_err(|error| {
            warn!(vault_key = key, error = %error, "Failed to remove integration secret");
            ApiError::internal("Failed to remove integration secret")
        })
}

/// POST /api/v1/integrations/connectors/:connector/bindings
async fn create_integration_binding(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
    Path(connector): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Result<(StatusCode, HeaderMap, Json<serde_json::Value>), ApiError> {
    let spec = state
        .connector(&connector)
        .ok_or_else(|| ApiError::not_found("Connector not found"))?;
    require_integration_owner(&ctx)?;
    integration_provisioning_allowed()?;
    let external_account_id = required_integration_text(&body, "external_account_id", 128)?;
    let source = body
        .get("source")
        .filter(|value| value.is_object())
        .ok_or_else(|| ApiError::bad_request("Missing 'source' field"))?;
    let source_kind = required_integration_text(source, "kind", 64)?;
    if !spec.supports_source_kind(source_kind) {
        return Err(ApiError::bad_request("Unsupported source kind"));
    }
    let source_ref = required_integration_text(source, "ref", 128)?;
    let flow_id = body["flow_id"]
        .as_str()
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or_else(|| ApiError::bad_request("'flow_id' must be a UUID"))?;
    let revision_id = body["deployment_revision_id"]
        .as_str()
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or_else(|| ApiError::bad_request("'deployment_revision_id' must be a UUID"))?;
    let snapshot = state
        .storage
        .get_deployment_revision_in_workspace(ctx.workspace_id, flow_id, revision_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("Deployment revision not found"))?;
    if collect_hook_routes(&snapshot)?.len() != 1 {
        return Err(ApiError::bad_request(
            "Pinned deployment must contain exactly one webhook trigger",
        ));
    }

    let binding_id = Uuid::now_v7();
    let key_id = Uuid::now_v7();
    let secret = random_integration_secret();
    let vault_key = crate::integrations::key_vault_name(&spec.id, binding_id, key_id);
    if let Err(error) = state
        .vault
        .store_in_workspace(ctx.workspace_id, &vault_key, &secret, Some(ctx.user_id))
        .await
    {
        warn!(error = %error, "Failed to store integration binding secret");
        cleanup_integration_secret(&state, ctx.workspace_id, &vault_key).await;
        return Err(ApiError::internal(
            "Failed to provision integration binding",
        ));
    }
    if let Err(error) = state
        .storage
        .create_integration_binding(
            ctx.workspace_id,
            &spec.id,
            external_account_id,
            source_kind,
            source_ref,
            flow_id,
            revision_id,
            binding_id,
            key_id,
        )
        .await
    {
        cleanup_integration_secret(&state, ctx.workspace_id, &vault_key).await;
        return Err(ApiError::from(error));
    }

    Ok((
        StatusCode::CREATED,
        no_store_headers(),
        Json(serde_json::json!({
            "z8_binding_id": binding_id,
            "key_id": key_id,
            "secret": secret,
        })),
    ))
}

/// POST /api/v1/integrations/connectors/:connector/bindings/:id/rotate
async fn rotate_integration_binding_key(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
    Path((connector, binding_id)): Path<(String, Uuid)>,
) -> Result<(StatusCode, HeaderMap, Json<serde_json::Value>), ApiError> {
    let spec = state
        .connector(&connector)
        .ok_or_else(|| ApiError::not_found("Connector not found"))?;
    require_integration_owner(&ctx)?;
    integration_provisioning_allowed()?;
    let key_id = Uuid::now_v7();
    let secret = random_integration_secret();
    let vault_key = crate::integrations::key_vault_name(&spec.id, binding_id, key_id);
    if let Err(error) = state
        .vault
        .store_in_workspace(ctx.workspace_id, &vault_key, &secret, Some(ctx.user_id))
        .await
    {
        warn!(error = %error, "Failed to store rotated integration key");
        cleanup_integration_secret(&state, ctx.workspace_id, &vault_key).await;
        return Err(ApiError::internal("Failed to rotate integration key"));
    }
    if let Err(error) = state
        .storage
        .rotate_integration_binding_key(ctx.workspace_id, &spec.id, binding_id, key_id)
        .await
    {
        cleanup_integration_secret(&state, ctx.workspace_id, &vault_key).await;
        return Err(ApiError::from(error));
    }
    Ok((
        StatusCode::CREATED,
        no_store_headers(),
        Json(serde_json::json!({ "key_id": key_id, "secret": secret })),
    ))
}
/// DELETE /api/v1/integrations/connectors/:connector/bindings/:id/keys/:key_id
async fn retire_integration_binding_key(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
    Path((connector, binding_id, key_id)): Path<(String, Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let spec = state
        .connector(&connector)
        .ok_or_else(|| ApiError::not_found("Connector not found"))?;
    require_integration_owner(&ctx)?;
    state
        .storage
        .retire_integration_binding_key(ctx.workspace_id, &spec.id, binding_id, key_id)
        .await
        .map_err(ApiError::from)?;
    delete_integration_secret(
        &state,
        ctx.workspace_id,
        &crate::integrations::key_vault_name(&spec.id, binding_id, key_id),
    )
    .await?;
    Ok(Json(serde_json::json!({ "status": "retired" })))
}
/// DELETE /api/v1/integrations/connectors/:connector/bindings/:id
async fn disable_integration_binding(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
    Path((connector, binding_id)): Path<(String, Uuid)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let spec = state
        .connector(&connector)
        .ok_or_else(|| ApiError::not_found("Connector not found"))?;
    require_integration_owner(&ctx)?;
    let key_ids = state
        .storage
        .disable_integration_binding(ctx.workspace_id, &spec.id, binding_id)
        .await
        .map_err(ApiError::from)?;
    for key_id in key_ids {
        delete_integration_secret(
            &state,
            ctx.workspace_id,
            &crate::integrations::key_vault_name(&spec.id, binding_id, key_id),
        )
        .await?;
    }
    Ok(Json(serde_json::json!({ "status": "disabled" })))
}

/// GET /api/v1/vault
/// List all credential keys (not values!)
async fn list_credentials(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
) -> Result<Json<serde_json::Value>, ApiError> {
    ctx.require_editor()?;
    let mut keys = state
        .vault
        .list_keys_in_workspace(ctx.workspace_id)
        .await
        .map_err(|e| ApiError::internal(format!("Vault error: {}", e)))?;
    keys.retain(|key| !key.starts_with(crate::integrations::INTEGRATION_VAULT_PREFIX));
    Ok(Json(serde_json::json!({ "keys": keys })))
}

/// POST /api/v1/vault
/// Store a credential
/// Body: { "key": "openai_api_key", "value": "sk-..." }
async fn store_credential(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let key = body["key"]
        .as_str()
        .ok_or_else(|| ApiError::bad_request("Missing 'key' field"))?;
    if key.starts_with(crate::integrations::INTEGRATION_VAULT_PREFIX) {
        return Err(ApiError::not_found("Credential not found"));
    }
    ctx.require_editor()?;
    let value = body["value"]
        .as_str()
        .ok_or_else(|| ApiError::bad_request("Missing 'value' field"))?;

    state
        .vault
        .store_in_workspace(ctx.workspace_id, key, value, Some(ctx.user_id))
        .await
        .map_err(|e| ApiError::internal(format!("Vault error: {}", e)))?;

    Ok(Json(serde_json::json!({ "status": "stored", "key": key })))
}

/// GET /api/v1/vault/:key
/// Retrieve a credential value
async fn get_credential(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
    Path(key): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if key.starts_with(crate::integrations::INTEGRATION_VAULT_PREFIX) {
        return Err(ApiError::not_found("Credential not found"));
    }
    ctx.require_editor()?;
    let value = state
        .vault
        .retrieve_in_workspace(ctx.workspace_id, &key)
        .await
        .map_err(|e| ApiError::internal(format!("Vault error: {}", e)))?;
    Ok(Json(serde_json::json!({ "key": key, "value": value })))
}

/// DELETE /api/v1/vault/:key
/// Delete a credential
async fn delete_credential(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
    Path(key): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if key.starts_with(crate::integrations::INTEGRATION_VAULT_PREFIX) {
        return Err(ApiError::not_found("Credential not found"));
    }
    ctx.require_editor()?;
    state
        .vault
        .delete_in_workspace(ctx.workspace_id, &key)
        .await
        .map_err(|e| ApiError::internal(format!("Vault error: {}", e)))?;
    Ok(Json(serde_json::json!({ "status": "deleted", "key": key })))
}

/// GET /api/v1/flows/:id/executions
/// Returns persisted execution history for a flow visible in the active workspace.
async fn get_executions(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    // Scoped to the active workspace: another workspace's flow id is a 404.
    let history = state
        .executions
        .get_history_in_workspace(ctx.workspace_id, id, 50)
        .await
        .map_err(ApiError::from)?;

    Ok(Json(serde_json::json!({
        "flow_id": id.to_string(),
        "executions": history,
    })))
}

/// POST /api/v1/flows/:id/stop
async fn stop_flow(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    ctx.require_editor()?;
    state
        .storage
        .get_flow_in_workspace(ctx.workspace_id, id)
        .await
        .map_err(ApiError::from)?;

    state
        .storage
        .stop_flow_jobs_in_workspace(ctx.workspace_id, id, chrono::Utc::now())
        .await
        .map_err(ApiError::from)?;
    let local_stop = state.engine.stop(id).await;
    let remote_stop = if let Some(cluster) = &state.cluster {
        cluster.request_hook_cancellation(id).await.map(|_| ())
    } else {
        Ok(())
    };
    local_stop.map_err(ApiError::from)?;
    remote_stop.map_err(|error| {
        warn!(%error, %id, "Could not persist cancellation for remote hook executions");
        ApiError::internal("Failed to cancel remote hook executions")
    })?;

    state.hook_limits.release(id);
    Ok(Json(serde_json::json!({
        "flow_id": id.to_string(),
        "status": "stopped",
    })))
}

/// Returns the `data.config` of canvas node `node_id` in `flow`, if present.
fn trigger_node_config(flow: &Flow, node_id: &str) -> Option<serde_json::Value> {
    flow.metadata
        .positions
        .get("canvas_nodes")?
        .as_array()?
        .iter()
        .find(|n| n["id"].as_str() == Some(node_id))
        .map(|n| n["data"]["config"].clone())
}

fn has_resonate_resolve_downstream(flow: &Flow, trigger_id: &str) -> bool {
    let Some(nodes) = flow
        .metadata
        .positions
        .get("canvas_nodes")
        .and_then(serde_json::Value::as_array)
    else {
        return false;
    };
    let nodes: HashMap<&str, &serde_json::Value> = nodes
        .iter()
        .filter_map(|node| Some((node.get("id")?.as_str()?, node)))
        .collect();
    if !nodes.contains_key(trigger_id) {
        return false;
    }
    let mut outgoing: HashMap<&str, Vec<&str>> = HashMap::new();
    if let Some(edges) = flow
        .metadata
        .positions
        .get("canvas_edges")
        .and_then(serde_json::Value::as_array)
    {
        for edge in edges {
            if let (Some(source), Some(target)) = (edge["source"].as_str(), edge["target"].as_str())
            {
                if nodes.contains_key(source) && nodes.contains_key(target) {
                    outgoing.entry(source).or_default().push(target);
                }
            }
        }
    }

    let mut visited = std::collections::HashSet::from([trigger_id]);
    let mut queue = std::collections::VecDeque::from([trigger_id]);
    while let Some(source) = queue.pop_front() {
        if let Some(targets) = outgoing.get(source) {
            for target in targets {
                if visited.insert(*target) {
                    queue.push_back(target);
                }
            }
        }
    }
    visited.iter().any(|id| {
        nodes.get(*id).is_some_and(|node| {
            let node_type = node["data"]
                .get("type")
                .or_else(|| node["data"].get("nodeType"))
                .and_then(serde_json::Value::as_str);
            node_type == Some("resonate")
                && node["data"]["config"]["action"].as_str() == Some("resolve")
        })
    })
}

/// Why a hook request failed its trigger's auth policy.
#[derive(Debug, PartialEq, Eq)]
enum HookAuthError {
    /// The request did not present valid credentials (401).
    Unauthorized(&'static str),
    /// The trigger's own configuration is unusable (500). Never fails open.
    Misconfigured(&'static str),
}

/// Constant-time byte comparison. Only the length (not a secret) can leak.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Verifies a request against a trigger's auth policy, given the already
/// resolved `expected` secret. Unknown auth types are rejected (fail closed).
fn verify_hook_auth(
    auth_type: &str,
    expected: &str,
    headers: &HeaderMap,
    body: &str,
) -> Result<(), HookAuthError> {
    use HookAuthError::{Misconfigured, Unauthorized};

    if auth_type == "none" {
        return Ok(());
    }
    if expected.is_empty() {
        return Err(Misconfigured("Webhook auth token not configured"));
    }

    let authorization = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    match auth_type {
        "bearer" => {
            let token = authorization
                .strip_prefix("Bearer ")
                .or_else(|| authorization.strip_prefix("bearer "));
            match token {
                Some(t) if ct_eq(t.as_bytes(), expected.as_bytes()) => Ok(()),
                _ => Err(Unauthorized(
                    "Unauthorized: invalid or missing Bearer token",
                )),
            }
        }
        "basic" => {
            // Expected secret is "username:password"; the header carries it base64-encoded.
            let decoded = authorization
                .strip_prefix("Basic ")
                .or_else(|| authorization.strip_prefix("basic "))
                .and_then(|b64| {
                    use base64::Engine;
                    base64::engine::general_purpose::STANDARD.decode(b64).ok()
                });
            match decoded {
                Some(bytes) if ct_eq(&bytes, expected.as_bytes()) => Ok(()),
                _ => Err(Unauthorized(
                    "Unauthorized: invalid or missing Basic credentials",
                )),
            }
        }
        "hmac" => {
            // HMAC-SHA256 of the raw body, from X-Signature or X-Hub-Signature-256.
            use hmac::{Hmac, Mac};
            let raw_sig = headers
                .get("x-signature")
                .or_else(|| headers.get("x-hub-signature-256"))
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let provided = raw_sig.strip_prefix("sha256=").unwrap_or(raw_sig);
            let mut mac = Hmac::<sha2::Sha256>::new_from_slice(expected.as_bytes())
                .map_err(|_| Misconfigured("Invalid HMAC key configuration"))?;
            mac.update(body.as_bytes());
            // `verify_slice` is constant-time; malformed hex decodes to empty and fails.
            mac.verify_slice(&hex::decode(provided).unwrap_or_default())
                .map_err(|_| Unauthorized("Unauthorized: HMAC signature mismatch"))
        }
        _ => Err(Misconfigured("Unsupported webhook auth type")),
    }
}

/// Enforces a trigger's auth policy for an incoming hook request.
///
/// Resolves `vault:` token references in the flow's workspace, then delegates to
/// [`verify_hook_auth`]. The error is the ready-to-send HTTP response.
async fn authorize_trigger(
    config: &serde_json::Value,
    headers: &HeaderMap,
    body: &str,
    workspace_id: Uuid,
    vault: &dyn CredentialVault,
) -> Result<Option<(String, chrono::DateTime<chrono::Utc>)>, (StatusCode, Json<serde_json::Value>)>
{
    let reject = |status: StatusCode, msg: &str| (status, Json(serde_json::json!({"error": msg})));

    let auth_type = config["authType"].as_str().unwrap_or("none");
    match auth_type {
        "none" => return Ok(None),
        "bearer" | "basic" | "hmac" | "hmac-sha256-replay" => {}
        other => {
            // Fail closed: an auth type we don't understand must not let requests through.
            warn!(
                auth_type = other,
                "Hook rejected: unsupported webhook auth type"
            );
            return Err(reject(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Unsupported webhook auth type",
            ));
        }
    }

    let raw_token = config["authToken"].as_str().unwrap_or("");
    if auth_type == "hmac-sha256-replay"
        && raw_token.strip_prefix("vault:").is_none_or(|key| {
            key.is_empty() || key.starts_with(crate::integrations::INTEGRATION_VAULT_PREFIX)
        })
    {
        return Err(reject(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Replay-protected webhook secret is not configured in the workspace vault",
        ));
    }
    let expected = match raw_token.strip_prefix("vault:") {
        Some(key) => vault
            .retrieve_in_workspace(workspace_id, key)
            .await
            .map_err(|e| {
                warn!(error = %e, key, "Failed to resolve vault ref for webhook auth");
                reject(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to resolve auth credential",
                )
            })?,
        None => raw_token.to_string(),
    };

    if auth_type == "hmac-sha256-replay" {
        let timestamp = headers
            .get("x-z8-timestamp")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        let nonce = headers
            .get("x-z8-nonce")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        let signature = headers
            .get("x-z8-signature")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        return crate::resonate::verify_replay_hmac(
            &expected,
            timestamp,
            nonce,
            signature,
            body.as_bytes(),
            chrono::Utc::now(),
        )
        .map(|expires_at| Some((nonce.to_string(), expires_at)))
        .map_err(|error| match error {
            crate::resonate::ReplayAuthError::Unauthorized => reject(
                StatusCode::UNAUTHORIZED,
                "Unauthorized: invalid or expired signature",
            ),
            crate::resonate::ReplayAuthError::Misconfigured => reject(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Invalid HMAC key configuration",
            ),
        });
    }
    verify_hook_auth(auth_type, &expected, headers, body)
        .map(|()| None)
        .map_err(|e| match e {
            HookAuthError::Unauthorized(msg) => reject(StatusCode::UNAUTHORIZED, msg),
            HookAuthError::Misconfigured(msg) => reject(StatusCode::INTERNAL_SERVER_ERROR, msg),
        })
}

/// Restricts `flow` to `trigger` and everything reachable downstream of it.
///
/// The engine delivers the trigger message to every root node, so without this
/// a request to one trigger would also fire every other trigger's branch.
/// Edges coming from pruned nodes are dropped too, so a shared downstream node
/// only receives this branch's messages.
pub(crate) fn restrict_to_trigger(flow: &mut Flow, trigger: Uuid) {
    let mut keep = std::collections::HashSet::from([trigger]);
    let mut queue = std::collections::VecDeque::from([trigger]);
    while let Some(node) = queue.pop_front() {
        for edge in flow.edges.iter().filter(|e| e.from_node == node) {
            if keep.insert(edge.to_node) {
                queue.push_back(edge.to_node);
            }
        }
    }
    flow.nodes.retain(|n| keep.contains(&n.id));
    flow.edges
        .retain(|e| keep.contains(&e.from_node) && keep.contains(&e.to_node));
}

/// ANY /hook/{flow_id} or /hook/{flow_id}/{*path}
///
/// Unified hook handler for all input node types (http-in, webhook, etc.).
/// Each flow gets its own namespace under /hook/{flow_id}, preventing
/// route collisions between flows - ready for multi-tenant SaaS.
///
/// Examples:
///   POST /hook/{flow_id}              → triggers the flow (root path)
///   POST /hook/{flow_id}/branch       → matches http-in with path="/branch"
///   GET  /hook/{flow_id}/users?id=5   → matches http-in with path="/users"
async fn hook_handler(
    State(state): State<Arc<AppState>>,
    Path(params): Path<HashMap<String, String>>,
    Query(query_params): Query<HashMap<String, String>>,
    method: axum::http::Method,
    headers: HeaderMap,
    body: String,
) -> impl IntoResponse {
    // Extract flow_id and optional sub-path
    let flow_id_str = match params.get("flow_id") {
        Some(id) => id,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "Missing flow_id"})),
            );
        }
    };

    let flow_id: Uuid = match flow_id_str.parse() {
        Ok(id) => id,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": format!("Invalid flow_id: {}", flow_id_str)})),
            );
        }
    };

    // Sub-path from the wildcard capture (e.g. "branch" or "users/123")
    let sub_path = params
        .get("path")
        .map(|p| format!("/{}", p))
        .unwrap_or_else(|| "/".to_string());

    let method_str = method.to_string().to_uppercase();

    info!(
        flow_id = %flow_id,
        method = %method_str,
        path = %sub_path,
        "Hook triggered"
    );

    // Authorize against the persisted hook routes BEFORE loading or running
    // anything: the flow must be deployed AND expose this exact method + path.
    // This blocks triggering an arbitrary flow by id, using the wrong HTTP
    // method, or hitting a path the flow never configured. The matched route
    // also yields the flow's workspace, which scopes credential resolution to its vault.
    let hook = match state
        .storage
        .find_hook_route_scoped(flow_id, &method_str, &sub_path)
        .await
    {
        Ok(Some(hook)) => hook,
        Ok(None) => {
            warn!(flow_id = %flow_id, method = %method_str, path = %sub_path,
                "Hook rejected: no matching deployed route");
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": "No matching hook route for this flow, method, and path"
                })),
            );
        }
        Err(e) => {
            error!(error = %e, "Failed to look up hook route");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "Internal error"})),
            );
        }
    };
    let workspace_id = hook.workspace_id;

    // Run the deployed snapshot, never the live (editable) flow (A-05).
    let snapshot = match state
        .storage
        .get_deployment_in_workspace(workspace_id, flow_id)
        .await
    {
        Ok(Some(flow)) => flow,
        Ok(None) => {
            warn!(flow_id = %flow_id, "Hook rejected: route has no deployment snapshot");
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "Flow is not deployed"})),
            );
        }
        Err(e) => {
            error!(error = %e, "Failed to load deployment snapshot");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "Internal error"})),
            );
        }
    };

    // Enforce the auth policy of the trigger bound to THIS route (A-01), not
    // of whichever trigger happens to come first on the canvas.
    let Some(trigger_config) = trigger_node_config(&snapshot, &hook.node_id) else {
        error!(flow_id = %flow_id, node_id = %hook.node_id, "Deployed trigger node missing from snapshot");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "Deployed trigger not found"})),
        );
    };
    let replay_nonce = match authorize_trigger(
        &trigger_config,
        &headers,
        &body,
        workspace_id,
        state.vault.as_ref(),
    )
    .await
    {
        Ok(nonce) => nonce,
        Err(rejection) => {
            info!(flow_id = %flow_id, node_id = %hook.node_id, "Hook rejected by trigger auth policy");
            return rejection;
        }
    };

    if let Some((nonce, expires_at)) = replay_nonce {
        match state
            .storage
            .consume_resonate_callback_nonce(workspace_id, &nonce, expires_at, chrono::Utc::now())
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(serde_json::json!({"error": "Unauthorized: replayed callback"})),
                );
            }
            Err(error) => {
                error!(%error, %flow_id, "Could not consume Resonate callback nonce");
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({"error": "Callback replay protection unavailable"})),
                );
            }
        }
    }

    if trigger_config["authType"].as_str() == Some("hmac-sha256-replay") {
        if let Ok(payload) = serde_json::from_str::<serde_json::Value>(&body) {
            if let Some(action) = payload.get("action").and_then(serde_json::Value::as_str) {
                let result = match action {
                    "register" => {
                        let parent = payload["parent_promise_id"].as_str().unwrap_or("");
                        let child = payload["approval_promise_id"].as_str().unwrap_or("");
                        if parent.is_empty() || child.is_empty() {
                            return (
                                StatusCode::BAD_REQUEST,
                                Json(
                                    serde_json::json!({"error": "parent_promise_id and approval_promise_id are required"}),
                                ),
                            );
                        }
                        state
                            .resonate_gateway
                            .register_child_for_flow(workspace_id, flow_id, parent, child)
                            .await
                            .map(|()| serde_json::json!({"status": "registered"}))
                    }
                    "resolve" => {
                        let promise_id = payload["approval_promise_id"].as_str().unwrap_or("");
                        let state_name = payload["state"].as_str().unwrap_or("");
                        if promise_id.is_empty() || !matches!(state_name, "resolved" | "rejected") {
                            return (
                                StatusCode::BAD_REQUEST,
                                Json(
                                    serde_json::json!({"error": "approval_promise_id and a resolved/rejected state are required"}),
                                ),
                            );
                        }
                        if !has_resonate_resolve_downstream(&snapshot, &hook.node_id) {
                            return (
                                StatusCode::NOT_FOUND,
                                Json(
                                    serde_json::json!({"error": "No Resonate resolve branch is configured for this callback route"}),
                                ),
                            );
                        }
                        let value = payload
                            .get("value")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null);
                        state
                            .resonate_gateway
                            .resolve_callback(workspace_id, flow_id, promise_id, state_name, value)
                            .await
                            .map(|state| serde_json::json!({"promiseId": promise_id, "state": state}))
                    }
                    _ => {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(
                                serde_json::json!({"error": "Unsupported Resonate callback action"}),
                            ),
                        );
                    }
                };
                return match result {
                    Ok(body) => (StatusCode::ACCEPTED, Json(body)),
                    Err(message) if message.contains("unavailable") => (
                        StatusCode::NOT_FOUND,
                        Json(serde_json::json!({"error": message})),
                    ),
                    Err(message) => (
                        StatusCode::CONFLICT,
                        Json(serde_json::json!({"error": message})),
                    ),
                };
            }
        }
    }

    // Trigger authentication precedes capacity reservation so illegal requests
    // never consume local or shared slots.
    let trace_id = Uuid::now_v7();
    let lease_seconds = state
        .hook_limits
        .timeout
        .as_secs()
        .saturating_add(15)
        .max(15);
    let _local_slot = if state.cluster.is_none() {
        let Some(slot) = state.hook_limits.try_acquire(flow_id) else {
            warn!(flow_id = %flow_id, "Hook rejected: flow at its concurrent execution limit");
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(serde_json::json!({"error": "Too many concurrent executions for this flow"})),
            );
        };
        Some(slot)
    } else {
        None
    };
    if let Some(cluster) = &state.cluster {
        match cluster
            .acquire_hook_slot(crate::cluster::HookSlotRequest {
                workspace_id,
                flow_id,
                trace_id,
                method: &method_str,
                path: &sub_path,
                node_id: &hook.node_id,
                max_concurrency: state.hook_limits.max_concurrency,
                lease_seconds,
            })
            .await
        {
            Ok(Some(true)) => {}
            Ok(Some(false)) => {
                warn!(flow_id = %flow_id, "Hook rejected: flow at its global concurrent execution limit");
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(
                        serde_json::json!({"error": "Too many concurrent executions for this flow"}),
                    ),
                );
            }
            Ok(None) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({"error": "Flow is not deployed"})),
                );
            }
            Err(error) => {
                error!(%error, %flow_id, "Could not reserve a global hook slot");
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({"error": "Hook capacity is unavailable"})),
                );
            }
        }
    }

    let response = async {
        // Build executable flow (vault refs resolved in the flow's workspace).
        let (mut exec_flow, id_map) = match canvas_to_flow(
            &snapshot,
            workspace_id,
            state.vault.as_ref(),
            &state.plugin_nodes(),
        )
        .await
        {
            Ok(result) => result,
            Err(error) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"error": format!("Failed to compile flow: {}", error.message)})),
                );
            }
        };

        let Some(&trigger_id) = id_map.get(&hook.node_id) else {
            error!(flow_id = %flow_id, node_id = %hook.node_id, "Trigger node not compiled");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "Deployed trigger not found"})),
            );
        };
        restrict_to_trigger(&mut exec_flow, trigger_id);

        let body_json: serde_json::Value = serde_json::from_str(&body).unwrap_or_else(|_| {
            if body.is_empty() {
                serde_json::json!(null)
            } else {
                serde_json::json!(body)
            }
        });
        let headers_json: serde_json::Map<String, serde_json::Value> = headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.to_string(), serde_json::Value::String(value.to_string())))
            })
            .collect();
        let query_json = serde_json::to_value(&query_params).unwrap_or(serde_json::json!({}));
        let trigger_payload = serde_json::json!({
            "method": method_str,
            "path": sub_path,
            "headers": headers_json,
            "query": query_json,
            "body": body_json,
        });
        let trigger_msg = FlowMessage::new(trigger_id, "trigger", trigger_payload, trace_id);
        let (tx, rx) = tokio::sync::oneshot::channel();
        state.webhook_responders.write().await.insert(trace_id, tx);
        tokio::spawn(run_hook_durable(
            Arc::clone(&state),
            HookDurableExecution {
                flow: exec_flow,
                trigger: trigger_msg,
                trace_id,
                workspace_id,
                flow_id,
                snapshot: snapshot.clone(),
                trigger_node_id: hook.node_id.clone(),
            },
        ));
        await_flow_response(flow_id, trace_id, rx, &state, lease_seconds).await
    }
    .await;

    if let Some(cluster) = &state.cluster {
        if let Err(error) = cluster.release_hook_slot(flow_id, trace_id).await {
            warn!(%error, %flow_id, "Could not release global hook slot; it will expire");
        }
    }
    response
}

struct HookDurableExecution {
    flow: Flow,
    trigger: FlowMessage,
    trace_id: Uuid,
    workspace_id: Uuid,
    flow_id: Uuid,
    snapshot: Flow,
    trigger_node_id: String,
}

async fn run_hook_durable(state: Arc<AppState>, execution: HookDurableExecution) {
    let HookDurableExecution {
        flow,
        trigger,
        trace_id,
        workspace_id,
        flow_id,
        snapshot,
        trigger_node_id,
    } = execution;
    let outcome = state
        .engine
        .execute_durable_and_wait(flow, Some(trigger), trace_id)
        .await;
    let Ok(ExecutionOutcome::Suspended(checkpoint)) = outcome else {
        return;
    };
    let job_id = Uuid::now_v7();
    let response = async {
        let next_poll_at = crate::flow_jobs::checkpoint_next_poll_at(&checkpoint)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let checkpoint =
            crate::flow_jobs::seal_checkpoint(&state, workspace_id, job_id, &checkpoint)
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let continuation = NewFlowContinuation {
            job_id,
            trace_id,
            workspace_id,
            flow_id,
            snapshot,
            trigger_node_id: Some(trigger_node_id),
            checkpoint,
            next_poll_at,
            integration_run_id: None,
        };
        state
            .storage
            .enqueue_flow_continuation(continuation)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        Ok::<_, StatusCode>(())
    }
    .await;
    let (status, body) = match response {
        Ok(()) => (
            StatusCode::ACCEPTED,
            serde_json::json!({
                "status": "waiting_external",
                "jobId": job_id,
                "traceId": trace_id,
            }),
        ),
        Err(status) => (
            status,
            serde_json::json!({"error": "Could not persist flow continuation"}),
        ),
    };
    if let Some(sender) = state.webhook_responders.write().await.remove(&trace_id) {
        let _ = sender.send(z8run_core::nodes::http_out::WebhookResponse {
            status: status.as_u16(),
            headers: HashMap::new(),
            body,
        });
    }
}

/// Shared logic: waits for the oneshot response from http-out node.
///
/// `trace_id` is the key under which the responder was registered in
/// `state.webhook_responders` (see `hook_handler`), so cleanup on
/// drop/timeout MUST remove with `trace_id` — removing by `flow_id`
/// would leak this responder and could evict an unrelated entry.
/// `flow_id` is retained purely for logging correlation.
async fn await_flow_response(
    flow_id: Uuid,
    trace_id: Uuid,
    mut rx: tokio::sync::oneshot::Receiver<z8run_core::nodes::http_out::WebhookResponse>,
    state: &Arc<AppState>,
    lease_seconds: u64,
) -> (StatusCode, Json<serde_json::Value>) {
    let timeout = state.hook_limits.timeout;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(2));
    heartbeat.tick().await;

    loop {
        tokio::select! {
            response = &mut rx => {
                match response {
                    Ok(response) => {
                        info!(flow_id = %flow_id, status = response.status, "Flow response sent");
                        let status = StatusCode::from_u16(response.status).unwrap_or(StatusCode::OK);
                        return (status, Json(response.body));
                    }
                    Err(_) => {
                        warn!(flow_id = %flow_id, "Response channel dropped");
                        state.webhook_responders.write().await.remove(&trace_id);
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({"error": "Flow completed without sending a response"})),
                        );
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                let cancelled = state.engine.cancel_execution(trace_id).await;
                warn!(flow_id = %flow_id, timeout_secs = timeout.as_secs(), cancelled,
                    "Hook timed out; execution cancelled");
                state.webhook_responders.write().await.remove(&trace_id);
                return (
                    StatusCode::GATEWAY_TIMEOUT,
                    Json(serde_json::json!({
                        "error": format!("Flow execution timed out ({}s)", timeout.as_secs())
                    })),
                );
            }
            _ = heartbeat.tick(), if state.cluster.is_some() => {
                if let Some(cluster) = &state.cluster {
                    match cluster.renew_hook_slot(flow_id, trace_id, lease_seconds).await {
                        Ok(false) => {}
                        Ok(true) => {
                            let cancelled = state.engine.cancel_execution(trace_id).await;
                            warn!(flow_id = %flow_id, cancelled, "Remote stop or lost hook lease cancelled execution");
                            state.webhook_responders.write().await.remove(&trace_id);
                            return (
                                StatusCode::CONFLICT,
                                Json(serde_json::json!({"error": "Flow execution was stopped"})),
                            );
                        }
                        Err(error) => {
                            warn!(%error, %flow_id, "Could not renew global hook slot");
                            state.engine.cancel_execution(trace_id).await;
                            state.webhook_responders.write().await.remove(&trace_id);
                            return (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(serde_json::json!({"error": "Hook capacity is unavailable"})),
                            );
                        }
                    }
                }
            }
        }
    }
}

/// GET /api/v1/flows/:id/export - Export a flow as a portable JSON document.
///
/// The exported JSON includes flow metadata and the full canvas state
/// (nodes, edges, viewport) but strips internal fields like user_id
/// so it can be imported by any user.
async fn export_flow(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let flow = state
        .storage
        .get_flow_in_workspace(ctx.workspace_id, id)
        .await
        .map_err(ApiError::from)?;

    let canvas_nodes = flow
        .metadata
        .positions
        .get("canvas_nodes")
        .cloned()
        .unwrap_or(serde_json::json!([]));
    let canvas_edges = flow
        .metadata
        .positions
        .get("canvas_edges")
        .cloned()
        .unwrap_or(serde_json::json!([]));
    let viewport = flow
        .metadata
        .positions
        .get("viewport")
        .cloned()
        .unwrap_or(serde_json::json!({"x": 0, "y": 0, "zoom": 1}));

    let export = serde_json::json!({
        "z8run_version": env!("CARGO_PKG_VERSION"),
        "export_format": 1,
        "flow": {
            "name": flow.name,
            "description": flow.description,
            "version": flow.version,
            "canvas_nodes": canvas_nodes,
            "canvas_edges": canvas_edges,
            "viewport": viewport,
        }
    });

    info!(flow_id = %id, "Flow exported");
    Ok(Json(export))
}

/// POST /api/v1/flows/import - Import a flow from an exported JSON document.
///
/// Creates a brand-new flow (new UUID) owned by the authenticated user,
/// populated with the canvas state from the export.
async fn import_flow(
    State(state): State<Arc<AppState>>,
    axum::Extension(ctx): axum::Extension<WorkspaceContext>,
    Json(payload): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, ApiError> {
    ctx.require_editor()?;
    // Validate export format
    let flow_data = payload
        .get("flow")
        .ok_or_else(|| ApiError::bad_request("Invalid export: missing 'flow' key"))?;

    let name = flow_data["name"]
        .as_str()
        .ok_or_else(|| ApiError::bad_request("Invalid export: missing flow name"))?;
    let description = flow_data["description"].as_str().unwrap_or("");
    let version = flow_data["version"].as_str().unwrap_or("0.1.0");

    // Validate node types - reject unknown nodes before creating the flow.
    //
    // This is the complete canonical set of node types the UI/engine support.
    // It MUST stay in sync with the frontend node registry
    // (`frontend/src/lib/nodeDefinitions.ts`) and the engine registration
    // (`crates/z8run-core/src/nodes/mod.rs`). Deriving this list from a shared
    // registry source is a future improvement.
    const VALID_NODE_TYPES: &[&str] = &[
        "aggregator",
        "ai-agent",
        "batch",
        "classifier",
        "conversation-memory",
        "crm",
        "cron-trigger",
        "csv",
        "database",
        "debug",
        "delay",
        "duckle",
        "embeddings",
        "filter",
        "function",
        "http-in",
        "http-out",
        "http-request",
        "human-handoff",
        "if-else",
        "image-gen",
        "json",
        "llm",
        "loop",
        "mapper",
        "mcp",
        "mqtt",
        "prompt-template",
        "sanitize",
        "structured-output",
        "stt",
        "summarizer",
        "switch",
        "text-splitter",
        "timer",
        "tts",
        "twilio",
        "vector-store",
        "webhook",
        "webhook-trigger",
        "whatsapp",
        "zen_decision",
    ];

    validate_canvas(flow_data)?;

    if let Some(canvas_nodes) = flow_data["canvas_nodes"].as_array() {
        let mut unknown_types: Vec<String> = Vec::new();

        for node in canvas_nodes {
            let node_type = node["data"]["type"].as_str().unwrap_or("unknown");
            // VALID_NODE_TYPES covers compile-time built-ins. WASM plugins and
            // optional native connector nodes are registered at startup, so
            // ask the engine before rejecting them as unsupported.
            if !VALID_NODE_TYPES.contains(&node_type)
                && !state.engine.has_node_type(node_type).await
            {
                unknown_types.push(node_type.to_string());
            }
        }

        if !unknown_types.is_empty() {
            // Deduplicate
            unknown_types.sort();
            unknown_types.dedup();
            // Report what is ACTUALLY available, plugins included. The old
            // message listed only the const, so an installed plugin looked
            // like it did not exist.
            let available = state.engine.registered_node_types().await;
            return Err(ApiError::bad_request(format!(
                "Flow contains unsupported node types: {}. Supported types: {}",
                unknown_types.join(", "),
                available.join(", "),
            )));
        }
    }

    // Create a new flow with a fresh ID
    let mut flow = Flow::new(name);
    flow.description = description.to_string();
    flow.version = version.to_string();

    // Restore canvas state into metadata
    if let Some(nodes) = flow_data.get("canvas_nodes") {
        flow.metadata
            .positions
            .insert("canvas_nodes".to_string(), nodes.clone());
    }
    if let Some(edges) = flow_data.get("canvas_edges") {
        flow.metadata
            .positions
            .insert("canvas_edges".to_string(), edges.clone());
    }
    if let Some(vp) = flow_data.get("viewport") {
        flow.metadata
            .positions
            .insert("viewport".to_string(), vp.clone());
    }

    // Count imported nodes/edges for the response
    let node_count = flow_data["canvas_nodes"]
        .as_array()
        .map(|a| a.len())
        .unwrap_or(0);
    let edge_count = flow_data["canvas_edges"]
        .as_array()
        .map(|a| a.len())
        .unwrap_or(0);

    // Save into the active workspace
    state
        .storage
        .save_flow_in_workspace(ctx.workspace_id, &flow, Some(ctx.user_id))
        .await
        .map_err(ApiError::from)?;

    info!(flow_id = %flow.id, name = %flow.name, nodes = node_count, edges = edge_count, "Flow imported");

    Ok(Json(serde_json::json!({
        "id": flow.id.to_string(),
        "name": flow.name,
        "description": flow.description,
        "nodes": node_count,
        "edges": edge_count,
        "status": "idle",
        "created_at": flow.created_at.to_rfc3339(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validate_canvas_accepts_wellformed_and_empty_payloads() {
        // Empty payload (no canvas fields) is fine.
        assert!(validate_canvas(&json!({})).is_ok());
        // Well-formed nodes + edges.
        let ok = json!({
            "canvas_nodes": [
                {"id": "n1", "data": {"type": "http-in"}},
                {"id": "n2", "data": {"nodeType": "http-out"}}
            ],
            "canvas_edges": [{"source": "n1", "target": "n2"}]
        });
        assert!(validate_canvas(&ok).is_ok());
    }

    #[test]
    fn validate_canvas_rejects_malformed_shapes() {
        // canvas_nodes must be an array.
        assert!(validate_canvas(&json!({"canvas_nodes": {}})).is_err());
        // node missing id.
        assert!(validate_canvas(&json!({"canvas_nodes": [{"data": {"type": "debug"}}]})).is_err());
        // node missing data.type / data.nodeType.
        assert!(validate_canvas(&json!({"canvas_nodes": [{"id": "n1", "data": {}}]})).is_err());
        // edge missing target.
        assert!(validate_canvas(&json!({
            "canvas_nodes": [{"id": "n1", "data": {"type": "debug"}}],
            "canvas_edges": [{"source": "n1"}]
        }))
        .is_err());
    }

    #[test]
    fn script_nodes_require_valid_configs_and_workspace_vault_refs() {
        let flow = |config| {
            json!({
                "canvas_nodes": [{
                    "id": "script-node",
                    "data": { "type": "script", "config": config }
                }]
            })
        };
        let config = json!({
            "language": "bash",
            "source": "printf '{}'",
            "parametersSchema": {
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": false
            },
            "parameters": {},
            "secretEnv": { "API_TOKEN": "vault:service-token" },
            "timeoutMs": 1000
        });
        assert!(validate_canvas(&flow(config.clone())).is_ok());

        let mut invalid = config.clone();
        invalid["secretEnv"]["API_TOKEN"] = json!("plain-secret");
        assert!(validate_canvas(&flow(invalid)).is_err());

        let mut invalid = config.clone();
        invalid["secretEnv"]["API_TOKEN"] = json!("vault:__integrations/connector/token");
        assert!(validate_canvas(&flow(invalid)).is_err());

        let mut invalid = config;
        invalid["source"] = json!("x".repeat(64 * 1024 + 1));
        assert!(validate_canvas(&flow(invalid)).is_err());
    }
    #[test]
    fn zen_decision_requires_valid_bounded_jdm_on_save() {
        const VALID_JDM: &str = r#"{
          "contentType": "application/vnd.gorules.decision",
          "nodes": [
            {"id":"4354dede-b4ed-4a57-9b80-45c1e33e2326","type":"inputNode","position":{"x":0,"y":0},"name":"request"},
            {"id":"27e18970-f565-43eb-859e-568c9f53b7a8","type":"outputNode","position":{"x":1,"y":0},"name":"response"}
          ],
          "edges": [{"id":"4c036317-bc39-4ad2-a825-adbfd4ca2df6","sourceId":"4354dede-b4ed-4a57-9b80-45c1e33e2326","type":"edge","targetId":"27e18970-f565-43eb-859e-568c9f53b7a8"}]
        }"#;
        let flow = |config| {
            json!({
                "canvas_nodes": [{
                    "id": "zen-node",
                    "data": { "type": "zen_decision", "config": config }
                }]
            })
        };

        assert!(validate_canvas(&flow(json!({"decision": VALID_JDM}))).is_ok());
        assert!(validate_canvas(&flow(json!({"decision": "{"}))).is_err());
        assert!(validate_canvas(&flow(json!({
            "decision": " ".repeat(256 * 1024 + 1)
        })))
        .is_err());
        assert!(validate_canvas(&flow(json!({
            "decision": VALID_JDM,
            "context": "{"
        })))
        .is_err());
    }
    #[test]
    fn duckle_nodes_require_vault_auth_and_safe_pipeline_paths() {
        let flow = |config| {
            json!({
                "canvas_nodes": [{
                    "id": "duckle-node",
                    "data": { "type": "duckle", "config": config }
                }]
            })
        };
        let config = json!({
            "serverUrl": "https://duckle.internal",
            "bearerToken": "vault:duckle-token",
            "file": "pipelines/orders_etl.json",
            "params": { "month": "{payload.month}" },
            "timeoutMs": 30_000
        });
        assert!(validate_canvas(&flow(config.clone())).is_ok());

        let mut invalid = config.clone();
        invalid["bearerToken"] = json!("plain-token");
        assert!(validate_canvas(&flow(invalid)).is_err());
        let mut invalid = config.clone();
        invalid["bearerToken"] = json!("vault:__integrations/connector/token");
        assert!(validate_canvas(&flow(invalid)).is_err());
        let mut invalid = config.clone();
        invalid["file"] = json!("pipelines/../secrets.json");
        assert!(validate_canvas(&flow(invalid)).is_err());
        let mut invalid = config;
        invalid["params"] = json!([]);
        assert!(validate_canvas(&flow(invalid)).is_err());
    }

    #[test]
    fn mcp_bearer_token_must_use_a_vault_reference() {
        let flow = |token: &str| {
            json!({
                "canvas_nodes": [{
                    "id": "mcp-node",
                    "data": {
                        "type": "mcp",
                        "config": { "bearerToken": token }
                    }
                }]
            })
        };

        assert!(validate_canvas(&flow("plaintext-secret")).is_err());
        assert!(validate_canvas(&flow("vault:mcp-token")).is_ok());
        assert!(validate_canvas(&flow("")).is_ok());
    }

    #[test]
    fn resonate_resolve_requires_vault_backed_replay_protected_trigger() {
        let flow = |auth_type: &str, token: &str| {
            json!({
                "canvas_nodes": [
                    {
                        "id": "callback",
                        "data": {
                            "type": "webhook-trigger",
                            "config": {"authType": auth_type, "authToken": token}
                        }
                    },
                    {
                        "id": "resolve",
                        "data": {
                            "type": "resonate",
                            "config": {"action": "resolve", "promiseId": "approval"}
                        }
                    }
                ],
                "canvas_edges": [{"source": "callback", "target": "resolve"}]
            })
        };

        assert!(validate_canvas(&flow("hmac-sha256-replay", "vault:callback-secret")).is_ok());
        assert!(validate_canvas(&flow("hmac", "vault:callback-secret")).is_err());
        assert!(validate_canvas(&flow("hmac-sha256-replay", "plaintext-secret")).is_err());
        assert!(validate_canvas(&flow("hmac-sha256-replay", "vault:")).is_err());
        assert!(validate_canvas(&flow("hmac-sha256-replay", "vault:__integrations/key")).is_err());
    }

    #[test]
    fn resonate_callback_requires_resolve_node_on_matched_trigger_branch() {
        let mut flow = Flow::new("callback");
        flow.metadata.positions.insert(
            "canvas_nodes".into(),
            json!([
                {"id": "callback", "data": {"type": "webhook-trigger"}},
                {"id": "resolve", "data": {"type": "resonate", "config": {"action": "resolve"}}},
                {"id": "other", "data": {"type": "webhook-trigger"}}
            ]),
        );
        flow.metadata.positions.insert(
            "canvas_edges".into(),
            json!([{"source": "callback", "target": "resolve"}]),
        );

        assert!(has_resonate_resolve_downstream(&flow, "callback"));
        assert!(!has_resonate_resolve_downstream(&flow, "other"));
        assert!(!has_resonate_resolve_downstream(&flow, "missing"));
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        h
    }

    /// A-01: only the matched trigger's branch survives; edges from other
    /// roots into shared nodes are dropped, so those branches cannot fire.
    #[test]
    fn restrict_to_trigger_keeps_only_the_triggered_branch() {
        let mut flow = Flow::new("f");
        let node = |name: &str| Node::new(name, "debug");
        let (a, b, shared, a_only, b_only) =
            (node("A"), node("B"), node("S"), node("A1"), node("B1"));
        let ids = (a.id, b.id, shared.id, a_only.id, b_only.id);
        for n in [a, b, shared, a_only, b_only] {
            flow.nodes.push(n);
        }
        flow.edges.push(Edge::new(ids.0, "output", ids.2, "input")); // A -> S
        flow.edges.push(Edge::new(ids.1, "output", ids.2, "input")); // B -> S
        flow.edges.push(Edge::new(ids.0, "output", ids.3, "input")); // A -> A1
        flow.edges.push(Edge::new(ids.1, "output", ids.4, "input")); // B -> B1

        restrict_to_trigger(&mut flow, ids.0);

        let mut kept: Vec<Uuid> = flow.nodes.iter().map(|n| n.id).collect();
        kept.sort();
        let mut expected = vec![ids.0, ids.2, ids.3];
        expected.sort();
        assert_eq!(kept, expected, "only A and its downstream nodes remain");
        assert_eq!(flow.edges.len(), 2, "B -> S and B -> B1 are dropped");
        assert!(flow.edges.iter().all(|e| e.from_node == ids.0));
    }

    #[test]
    fn verify_hook_auth_bearer_and_basic() {
        use base64::Engine;
        assert_eq!(verify_hook_auth("none", "", &HeaderMap::new(), ""), Ok(()));

        let ok = headers(&[("authorization", "Bearer s3cret")]);
        assert_eq!(verify_hook_auth("bearer", "s3cret", &ok, ""), Ok(()));
        for bad in [
            headers(&[("authorization", "Bearer nope")]),
            headers(&[("authorization", "Bearer s3cre")]),
            HeaderMap::new(),
        ] {
            assert!(matches!(
                verify_hook_auth("bearer", "s3cret", &bad, ""),
                Err(HookAuthError::Unauthorized(_))
            ));
        }

        let creds = base64::engine::general_purpose::STANDARD.encode("user:pass");
        let basic = headers(&[("authorization", &format!("Basic {creds}"))]);
        assert_eq!(verify_hook_auth("basic", "user:pass", &basic, ""), Ok(()));
        assert!(verify_hook_auth("basic", "user:other", &basic, "").is_err());
    }

    #[test]
    fn verify_hook_auth_hmac() {
        use hmac::{Hmac, Mac};
        let body = r#"{"event":"push"}"#;
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(b"key").unwrap();
        mac.update(body.as_bytes());
        let sig = hex::encode(mac.finalize().into_bytes());

        let good = headers(&[("x-hub-signature-256", &format!("sha256={sig}"))]);
        assert_eq!(verify_hook_auth("hmac", "key", &good, body), Ok(()));
        // Same signature over a tampered body must fail.
        assert!(verify_hook_auth("hmac", "key", &good, r#"{"event":"x"}"#).is_err());
    }

    /// A-01: misconfiguration never lets a request through.
    #[test]
    fn verify_hook_auth_fails_closed() {
        let any = headers(&[("authorization", "Bearer x")]);
        assert!(matches!(
            verify_hook_auth("magic", "secret", &any, ""),
            Err(HookAuthError::Misconfigured(_))
        ));
        assert!(matches!(
            verify_hook_auth("bearer", "", &any, ""),
            Err(HookAuthError::Misconfigured(_))
        ));
    }

    #[test]
    fn ct_eq_compares_exactly() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"abcd"));
        assert!(ct_eq(b"", b""));
    }
    #[tokio::test]
    async fn plugin_vault_access_requires_declared_credentials() {
        use z8run_storage::credential_vault::SqliteCredentialVault;

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE credentials (workspace_id TEXT NOT NULL, user_id TEXT, key TEXT NOT NULL, encrypted_value BLOB NOT NULL, nonce BLOB NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, PRIMARY KEY (workspace_id, key))",
        )
        .execute(&pool)
        .await
        .unwrap();
        let vault = SqliteCredentialVault::new(pool, "plugin-config-test");
        let workspace_id = Uuid::now_v7();
        vault
            .store_in_workspace(workspace_id, "k", "secret-value", None)
            .await
            .unwrap();
        let manifest = z8run_runtime::PluginManifest::from_toml(
            r#"name = "plugin-node"
version = "0.1.0"
description = "test"
author = "test"
category = "network"
inputs = []
outputs = []
wasm_file = "plugin.wasm"

[capabilities]
http_hosts = ["api.example.com"]

[[credentials]]
name = "api"
hosts = ["api.example.com"]
header = "Authorization"
"#,
        )
        .unwrap();

        let compile = |node_type: &str, config: serde_json::Value| {
            let mut flow = Flow::new("plugin credentials");
            flow.metadata.positions.insert(
                "canvas_nodes".to_string(),
                json!([{ "id": "n1", "data": { "type": node_type, "config": config } }]),
            );
            flow
        };

        let error = canvas_to_flow(
            &compile("plugin-node", json!({ "token": "vault:k" })),
            workspace_id,
            &vault,
            std::slice::from_ref(&manifest),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.message,
            "Plugin nodes may use vault secrets only through declared credentials"
        );

        let error = canvas_to_flow(
            &compile(
                "plugin-node",
                json!({ "credentials": { "other": "vault:k" } }),
            ),
            workspace_id,
            &vault,
            std::slice::from_ref(&manifest),
        )
        .await
        .unwrap_err();
        assert_eq!(error.message, "Unknown plugin credential 'other'");

        let (flow, _) = canvas_to_flow(
            &compile(
                "plugin-node",
                json!({ "credentials": { "api": "vault:k" } }),
            ),
            workspace_id,
            &vault,
            std::slice::from_ref(&manifest),
        )
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
        assert_eq!(
            flow.nodes[0].config,
            json!({ "__credentials": { "api": "secret-value" } })
        );
        assert!(flow.nodes[0].config.get("credentials").is_none());

        let (flow, _) = canvas_to_flow(
            &compile("function", json!({ "token": "vault:k" })),
            workspace_id,
            &vault,
            std::slice::from_ref(&manifest),
        )
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
        assert_eq!(flow.nodes[0].config, json!({ "token": "secret-value" }));
    }

    #[tokio::test]
    async fn flyte_nodes_receive_trusted_context_and_reject_reserved_secrets() {
        use z8run_storage::credential_vault::SqliteCredentialVault;

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let vault = SqliteCredentialVault::new(pool, "flyte-config-test");
        let workspace_id = Uuid::now_v7();
        let config = || {
            json!({
                "serverUrl": "https://flyte.example.test",
                "bearerToken": "vault:flyte-token",
                "org": "acme",
                "project": "analytics",
                "domain": "development",
                "taskName": "summarize",
                "taskVersion": "v3",
                "inputs": {"count": 3},
                "pollSeconds": 5,
                "maxWaitHours": 24
            })
        };
        let compile = |config| {
            let mut flow = Flow::new("flyte canvas config");
            flow.metadata.positions.insert(
                "canvas_nodes".into(),
                json!([{
                    "id": "flyte-node",
                    "data": {"type": "flyte2", "config": config}
                }]),
            );
            flow
        };

        let stored = compile(config());
        let expected_flow_id = stored.id;
        let expected_node_id = Uuid::new_v5(&stored.id, b"flyte-node");
        let (flow, _) = canvas_to_flow(&stored, workspace_id, &vault, &[])
            .await
            .unwrap_or_else(|error| panic!("{}", error.message));
        assert_eq!(
            flow.nodes[0].config["__z8_workspace"],
            workspace_id.to_string()
        );
        assert_eq!(
            flow.nodes[0].config["__z8_flow"],
            expected_flow_id.to_string()
        );
        assert_eq!(
            flow.nodes[0].config["__z8_node"],
            expected_node_id.to_string()
        );
        assert_eq!(flow.nodes[0].config["bearerToken"], "vault:flyte-token");

        let mut reserved = config();
        reserved["bearerToken"] = json!("vault:__integrations/duck-leak");
        let error = canvas_to_flow(&compile(reserved), workspace_id, &vault, &[])
            .await
            .unwrap_err();
        assert_eq!(
            error.message,
            "Flyte 2 bearerToken must be a non-reserved workspace vault reference"
        );
    }
    struct SuspendTestFactory;
    struct SuspendTestExecutor;

    #[async_trait::async_trait]
    impl z8run_core::engine::NodeExecutor for SuspendTestExecutor {
        async fn process(
            &self,
            _message: FlowMessage,
        ) -> z8run_core::error::Z8Result<Vec<FlowMessage>> {
            Ok(Vec::new())
        }

        async fn process_with_control(
            &self,
            message: FlowMessage,
        ) -> z8run_core::error::Z8Result<z8run_core::engine::NodeProcessResult> {
            let now = chrono::Utc::now();
            Ok(z8run_core::engine::NodeProcessResult::Suspend {
                token: json!({
                    "run_id": "flyte-test-run",
                    "poll_seconds": 5,
                    "max_wait_at": (now + chrono::Duration::hours(1)).to_rfc3339(),
                    "next_poll_at": (now + chrono::Duration::seconds(5)).to_rfc3339(),
                }),
                input: message,
            })
        }

        async fn configure(
            &mut self,
            _config: serde_json::Value,
        ) -> z8run_core::error::Z8Result<()> {
            Ok(())
        }

        async fn validate(&self) -> z8run_core::error::Z8Result<()> {
            Ok(())
        }

        fn node_type(&self) -> &str {
            "test-suspend"
        }
    }

    #[async_trait::async_trait]
    impl z8run_core::engine::NodeExecutorFactory for SuspendTestFactory {
        async fn create(
            &self,
            _config: serde_json::Value,
        ) -> z8run_core::error::Z8Result<Box<dyn z8run_core::engine::NodeExecutor>> {
            Ok(Box::new(SuspendTestExecutor))
        }

        fn node_type(&self) -> &str {
            "test-suspend"
        }
    }

    #[tokio::test]
    async fn hook_returns_accepted_only_after_encrypted_continuation_persists() {
        use z8run_storage::credential_vault::SqliteCredentialVault;
        use z8run_storage::repository::{
            personal_workspace_id, FlowRepository, UserRecord, UserRepository,
        };
        use z8run_storage::sqlite::SqliteStorage;

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let storage = Arc::new(SqliteStorage::from_pool(pool.clone()));
        storage.migrate().await.unwrap();
        let vault = Arc::new(SqliteCredentialVault::new(pool, "hook-checkpoint-test-key"));
        let user_id = Uuid::now_v7();
        storage
            .create_user(&UserRecord {
                id: user_id,
                email: format!("{user_id}@example.test"),
                username: format!("user-{}", user_id.simple()),
                password_hash: "unused".into(),
                roles: vec!["user".into()],
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            })
            .await
            .unwrap();
        let workspace_id = personal_workspace_id(user_id);
        let mut flow = Flow::new("durable hook continuation");
        let node = Node::new("Wait for Flyte", "test-suspend").with_input("hook", PortType::Any);
        let node_id = node.id;
        flow.add_node(node);
        storage
            .save_flow_in_workspace(workspace_id, &flow, Some(user_id))
            .await
            .unwrap();

        let state = AppState::new(
            storage.clone(),
            storage.clone(),
            storage.clone(),
            storage.clone(),
            vault,
            crate::state::AppStateConfig {
                jwt_secret: "hook-checkpoint-test-jwt-key".into(),
                port: 0,
                cluster: None,
            },
        );
        state
            .engine
            .register_node_type(Arc::new(SuspendTestFactory))
            .await;
        let state = Arc::new(state);
        let trace_id = Uuid::now_v7();
        let job_id_response = {
            let (tx, rx) = tokio::sync::oneshot::channel();
            state.webhook_responders.write().await.insert(trace_id, tx);
            run_hook_durable(
                Arc::clone(&state),
                HookDurableExecution {
                    flow: flow.clone(),
                    trigger: FlowMessage::new(node_id, "hook", json!({}), trace_id),
                    trace_id,
                    workspace_id,
                    flow_id: flow.id,
                    snapshot: flow,
                    trigger_node_id: node_id.to_string(),
                },
            )
            .await;
            let response = rx.await.unwrap();
            assert_eq!(response.status, StatusCode::ACCEPTED.as_u16());
            assert_eq!(response.body["status"], "waiting_external");
            response.body["jobId"].as_str().unwrap().to_string()
        };
        let (status, ciphertext, nonce): (String, Option<Vec<u8>>, Option<Vec<u8>>) =
            sqlx::query_as(
                "SELECT status, checkpoint_ciphertext, checkpoint_nonce FROM flow_jobs WHERE job_id = ?1",
            )
            .bind(job_id_response)
            .fetch_one(storage.pool())
            .await
            .unwrap();
        assert_eq!(status, "waiting_external");
        assert!(ciphertext.is_some_and(|bytes| !bytes.is_empty()));
        assert!(nonce.is_some_and(|bytes| !bytes.is_empty()));
    }
}
