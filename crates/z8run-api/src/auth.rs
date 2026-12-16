//! JWT authentication and security middlewares.

use argon2::password_hash::SaltString;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::header::{COOKIE, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, Method, Request};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use jsonwebtoken::{decode, encode, DecodingKey, EncodingKey, Header, Validation};
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use uuid::Uuid;
use z8run_storage::repository::{personal_workspace_id, UserRecord, WorkspaceRole};

use crate::error::ApiError;
use crate::state::AppState;

/// JWT token claims.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Claims {
    /// User ID.
    pub sub: Uuid,
    /// User name.
    pub name: String,
    /// User email.
    pub email: String,
    /// Global user roles. Informational only: workspace access is decided by
    /// live workspace membership, never by this field.
    pub roles: Vec<String>,
    /// Workspace this session is bound to. Signed, but only a selector: the
    /// workspace middleware re-checks live membership on every request.
    /// Tokens without it fail to decode, so pre-workspace sessions are 401.
    pub workspace_id: Uuid,
    /// Expiration timestamp (epoch seconds).
    pub exp: i64,
    /// Issued at timestamp.
    pub iat: i64,
}

impl Claims {
    /// Creates claims for a user bound to a workspace.
    pub fn new(
        user_id: Uuid,
        name: String,
        email: String,
        roles: Vec<String>,
        workspace_id: Uuid,
        ttl_hours: i64,
    ) -> Self {
        let now = chrono::Utc::now().timestamp();
        Self {
            sub: user_id,
            name,
            email,
            roles,
            workspace_id,
            exp: now + (ttl_hours * 3600),
            iat: now,
        }
    }

    /// Verifies if the token has expired.
    pub fn is_expired(&self) -> bool {
        chrono::Utc::now().timestamp() > self.exp
    }
}

/// Encodes a Claims struct into a JWT token.
pub fn encode_jwt(claims: &Claims, secret: &str) -> Result<String, ApiError> {
    encode(
        &Header::default(),
        claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .map_err(|e| ApiError::internal(format!("JWT encode error: {}", e)))
}

/// Decodes and validates a JWT token.
pub fn decode_jwt(token: &str, secret: &str) -> Result<Claims, ApiError> {
    let data = decode::<Claims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &Validation::default(),
    )
    .map_err(|e| ApiError::unauthorized(format!("Invalid token: {}", e)))?;
    Ok(data.claims)
}

/// Name of the HttpOnly session cookie that carries the JWT (SEC-009).
pub(crate) const SESSION_COOKIE: &str = "z8_session";

/// Session lifetime in hours (matches the JWT expiry).
const SESSION_TTL_HOURS: i64 = 24;

/// Whether cookies should be marked `Secure` (HTTPS only).
///
/// `Z8_COOKIE_SECURE=true` enables it explicitly; an HTTPS public base URL also
/// forces it. Local HTTP development remains insecure by default.
fn cookie_secure() -> bool {
    cookie_secure_for(
        std::env::var("Z8_COOKIE_SECURE").ok().as_deref(),
        std::env::var("Z8_PUBLIC_BASE_URL").ok().as_deref(),
    )
}

fn cookie_secure_for(setting: Option<&str>, public_base_url: Option<&str>) -> bool {
    matches!(
        setting,
        Some("1") | Some("true") | Some("TRUE") | Some("yes")
    ) || public_base_url
        .and_then(|base| url::Url::parse(base).ok())
        .is_some_and(|url| url.scheme() == "https")
}

/// Builds the `Set-Cookie` value that stores the session token.
fn session_cookie(token: &str) -> String {
    session_cookie_with(token, cookie_secure())
}

fn session_cookie_with(token: &str, secure: bool) -> String {
    let max_age = SESSION_TTL_HOURS * 3600;
    let secure = if secure { "; Secure" } else { "" };
    format!("{SESSION_COOKIE}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age}{secure}")
}

/// Builds the `Set-Cookie` value that clears the session token.
fn clear_session_cookie() -> String {
    let secure = if cookie_secure() { "; Secure" } else { "" };
    format!("{SESSION_COOKIE}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0{secure}")
}

/// Extracts the session token from the `Cookie` request header, if present.
pub(crate) fn token_from_cookies(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(axum::http::header::COOKIE)?.to_str().ok()?;
    raw.split(';').find_map(|part| {
        part.trim()
            .strip_prefix(SESSION_COOKIE)
            .and_then(|rest| rest.strip_prefix('='))
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    })
}

