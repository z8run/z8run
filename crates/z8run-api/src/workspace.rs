//! Workspace authorization: live-membership middleware and the workspace
//! management routes.
//!
//! The JWT only selects a workspace (`Claims::workspace_id`); every request
//! that touches workspace data re-reads the caller's membership, so removing a
//! member takes effect immediately. Global `Claims::roles` and request-body
//! ids never authorize anything here.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, Request};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use std::sync::Arc;
use uuid::Uuid;
use z8run_storage::repository::WorkspaceRole;

use crate::auth::Claims;
use crate::error::ApiError;
use crate::state::AppState;

/// The caller's live membership in the active workspace.
#[derive(Debug, Clone, Copy)]
pub struct WorkspaceContext {
    pub user_id: Uuid,
    pub workspace_id: Uuid,
    pub role: WorkspaceRole,
}

impl WorkspaceContext {
    /// Mutations of flows and vault access need `editor` or `owner`.
    pub fn require_editor(&self) -> Result<(), ApiError> {
        match self.role {
            WorkspaceRole::Owner | WorkspaceRole::Editor => Ok(()),
            WorkspaceRole::Viewer => Err(ApiError::forbidden("Editor or owner role required")),
        }
    }
}

/// Resolves the caller's current role in the token's workspace and inserts a
/// [`WorkspaceContext`]. Must run after `jwt_middleware`. A revoked member
/// gets 403 even though the token itself is still valid.
pub async fn workspace_middleware(
    State(state): State<Arc<AppState>>,
    mut req: Request<Body>,
    next: Next,
) -> Result<Response, ApiError> {
    let claims = req
        .extensions()
        .get::<Claims>()
        .cloned()
        .ok_or_else(|| ApiError::unauthorized("Missing authentication"))?;
    let role = state
        .workspaces
        .get_workspace_role(claims.workspace_id, claims.sub)
        .await?
        .ok_or_else(|| ApiError::forbidden("Not a member of the active workspace"))?;
    if let Some(header) = req.headers().get("x-z8-workspace") {
        let requested_workspace = header
            .to_str()
            .ok()
            .and_then(|value| Uuid::parse_str(value).ok())
            .ok_or_else(|| ApiError::bad_request("Invalid X-Z8-Workspace header"))?;
        if requested_workspace != claims.workspace_id {
            let mut response =
                ApiError::conflict("Active workspace changed in another tab; reload")
                    .into_response();
            response
                .headers_mut()
                .insert("x-z8-workspace-mismatch", HeaderValue::from_static("1"));
            return Ok(response);
        }
    }
    req.extensions_mut().insert(WorkspaceContext {
        user_id: claims.sub,
        workspace_id: claims.workspace_id,
        role,
    });
    Ok(next.run(req).await)
}

/// Workspace management routes. They only need a valid user session, not
/// membership in the active workspace; each handler checks the membership of
/// the workspace named in the path.
pub fn workspace_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/workspaces", get(list_workspaces).post(create_workspace))
        .route("/workspaces/{id}/members", post(add_member))
        .route("/workspaces/{id}/members/{user_id}", delete(remove_member))
}

/// GET /api/v1/workspaces
async fn list_workspaces(
    State(state): State<Arc<AppState>>,
    axum::Extension(claims): axum::Extension<Claims>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let workspaces = state
        .workspaces
        .list_workspaces_for_user(claims.sub)
        .await?;
    Ok(Json(serde_json::json!({ "workspaces": workspaces })))
}

#[derive(Debug, Deserialize)]
struct CreateWorkspaceRequest {
    name: String,
}

/// POST /api/v1/workspaces
async fn create_workspace(
    State(state): State<Arc<AppState>>,
    axum::Extension(claims): axum::Extension<Claims>,
    Json(payload): Json<CreateWorkspaceRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let name = payload.name.trim();
    if name.is_empty() || name.chars().count() > 100 {
        return Err(ApiError::bad_request(
            "Workspace name must be 1-100 characters",
        ));
    }
    let workspace = state.workspaces.create_workspace(claims.sub, name).await?;
    Ok(Json(serde_json::json!({
        "id": workspace.id,
        "name": workspace.name,
        "role": WorkspaceRole::Owner,
    })))
}

/// Member administration is owner-only. A non-member gets 404, like a
/// workspace that doesn't exist; a non-owner member gets 403.
async fn require_owner(
    state: &AppState,
    workspace_id: Uuid,
    user_id: Uuid,
) -> Result<(), ApiError> {
    match state
        .workspaces
        .get_workspace_role(workspace_id, user_id)
        .await?
    {
        Some(WorkspaceRole::Owner) => Ok(()),
        Some(_) => Err(ApiError::forbidden("Owner role required")),
        None => Err(ApiError::not_found("Workspace not found")),
    }
}

#[derive(Debug, Deserialize)]
struct AddMemberRequest {
    email: String,
    role: WorkspaceRole,
}

/// POST /api/v1/workspaces/{id}/members
///
/// Adds an existing z8run user by email as `editor` or `viewer`.
async fn add_member(
    State(state): State<Arc<AppState>>,
    axum::Extension(claims): axum::Extension<Claims>,
    Path(workspace_id): Path<Uuid>,
    Json(payload): Json<AddMemberRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_owner(&state, workspace_id, claims.sub).await?;
    if payload.role == WorkspaceRole::Owner {
        return Err(ApiError::bad_request("Role must be 'editor' or 'viewer'"));
    }
    let user = state
        .user_storage
        .get_user_by_email(payload.email.trim())
        .await
        .map_err(|error| match error {
            z8run_storage::StorageError::UserNotFound(_) => ApiError::not_found("User not found"),
            error => error.into(),
        })?;
    state
        .workspaces
        .add_workspace_member(workspace_id, user.id, payload.role)
        .await?;
    Ok(Json(serde_json::json!({
        "workspace_id": workspace_id,
        "user_id": user.id,
        "role": payload.role,
    })))
}

/// DELETE /api/v1/workspaces/{id}/members/{user_id}
async fn remove_member(
    State(state): State<Arc<AppState>>,
    axum::Extension(claims): axum::Extension<Claims>,
    Path((workspace_id, user_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_owner(&state, workspace_id, claims.sub).await?;
    state
        .workspaces
        .remove_workspace_member(workspace_id, user_id)
        .await?;
    Ok(Json(serde_json::json!({ "removed": user_id })))
}
