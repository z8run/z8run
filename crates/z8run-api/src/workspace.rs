//! Workspace authorization: live-membership middleware and the workspace
//! management routes.
//!
//! The JWT only selects a workspace (`Claims::workspace_id`); every request
//! that touches workspace data re-reads the caller's membership, so removing a
//! member takes effect immediately. Global `Claims::roles` and request-body
//! ids never authorize anything here.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::http::{HeaderValue, Request};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use std::sync::Arc;
use uuid::Uuid;
use z8run_storage::repository::{InviteAcceptOutcome, NewInvite, WorkspaceInvite, WorkspaceRole};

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
        .route(
            "/workspaces/{id}/members",
            get(list_members).post(add_member),
        )
        .route("/workspaces/{id}/members/{user_id}", delete(remove_member))
        .route(
            "/workspaces/{id}/invites",
            get(list_invites).post(create_invite),
        )
        .route(
            "/workspaces/{id}/invites/{invite_id}",
            delete(revoke_invite),
        )
        .route("/invites/{token}", get(invite_preview))
        .route("/invites/{token}/accept", post(accept_invite))
        .route(
            "/workspaces/{id}/group-mappings",
            get(list_group_mappings).post(create_group_mapping),
        )
        .route(
            "/workspaces/{id}/group-mappings/{mapping_id}",
            delete(delete_group_mapping),
        )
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