/// Wraps a JSON auth response with a `Set-Cookie` header for the session.
fn auth_response_with_cookie(
    token: &str,
    body: AuthResponse,
) -> Result<(HeaderMap, Json<AuthResponse>), ApiError> {
    let mut headers = HeaderMap::new();
    headers.insert(
        SET_COOKIE,
        HeaderValue::from_str(&session_cookie(token))
            .map_err(|e| ApiError::internal(format!("Invalid session cookie: {}", e)))?,
    );
    Ok((headers, Json(body)))
}

/// Request payload for user registration.
#[derive(Debug, Deserialize)]
pub struct RegisterRequest {
    pub email: String,
    pub username: String,
    pub password: String,
}

/// Request payload for user login.
#[derive(Debug, Deserialize)]
pub struct LoginRequest {
    pub email: String,
    pub password: String,
}

/// Response payload for auth success.
///
/// The session JWT travels only in the HttpOnly `z8_session` cookie, never in
/// the body, so page scripts can't read it (A-09). Non-browser clients can
/// take the token from the `Set-Cookie` header and send it as a Bearer token.
#[derive(Debug, Serialize)]
pub struct AuthResponse {
    pub user: UserInfo,
}

/// User information returned in responses.
#[derive(Debug, Serialize, Clone)]
pub struct UserInfo {
    pub id: String,
    pub email: String,
    pub username: String,
    pub roles: Vec<String>,
    /// Workspace the session is bound to (the signed `workspace_id` claim).
    pub active_workspace_id: String,
    /// Live role in that workspace; `null` when the membership was removed
    /// (the session keeps its identity but is authorized for nothing).
    pub workspace_role: Option<WorkspaceRole>,
}

impl UserInfo {
    fn new(user: &UserRecord, workspace_id: Uuid, role: Option<WorkspaceRole>) -> Self {
        Self {
            id: user.id.to_string(),
            email: user.email.clone(),
            username: user.username.clone(),
            roles: user.roles.clone(),
            active_workspace_id: workspace_id.to_string(),
            workspace_role: role,
        }
    }

    fn from_claims(claims: Claims, role: Option<WorkspaceRole>) -> Self {
        Self {
            id: claims.sub.to_string(),
            email: claims.email,
            username: claims.name,
            roles: claims.roles,
            active_workspace_id: claims.workspace_id.to_string(),
            workspace_role: role,
        }
    }
}

/// Signs a session bound to `workspace_id` and returns it as the auth response
/// (token in `Set-Cookie` only).
fn issue_session(
    state: &AppState,
    user: &UserRecord,
    workspace_id: Uuid,
    role: Option<WorkspaceRole>,
) -> Result<(HeaderMap, Json<AuthResponse>), ApiError> {
    let claims = Claims::new(
        user.id,
        user.username.clone(),
        user.email.clone(),
        user.roles.clone(),
        workspace_id,
        SESSION_TTL_HOURS,
    );
    let token = encode_jwt(&claims, &state.jwt_secret)?;
    auth_response_with_cookie(
        &token,
        AuthResponse {
            user: UserInfo::new(user, workspace_id, role),
        },
    )
}

/// Workspace a fresh login starts in: the personal one while the user is
/// still a member, else their first membership. A user with no membership
/// at all gets the personal id with no role (authorized for nothing).
async fn login_workspace(
    state: &AppState,
    user_id: Uuid,
) -> Result<(Uuid, Option<WorkspaceRole>), ApiError> {
    let memberships = state.workspaces.list_workspaces_for_user(user_id).await?;
    let personal = personal_workspace_id(user_id);
    Ok(
        match memberships
            .iter()
            .find(|w| w.id == personal)
            .or(memberships.first())
        {
            Some(w) => (w.id, Some(w.role)),
            None => (personal, None),
        },
    )
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string)
}

/// Reduces a URL or `Origin` value to its lowercase `scheme://authority`.
fn origin_of(value: &str) -> Option<String> {
    let value = value.trim();
    let (scheme, rest) = value.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let scheme = scheme.to_ascii_lowercase();
    let valid = !authority.is_empty()
        && authority
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'));
    (matches!(scheme.as_str(), "http" | "https") && valid)
        .then(|| format!("{scheme}://{}", authority.to_ascii_lowercase()))
}

/// Whether a cookie-authenticated mutation may proceed. The `Origin` must be
/// this server's own origin (validated `Host` + scheme), the configured public
/// base URL, or an explicit CORS origin. `X-Forwarded-*` is never consulted.
/// The scheme is `https` when session cookies are `Secure`, else `http`.
fn origin_allowed(
    origin: Option<&str>,
    host: Option<&str>,
    secure: bool,
    public_base_url: &str,
    cors_origins: &str,
) -> bool {
    let Some(origin) = origin.and_then(origin_of) else {
        return false;
    };
    let scheme = if secure { "https" } else { "http" };
    let own = host.and_then(|h| origin_of(&format!("{scheme}://{h}")));
    own.as_deref() == Some(origin.as_str())
        || origin_of(public_base_url).as_deref() == Some(origin.as_str())
        || cors_origins
            .split(',')
            .any(|o| origin_of(o).as_deref() == Some(origin.as_str()))
}

pub(crate) fn request_origin_allowed(headers: &HeaderMap) -> bool {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    origin_allowed(
        header("origin"),
        header("host"),
        cookie_secure(),
        &std::env::var("Z8_PUBLIC_BASE_URL").unwrap_or_default(),
        &std::env::var("Z8_CORS_ORIGINS").unwrap_or_default(),
    )
}

/// CSRF guard: a mutating request authenticated by the session cookie (no
/// bearer header) must carry an allowed `Origin`; missing or mismatched is 403.
/// Bearer clients are unaffected.
pub async fn origin_guard(req: Request<Body>, next: Next) -> Result<Response, ApiError> {
    let headers = req.headers();
    let mutating = !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    if mutating
        && bearer_token(headers).is_none()
        && token_from_cookies(headers).is_some()
        && !request_origin_allowed(headers)
    {
        return Err(ApiError::forbidden("Origin not allowed"));
    }
    Ok(next.run(req).await)
}

/// Registers a new user.
/// POST /auth/register
async fn register(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<RegisterRequest>,
) -> Result<(HeaderMap, Json<AuthResponse>), ApiError> {
    reject_if_oidc_only(&state)?;
    // Validate inputs
    if payload.email.is_empty() {
        return Err(ApiError::bad_request("Email cannot be empty"));
    }
    if payload.username.len() < 3 {
        return Err(ApiError::bad_request(
            "Username must be at least 3 characters",
        ));
    }
    if payload.password.len() < 8 {
        return Err(ApiError::bad_request(
            "Password must be at least 8 characters",
        ));
    }

    if payload
        .username
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("oidc-"))
    {
        return Err(ApiError::bad_request(
            "Usernames beginning with 'oidc-' are reserved",
        ));
    }
    if state
        .user_storage
        .email_exists_case_insensitive(&payload.email)
        .await?
    {
        return Err(ApiError::conflict(
            "An account with this email already exists",
        ));
    }

    // Hash password with argon2
    let salt = SaltString::generate(&mut OsRng);
    let argon2 = Argon2::default();
    let password_hash = argon2
        .hash_password(payload.password.as_bytes(), &salt)
        .map_err(|e| ApiError::internal(format!("Password hashing failed: {}", e)))?
        .to_string();

    // Create user record
    let user_id = Uuid::now_v7();
    let user = z8run_storage::repository::UserRecord {
        id: user_id,
        email: payload.email.clone(),
        username: payload.username.clone(),
        password_hash,
        roles: vec!["user".to_string()],
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };

    // Save to database
    state.user_storage.create_user(&user).await.map_err(|e| {
        let msg = e.to_string().to_lowercase();
        if msg.contains("unique") || msg.contains("duplicate") || msg.contains("already exists") {
            if msg.contains("email") {
                ApiError::conflict("An account with this email already exists")
            } else if msg.contains("username") {
                ApiError::conflict("This username is already taken")
            } else {
                ApiError::conflict("An account with these credentials already exists")
            }
        } else {
            ApiError::from(e)
        }
    })?;

    // New users start in their personal workspace, created with them.
    let workspace_id = personal_workspace_id(user_id);
    issue_session(&state, &user, workspace_id, Some(WorkspaceRole::Owner))
}

/// Authenticates a user and returns a JWT token.
/// POST /auth/login
async fn login(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<LoginRequest>,
) -> Result<(HeaderMap, Json<AuthResponse>), ApiError> {
    reject_if_oidc_only(&state)?;
    // Validate inputs
    if payload.email.is_empty() {
        return Err(ApiError::bad_request("Email cannot be empty"));
    }
    if payload.password.is_empty() {
        return Err(ApiError::bad_request("Password cannot be empty"));
    }

    // Look up user by email
    let user = state
        .user_storage
        .get_user_by_email(&payload.email)
        .await
        .map_err(|_| ApiError::unauthorized("Invalid email or password"))?;

    if user.password_hash.is_empty() {
        return Err(ApiError::unauthorized("Invalid email or password"));
    }

    // Verify password

    let password_hash = PasswordHash::new(&user.password_hash)
        .map_err(|_| ApiError::internal("Invalid password hash"))?;
    Argon2::default()
        .verify_password(payload.password.as_bytes(), &password_hash)
        .map_err(|_| ApiError::unauthorized("Invalid email or password"))?;

    let (workspace_id, role) = login_workspace(&state, user.id).await?;
    issue_session(&state, &user, workspace_id, role)
}