/// GET /api/v1/workspaces/{id}/group-mappings
async fn list_group_mappings(
    State(state): State<Arc<AppState>>,
    axum::Extension(claims): axum::Extension<Claims>,
    Path(workspace_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_owner(&state, workspace_id, claims.sub).await?;
    let mappings: Vec<_> = state
        .workspaces
        .list_group_mappings(workspace_id)
        .await?
        .into_iter()
        .map(|m| {
            serde_json::json!({
                "id": m.id, "oidc_group": m.oidc_group, "role": m.role, "created_at": m.created_at,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({ "mappings": mappings })))
}

#[derive(Debug, Deserialize)]
struct CreateGroupMappingRequest {
    oidc_group: String,
    role: WorkspaceRole,
}

/// POST /api/v1/workspaces/{id}/group-mappings
///
/// Maps an OIDC group to `editor` or `viewer`; ownership is never granted
/// by a group.
async fn create_group_mapping(
    State(state): State<Arc<AppState>>,
    axum::Extension(claims): axum::Extension<Claims>,
    Path(workspace_id): Path<Uuid>,
    Json(payload): Json<CreateGroupMappingRequest>,
) -> Result<(axum::http::StatusCode, Json<serde_json::Value>), ApiError> {
    require_owner(&state, workspace_id, claims.sub).await?;
    if payload.role == WorkspaceRole::Owner {
        return Err(ApiError::bad_request("Role must be 'editor' or 'viewer'"));
    }
    let group = payload.oidc_group.trim();
    if group.is_empty() || group.chars().count() > 256 {
        return Err(ApiError::bad_request("OIDC group must be 1-256 characters"));
    }
    let mapping = state
        .workspaces
        .create_group_mapping(workspace_id, group, payload.role, Some(claims.sub))
        .await?;
    state
        .workspaces
        .reconcile_workspace_group_memberships(workspace_id)
        .await?;
    Ok((
        axum::http::StatusCode::CREATED,
        Json(serde_json::json!({
            "id": mapping.id,
            "oidc_group": mapping.oidc_group,
            "role": mapping.role,
            "created_at": mapping.created_at,
        })),
    ))
}

/// DELETE /api/v1/workspaces/{id}/group-mappings/{mapping_id}
async fn delete_group_mapping(
    State(state): State<Arc<AppState>>,
    axum::Extension(claims): axum::Extension<Claims>,
    Path((workspace_id, mapping_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_owner(&state, workspace_id, claims.sub).await?;
    state
        .workspaces
        .delete_group_mapping(workspace_id, mapping_id)
        .await?;
    state
        .workspaces
        .reconcile_workspace_group_memberships(workspace_id)
        .await?;
    Ok(Json(serde_json::json!({ "removed": mapping_id })))
}

const INVITE_PREFIX: &str = "z8inv_";
const INVALID_INVITE: &str = "Invite is invalid or expired";

/// True for `z8inv_` + 43 base64url characters (a 32-byte token).
pub(crate) fn is_invite_token(token: &str) -> bool {
    token.strip_prefix(INVITE_PREFIX).is_some_and(|rest| {
        rest.len() == 43
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

fn invite_token_hash(token: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn invite_status(invite: &WorkspaceInvite, now: chrono::DateTime<chrono::Utc>) -> &'static str {
    if invite.revoked_at.is_some() {
        "revoked"
    } else if invite.expires_at <= now {
        "expired"
    } else if invite.max_uses.is_some_and(|max| invite.uses_count >= max) {
        "exhausted"
    } else {
        "active"
    }
}

fn invite_json(invite: &WorkspaceInvite) -> serde_json::Value {
    serde_json::json!({
        "id": invite.id,
        "role": invite.role,
        "invited_email": invite.invited_email,
        "max_uses": invite.max_uses,
        "uses_count": invite.uses_count,
        "expires_at": invite.expires_at,
        "created_at": invite.created_at,
        "status": invite_status(invite, chrono::Utc::now()),
    })
}

/// GET /api/v1/workspaces/{id}/members (any member)
async fn list_members(
    State(state): State<Arc<AppState>>,
    axum::Extension(claims): axum::Extension<Claims>,
    Path(workspace_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state
        .workspaces
        .get_workspace_role(workspace_id, claims.sub)
        .await?
        .ok_or_else(|| ApiError::not_found("Workspace not found"))?;
    let members = state
        .workspaces
        .list_workspace_members(workspace_id)
        .await?;
    Ok(Json(serde_json::json!({ "members": members })))
}

/// Distinguishes an absent field (`None`) from an explicit `null` (`Some(None)`).
fn present_or_null<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Debug, Deserialize)]
struct CreateInviteRequest {
    role: WorkspaceRole,
    email: Option<String>,
    expires_in_hours: Option<i64>,
    #[serde(default, deserialize_with = "present_or_null")]
    max_uses: Option<Option<i64>>,
}

/// POST /api/v1/workspaces/{id}/invites (owner)
///
/// The token is returned once; only its SHA-256 is stored.
async fn create_invite(
    State(state): State<Arc<AppState>>,
    axum::Extension(claims): axum::Extension<Claims>,
    Path(workspace_id): Path<Uuid>,
    Json(payload): Json<CreateInviteRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    use base64::Engine;
    use rand::RngCore;

    require_owner(&state, workspace_id, claims.sub).await?;
    if payload.role == WorkspaceRole::Owner {
        return Err(ApiError::bad_request("Role must be 'editor' or 'viewer'"));
    }
    let email = match payload.email.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(e) if e.len() <= 254 && e.contains('@') => Some(e.to_owned()),
        Some(_) => return Err(ApiError::bad_request("Invalid email address")),
    };
    let hours = payload.expires_in_hours.unwrap_or(168);
    if !(1..=720).contains(&hours) {
        return Err(ApiError::bad_request(
            "expires_in_hours must be between 1 and 720",
        ));
    }
    let max_uses = match payload.max_uses {
        None => Some(1),
        Some(None) if email.is_none() => None,
        Some(None) => {
            return Err(ApiError::bad_request(
                "Unlimited uses are only allowed for invites without an email",
            ))
        }
        Some(Some(n)) if (1..=1000).contains(&n) => Some(n),
        Some(Some(_)) => return Err(ApiError::bad_request("max_uses must be between 1 and 1000")),
    };

    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let token = format!(
        "{INVITE_PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    );
    let invite = state
        .workspaces
        .create_workspace_invite(NewInvite {
            id: Uuid::now_v7(),
            workspace_id,
            token_hash: invite_token_hash(&token),
            invited_email: email,
            role: payload.role,
            created_by: claims.sub,
            max_uses,
            expires_at: chrono::Utc::now() + chrono::Duration::hours(hours),
        })
        .await?;
    let base = std::env::var("Z8_PUBLIC_BASE_URL").unwrap_or_default();
    let url = format!("{}/invite/{token}", base.trim_end_matches('/'));
    let mut body = invite_json(&invite);
    body["token"] = token.into();
    body["url"] = url.into();
    Ok((StatusCode::CREATED, Json(body)))
}

/// GET /api/v1/workspaces/{id}/invites (owner)
async fn list_invites(
    State(state): State<Arc<AppState>>,
    axum::Extension(claims): axum::Extension<Claims>,
    Path(workspace_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_owner(&state, workspace_id, claims.sub).await?;
    let invites: Vec<_> = state
        .workspaces
        .list_workspace_invites(workspace_id)
        .await?
        .iter()
        .map(invite_json)
        .collect();
    Ok(Json(serde_json::json!({ "invites": invites })))
}

/// DELETE /api/v1/workspaces/{id}/invites/{invite_id} (owner)
async fn revoke_invite(
    State(state): State<Arc<AppState>>,
    axum::Extension(claims): axum::Extension<Claims>,
    Path((workspace_id, invite_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_owner(&state, workspace_id, claims.sub).await?;
    if !state
        .workspaces
        .revoke_workspace_invite(workspace_id, invite_id, chrono::Utc::now())
        .await?
    {
        return Err(ApiError::not_found("Invite not found"));
    }
    Ok(Json(serde_json::json!({ "revoked": invite_id })))
}

/// GET /api/v1/invites/{token}
async fn invite_preview(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !is_invite_token(&token) {
        return Err(ApiError::not_found(INVALID_INVITE));
    }
    let preview = state
        .workspaces
        .get_invite_preview(&invite_token_hash(&token), chrono::Utc::now())
        .await?
        .ok_or_else(|| ApiError::not_found(INVALID_INVITE))?;
    Ok(Json(serde_json::json!(preview)))
}

/// POST /api/v1/invites/{token}/accept
async fn accept_invite(
    State(state): State<Arc<AppState>>,
    axum::Extension(claims): axum::Extension<Claims>,
    Path(token): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !is_invite_token(&token) {
        return Err(ApiError::not_found(INVALID_INVITE));
    }
    let user = state.user_storage.get_user_by_id(claims.sub).await?;
    match state
        .workspaces
        .accept_workspace_invite(
            &invite_token_hash(&token),
            user.id,
            &user.email,
            chrono::Utc::now(),
        )
        .await?
    {
        InviteAcceptOutcome::Accepted { workspace_id, role } => Ok(Json(
            serde_json::json!({ "workspace_id": workspace_id, "role": role }),
        )),
        InviteAcceptOutcome::Invalid => Err(ApiError::not_found(INVALID_INVITE)),
        InviteAcceptOutcome::EmailMismatch => Err(ApiError::forbidden(
            "This invite is for a different email address",
        )),
        InviteAcceptOutcome::AlreadyMember => Err(ApiError::conflict(
            "You are already a member of this workspace",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::is_invite_token;

    #[test]
    fn invite_token_shape() {
        let ok = format!("z8inv_{}", "a".repeat(43));
        assert!(is_invite_token(&ok));
        assert!(!is_invite_token(&format!("z8inv_{}", "a".repeat(42))));
        assert!(!is_invite_token(&format!("z8inv_{}/", "a".repeat(42))));
        assert!(!is_invite_token("../x"));
    }
}