/// Returns the authenticated user's information.
/// GET /auth/me
async fn me(
    State(state): State<Arc<AppState>>,
    axum::Extension(claims): axum::Extension<Claims>,
) -> Result<Json<UserInfo>, ApiError> {
    let role = state
        .workspaces
        .get_workspace_role(claims.workspace_id, claims.sub)
        .await?;
    Ok(Json(UserInfo::from_claims(claims, role)))
}

/// Public session probe used on app load.
/// GET /auth/session
///
/// An absent, invalid, or expired token returns `200` with `{ "user": null }`.
/// A valid token for a deleted user remains `401`, like every other JWT path;
/// a removed workspace membership preserves identity with a null role.
async fn session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let claims = bearer_token(&headers)
        .or_else(|| token_from_cookies(&headers))
        .and_then(|t| decode_jwt(&t, &state.jwt_secret).ok())
        .filter(|c| !c.is_expired());
    let Some(claims) = claims else {
        return Ok(Json(serde_json::json!({ "user": null })));
    };

    match state.user_storage.get_user_by_id(claims.sub).await {
        Ok(_) => {}
        Err(z8run_storage::StorageError::UserNotFound(_)) => {
            return Err(ApiError::unauthorized("Unknown user"));
        }
        Err(_) => return Err(ApiError::internal("Failed to load user")),
    }
    let role = state
        .workspaces
        .get_workspace_role(claims.workspace_id, claims.sub)
        .await
        .map_err(|_| ApiError::internal("Failed to load workspace membership"))?;
    Ok(Json(serde_json::json!({
        "user": UserInfo::from_claims(claims, role)
    })))
}

/// Clears the session cookie.
/// POST /auth/logout
async fn logout() -> Result<(HeaderMap, Json<serde_json::Value>), ApiError> {
    let mut headers = HeaderMap::new();
    headers.insert(
        SET_COOKIE,
        HeaderValue::from_str(&clear_session_cookie())
            .map_err(|e| ApiError::internal(format!("Invalid session cookie: {}", e)))?,
    );
    Ok((headers, Json(serde_json::json!({ "status": "logged_out" }))))
}

/// JWT middleware that validates tokens and inserts Claims into request extensions.
///
/// The token is taken from the `Authorization: Bearer` header (for CLI/API
/// clients) or, failing that, the HttpOnly `z8_session` cookie (browsers).
pub async fn jwt_middleware(
    State(state): State<Arc<AppState>>,
    mut req: Request<Body>,
    next: Next,
) -> Result<Response, ApiError> {
    let token = bearer_token(req.headers())
        .or_else(|| token_from_cookies(req.headers()))
        .ok_or_else(|| ApiError::unauthorized("Missing authentication"))?;

    // Tokens without a `workspace_id` claim fail to decode: 401.
    let claims = decode_jwt(&token, &state.jwt_secret)?;

    // Check if token is expired
    if claims.is_expired() {
        return Err(ApiError::unauthorized("Token has expired"));
    }

    // The identity must still exist: a deleted user's tokens die immediately.
    match state.user_storage.get_user_by_id(claims.sub).await {
        Ok(_) => {}
        Err(z8run_storage::StorageError::UserNotFound(_)) => {
            return Err(ApiError::unauthorized("User no longer exists"));
        }
        Err(e) => return Err(e.into()),
    }

    req.extensions_mut().insert(claims);
    Ok(next.run(req).await)
}

/// Request payload for switching the session's workspace.
#[derive(Debug, Deserialize)]
struct SwitchWorkspaceRequest {
    workspace_id: Uuid,
}

/// Re-signs the session for `workspace_id` after checking the caller's live
/// membership there; a non-member gets 404, like a workspace that doesn't exist.
async fn switch_session(
    state: &AppState,
    user_id: Uuid,
    workspace_id: Uuid,
) -> Result<(HeaderMap, Json<AuthResponse>), ApiError> {
    let role = state
        .workspaces
        .get_workspace_role(workspace_id, user_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Workspace not found"))?;
    let user = state.user_storage.get_user_by_id(user_id).await?;
    issue_session(state, &user, workspace_id, Some(role))
}

/// Switches the active workspace.
/// POST /auth/workspace
async fn switch_workspace(
    State(state): State<Arc<AppState>>,
    axum::Extension(claims): axum::Extension<Claims>,
    Json(payload): Json<SwitchWorkspaceRequest>,
) -> Result<(HeaderMap, Json<AuthResponse>), ApiError> {
    switch_session(&state, claims.sub, payload.workspace_id).await
}

/// Switches to the workspace that owns a flow (deep links). 404 unless the
/// caller is a member, so flow IDs of other workspaces are not probeable.
/// POST /auth/workspace/for-flow/{flow_id}
async fn switch_workspace_for_flow(
    State(state): State<Arc<AppState>>,
    axum::Extension(claims): axum::Extension<Claims>,
    Path(flow_id): Path<Uuid>,
) -> Result<(HeaderMap, Json<AuthResponse>), ApiError> {
    let workspace_id =
        state
            .storage
            .get_flow_workspace(flow_id)
            .await
            .map_err(|error| match error {
                z8run_storage::StorageError::FlowNotFound(_) => {
                    ApiError::not_found("Flow not found")
                }
                error => error.into(),
            })?;
    switch_session(&state, claims.sub, workspace_id)
        .await
        .map_err(|e| {
            if e.status == axum::http::StatusCode::NOT_FOUND {
                ApiError::not_found("Flow not found")
            } else {
                e
            }
        })
}

#[derive(Serialize)]
struct ProvidersResponse {
    oidc_enabled: bool,
    local_enabled: bool,
    oidc_button_label: Option<String>,
}

#[derive(Deserialize)]
struct OidcStartQuery {
    return_to: Option<String>,
}

#[derive(Deserialize)]
struct OidcCallbackQuery {
    state: Option<String>,
    code: Option<String>,
    error: Option<String>,
}

async fn oidc_providers(State(state): State<Arc<AppState>>) -> Json<ProvidersResponse> {
    let mode = state.oidc.as_ref().map(|provider| provider.login_mode());
    Json(ProvidersResponse {
        oidc_enabled: mode.is_some(),
        local_enabled: !mode.as_ref().is_some_and(|mode| mode.only),
        oidc_button_label: mode.map(|mode| mode.button_label),
    })
}

async fn oidc_start(
    State(state): State<Arc<AppState>>,
    Query(query): Query<OidcStartQuery>,
) -> Result<Response, ApiError> {
    start_oidc(
        &state,
        None,
        safe_oidc_return_to(query.return_to.as_deref()),
    )
    .await
}

async fn oidc_link(
    State(state): State<Arc<AppState>>,
    axum::Extension(claims): axum::Extension<Claims>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if token_from_cookies(&headers).is_none() {
        return Err(ApiError::unauthorized(
            "OIDC linking requires a browser session",
        ));
    }
    start_oidc(&state, Some(claims.sub), "/".to_owned()).await
}

async fn start_oidc(
    state: &AppState,
    link_user_id: Option<Uuid>,
    return_to: String,
) -> Result<Response, ApiError> {
    let provider = state
        .oidc
        .as_ref()
        .ok_or_else(|| ApiError::not_found("OIDC login is not enabled"))?;
    let authorization = provider.authorization(link_user_id.is_some()).await;
    let state_hash = oidc_state_hash(&authorization.state);
    state
        .user_storage
        .create_oidc_attempt(
            &state_hash,
            &authorization.nonce,
            &authorization.pkce_verifier,
            link_user_id,
            &return_to,
            chrono::Utc::now() + chrono::Duration::minutes(5),
        )
        .await?;

    let secure = if cookie_secure() { "; Secure" } else { "" };
    let cookie = HeaderValue::from_str(&format!(
        "{}=1; HttpOnly; SameSite=Lax; Path=/auth/oidc/callback; Max-Age=300{secure}",
        oidc_state_cookie_name(&state_hash)
    ))
    .map_err(|_| ApiError::internal("Could not create OIDC state cookie"))?;
    let mut response = Redirect::to(&authorization.url).into_response();
    response.headers_mut().append(SET_COOKIE, cookie);
    Ok(response)
}

async fn oidc_callback(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<OidcCallbackQuery>,
) -> Response {
    let cookie_name = query
        .state
        .as_deref()
        .filter(|value| value.len() <= 128 && value.is_ascii())
        .map(|value| oidc_state_cookie_name(&oidc_state_hash(value)));
    let provider_denied = query.error.is_some();
    let signed_in = token_from_cookies(&headers)
        .and_then(|token| decode_jwt(&token, &state.jwt_secret).ok())
        .is_some_and(|claims| !claims.is_expired());
    let result = oidc_callback_inner(&state, &headers, query).await;
    let mut response = match result {
        Ok(response) => response,
        Err(error) => {
            let code = if error.status == axum::http::StatusCode::CONFLICT {
                "conflict"
            } else if provider_denied {
                "denied"
            } else {
                "failed"
            };
            tracing::warn!(
                sso_error = code,
                status = error.status.as_u16(),
                message = %error.message,
                "OIDC callback failed"
            );
            Redirect::to(&format!(
                "{}?sso_error={code}",
                if signed_in { "/" } else { "/login" }
            ))
            .into_response()
        }
    };
    if let Some(name) = cookie_name {
        let secure = if cookie_secure() { "; Secure" } else { "" };
        let cookie = match HeaderValue::from_str(&format!(
            "{name}=; HttpOnly; SameSite=Lax; Path=/auth/oidc/callback; Max-Age=0{secure}"
        )) {
            Ok(cookie) => cookie,
            Err(_) => {
                return ApiError::internal("Could not clear OIDC state cookie").into_response()
            }
        };
        response.headers_mut().append(SET_COOKIE, cookie);
    }
    response
}

async fn oidc_callback_inner(
    state: &AppState,
    headers: &HeaderMap,
    query: OidcCallbackQuery,
) -> Result<Response, ApiError> {
    let raw_state = query
        .state
        .as_deref()
        .filter(|value| !value.is_empty() && value.len() <= 128 && value.is_ascii())
        .ok_or_else(|| ApiError::unauthorized("Invalid OIDC state"))?;
    let state_hash = oidc_state_hash(raw_state);
    if !has_oidc_state_cookie(headers, &oidc_state_cookie_name(&state_hash)) {
        return Err(ApiError::unauthorized("Invalid OIDC state"));
    }
    let attempt = state
        .user_storage
        .consume_oidc_attempt(&state_hash, chrono::Utc::now())
        .await?
        .ok_or_else(|| ApiError::unauthorized("Invalid or expired OIDC state"))?;

    if query.error.is_some() {
        return Err(ApiError::unauthorized("OIDC authentication was denied"));
    }
    let code = query
        .code
        .as_deref()
        .filter(|code| !code.is_empty())
        .ok_or_else(|| ApiError::unauthorized("OIDC callback has no authorization code"))?;
    let provider = state
        .oidc
        .as_ref()
        .ok_or_else(|| ApiError::not_found("OIDC login is not enabled"))?;

    if let Some(user_id) = attempt.link_user_id {
        let user = authenticated_link_user(state, headers, user_id).await?;
        let identity = provider
            .exchange(code, &attempt.nonce, &attempt.pkce_verifier)
            .await
            .map_err(|_| ApiError::unauthorized("OIDC authentication failed"))?;
        link_oidc_identity(state, user.id, &identity).await?;
        record_groups(state, &identity).await?;
        Ok(Redirect::to(&attempt.return_to).into_response())
    } else {
        let identity = provider
            .exchange(code, &attempt.nonce, &attempt.pkce_verifier)
            .await
            .map_err(|_| ApiError::unauthorized("OIDC authentication failed"))?;
        let user = resolve_oidc_login_user(state, &identity).await?;
        record_groups(state, &identity).await?;
        state
            .workspaces
            .reconcile_user_group_memberships(user.id, &identity.groups)
            .await?;
        let (workspace_id, role) =
            login_workspace_for_return(state, user.id, &attempt.return_to).await?;
        let (session_headers, _) = issue_session(state, &user, workspace_id, role)?;
        let cookie = session_headers
            .get(SET_COOKIE)
            .cloned()
            .ok_or_else(|| ApiError::internal("Session cookie was not created"))?;
        let mut response = Redirect::to(&attempt.return_to).into_response();
        response.headers_mut().append(SET_COOKIE, cookie);
        Ok(response)
    }
}

async fn authenticated_link_user(
    state: &AppState,
    headers: &HeaderMap,
    expected_user_id: Uuid,
) -> Result<UserRecord, ApiError> {
    let token = token_from_cookies(headers)
        .ok_or_else(|| ApiError::unauthorized("OIDC linking requires a browser session"))?;
    let claims = decode_jwt(&token, &state.jwt_secret)
        .map_err(|_| ApiError::unauthorized("OIDC linking session is invalid"))?;
    if claims.is_expired() || claims.sub != expected_user_id {
        return Err(ApiError::unauthorized("OIDC linking session is invalid"));
    }
    match state.user_storage.get_user_by_id(expected_user_id).await {
        Ok(user) => Ok(user),
        Err(z8run_storage::StorageError::UserNotFound(_)) => {
            Err(ApiError::unauthorized("OIDC linking session is invalid"))
        }
        Err(error) => Err(error.into()),
    }
}

async fn resolve_oidc_login_user(
    state: &AppState,
    identity: &crate::oidc::OidcIdentity,
) -> Result<UserRecord, ApiError> {
    if let Some(user) = state
        .user_storage
        .get_user_by_oidc_identity(&identity.issuer, &identity.subject)
        .await?
    {
        return Ok(user);
    }

    if state
        .user_storage
        .email_exists_case_insensitive(&identity.email)
        .await?
    {
        return Err(ApiError::conflict(
            "An account with this email already exists; sign in and link OIDC from the app",
        ));
    }

    match state
        .user_storage
        .create_oidc_user(&identity.issuer, &identity.subject, &identity.email)
        .await
    {
        Ok(user) => Ok(user),
        Err(z8run_storage::StorageError::Conflict(_)) => {
            if let Some(user) = state
                .user_storage
                .get_user_by_oidc_identity(&identity.issuer, &identity.subject)
                .await?
            {
                Ok(user)
            } else {
                Err(ApiError::conflict(
                    "An account with this email already exists; sign in and link OIDC from the app",
                ))
            }
        }
        Err(error) => Err(error.into()),
    }
}

async fn record_groups(
    state: &AppState,
    identity: &crate::oidc::OidcIdentity,
) -> Result<(), ApiError> {
    state
        .user_storage
        .record_oidc_groups(
            &identity.issuer,
            &identity.subject,
            &identity.groups,
            chrono::Utc::now(),
        )
        .await?;
    Ok(())
}

fn reject_if_oidc_only(state: &AppState) -> Result<(), ApiError> {
    match &state.oidc {
        Some(provider) if provider.login_mode().only => Err(ApiError::forbidden(
            "Password sign-in is disabled; use single sign-on",
        )),
        _ => Ok(()),
    }
}

async fn link_oidc_identity(
    state: &AppState,
    user_id: Uuid,
    identity: &crate::oidc::OidcIdentity,
) -> Result<(), ApiError> {
    if let Some(user) = state
        .user_storage
        .get_user_by_oidc_identity(&identity.issuer, &identity.subject)
        .await?
    {
        return if user.id == user_id {
            Ok(())
        } else {
            Err(ApiError::conflict(
                "This OIDC identity belongs to another account",
            ))
        };
    }

    match state
        .user_storage
        .link_oidc_identity(user_id, &identity.issuer, &identity.subject)
        .await
    {
        Ok(()) => Ok(()),
        Err(z8run_storage::StorageError::Conflict(_)) => {
            if state
                .user_storage
                .get_user_by_oidc_identity(&identity.issuer, &identity.subject)
                .await?
                .is_some_and(|user| user.id == user_id)
            {
                Ok(())
            } else {
                Err(ApiError::conflict(
                    "This OIDC identity belongs to another account",
                ))
            }
        }
        Err(error) => Err(error.into()),
    }
}

async fn login_workspace_for_return(
    state: &AppState,
    user_id: Uuid,
    return_to: &str,
) -> Result<(Uuid, Option<WorkspaceRole>), ApiError> {
    if let Some(flow_id) = return_to
        .strip_prefix("/flow/")
        .and_then(|value| Uuid::parse_str(value).ok())
    {
        match state.storage.get_flow_workspace(flow_id).await {
            Ok(workspace_id) => {
                if let Some(role) = state
                    .workspaces
                    .get_workspace_role(workspace_id, user_id)
                    .await?
                {
                    return Ok((workspace_id, Some(role)));
                }
            }
            Err(z8run_storage::StorageError::FlowNotFound(_)) => {}
            Err(error) => return Err(error.into()),
        }
    }
    login_workspace(state, user_id).await
}

fn safe_oidc_return_to(value: Option<&str>) -> String {
    value
        .and_then(|value| {
            if let Some(token) = value.strip_prefix("/invite/") {
                return crate::workspace::is_invite_token(token).then(|| value.to_owned());
            }
            value
                .strip_prefix("/flow/")
                .and_then(|id| Uuid::parse_str(id).ok())
                .map(|id| format!("/flow/{id}"))
        })
        .unwrap_or_else(|| "/".to_owned())
}

fn oidc_state_hash(state: &str) -> String {
    hex::encode(Sha256::digest(state.as_bytes()))
}

fn oidc_state_cookie_name(state_hash: &str) -> String {
    format!("z8_oidc_state_{state_hash}")
}

fn has_oidc_state_cookie(headers: &HeaderMap, expected_name: &str) -> bool {
    headers
        .get(COOKIE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|cookies| {
            cookies.split(';').any(|cookie| {
                cookie
                    .trim()
                    .split_once('=')
                    .is_some_and(|(name, value)| name == expected_name && value == "1")
            })
        })
}
/// Mounts authentication routes (public).
pub fn auth_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/register", post(register))
        .route("/login", post(login))
        .route("/logout", post(logout))
        .route("/session", get(session))
        .route("/providers", get(oidc_providers))
        .route("/oidc/start", get(oidc_start))
        .route("/oidc/callback", get(oidc_callback))
}

/// Mounts protected authentication routes (requires JWT). They do not require
/// membership in the token's active workspace, so a member removed from it can
/// still switch elsewhere.
pub fn auth_protected_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/me", get(me))
        .route("/workspace", post(switch_workspace))
        .route(
            "/workspace/for-flow/{flow_id}",
            post(switch_workspace_for_flow),
        )
        .route("/oidc/link", post(oidc_link))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_oidc_return_to_accepts_invites_only_with_valid_tokens() {
        let invite = format!("/invite/z8inv_{}", "A".repeat(43));
        assert_eq!(safe_oidc_return_to(Some(&invite)), invite);
        assert_eq!(safe_oidc_return_to(Some("/invite/../x")), "/");
        assert_eq!(safe_oidc_return_to(Some("/invite/z8inv_short")), "/");
        assert_eq!(safe_oidc_return_to(Some("//evil.test")), "/");
    }

    #[test]
    fn session_cookie_is_http_only_and_secure_when_asked() {
        let secure = session_cookie_with("tok", true);
        assert!(secure.starts_with(&format!("{SESSION_COOKIE}=tok;")));
        assert!(secure.contains("HttpOnly") && secure.contains("SameSite=Lax"));
        assert!(secure.ends_with("; Secure"), "{secure}");
        assert!(!session_cookie_with("tok", false).contains("Secure"));
    }

    #[test]
    fn https_public_base_url_forces_secure_cookies() {
        assert!(cookie_secure_for(None, Some("https://z8.example")));
        assert!(!cookie_secure_for(None, Some("http://localhost:5173")));
    }

    #[test]
    fn origin_policy_accepts_only_own_configured_or_cors_origins() {
        let check =
            |origin, host, secure, base, cors| origin_allowed(origin, host, secure, base, cors);
        // Own Host + scheme (scheme follows cookie security, never forwarded headers).
        assert!(check(
            Some("http://app.test:7700"),
            Some("app.test:7700"),
            false,
            "",
            ""
        ));
        assert!(!check(
            Some("https://app.test:7700"),
            Some("app.test:7700"),
            false,
            "",
            ""
        ));
        assert!(check(
            Some("https://app.test"),
            Some("app.test"),
            true,
            "",
            ""
        ));
        // Missing, opaque, foreign and malformed origins are rejected.
        assert!(!check(None, Some("app.test"), false, "", ""));
        assert!(!check(Some("null"), Some("app.test"), false, "", ""));
        assert!(!check(
            Some("http://evil.test"),
            Some("app.test"),
            false,
            "",
            ""
        ));
        assert!(!check(
            Some("http://app.test@evil.test"),
            Some("app.test"),
            false,
            "",
            ""
        ));
        assert!(!check(
            Some("http://app.test"),
            Some("bad host"),
            false,
            "",
            ""
        ));
        // Configured public base URL (path ignored) and explicit CORS origins.
        assert!(check(
            Some("https://z8.example.com"),
            Some("10.0.0.5:7700"),
            false,
            "https://z8.example.com/",
            ""
        ));
        assert!(check(
            Some("http://localhost:5173"),
            Some("127.0.0.1:7700"),
            false,
            "",
            "https://a.test, http://localhost:5173"
        ));
        assert!(!check(
            Some("http://localhost:5174"),
            Some("127.0.0.1:7700"),
            false,
            "",
            "http://localhost:5173"
        ));
    }
}
