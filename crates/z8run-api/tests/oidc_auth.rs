//! OIDC sign-in end to end against a local mock provider (RSA/JWKS, code +
//! PKCE + nonce). No network beyond loopback, no real credentials.
//!
//! One test: `AppState` and the rate limiters are process-wide. The OIDC-off
//! checks run on a first router, the rest on a second router over the same
//! database with the provider configured from the environment.

#[path = "common/oidc_mock.rs"]
mod oidc_mock;

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use oidc_mock::{pkce_challenge, Identity, MockConfig, MockOidc, Tamper};
use z8run_api::oidc::{OidcConfig, OidcProvider};
use z8run_api::{build_router, state::AppState};
use z8run_storage::credential_vault::SqliteCredentialVault;
use z8run_storage::repository::UserRepository;
use z8run_storage::sqlite::SqliteStorage;

const JWT_SECRET: &str = "oidc-auth-test-jwt-secret";
const BASE: &str = "http://localhost:7700";
const CLIENT_ID: &str = "test-client";
const CLIENT_SECRET: &str = "mock-only-value";

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
}

impl Resp {
    /// All `Set-Cookie` values as `(name, value)` pairs.
    fn cookies(&self) -> Vec<(String, String)> {
        self.headers
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .filter_map(|c| c.split(';').next())
            .filter_map(|kv| kv.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    }

    /// Token of a non-empty `z8_session` cookie, i.e. a session was issued.
    fn session(&self) -> Option<String> {
        self.cookies()
            .into_iter()
            .find(|(k, v)| k == "z8_session" && !v.is_empty())
            .map(|(_, v)| v)
    }

    fn location(&self) -> String {
        self.headers["location"].to_str().unwrap().to_owned()
    }

    fn set_cookie_lines(&self) -> Vec<String> {
        self.headers
            .get_all("set-cookie")
            .iter()
            .map(|v| v.to_str().unwrap().to_owned())
            .collect()
    }
}

async fn app_state(pool: &sqlx::SqlitePool) -> Arc<AppState> {
    let storage = Arc::new(SqliteStorage::from_pool(pool.clone()));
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
    state
}

async fn call(app: &Router, req: Request<Body>) -> Resp {
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    Resp {
        status,
        headers,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

fn base_request(method: &str, uri: &str, cookies: &[String]) -> axum::http::request::Builder {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost:7700");
    if !cookies.is_empty() {
        b = b.header("cookie", cookies.join("; "));
    }
    b
}

async fn get(app: &Router, uri: &str, cookies: &[String]) -> Resp {
    call(
        app,
        base_request("GET", uri, cookies)
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

async fn post_json(app: &Router, uri: &str, body: Value) -> Resp {
    call(
        app,
        base_request("POST", uri, &[])
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
}

fn session_cookie(token: &str) -> String {
    format!("z8_session={token}")
}

/// Registers a local user; returns `(session token, user id)`.
async fn register(app: &Router, name: &str) -> (String, String) {
    let r = post_json(
        app,
        "/auth/register",
        json!({"email": format!("{name}@example.com"), "username": name, "password": "password123"}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "register {name}: {}", r.body);
    (
        r.session().unwrap(),
        r.body["user"]["id"].as_str().unwrap().to_owned(),
    )
}

async fn local_login(app: &Router, name: &str, password: &str) -> Resp {
    post_json(
        app,
        "/auth/login",
        json!({"email": format!("{name}@example.com"), "password": password}),
    )
    .await
}

/// The signed-in user for a session token (`null` when not signed in).
async fn session_user(app: &Router, token: &str) -> Value {
    let r = get(app, "/auth/session", &[session_cookie(token)]).await;
    assert_eq!(r.status, StatusCode::OK);
    r.body["user"].clone()
}

struct Started {
    authorize_url: String,
    state: String,
    /// `name=1` for the request `Cookie` header.
    state_cookie: String,
}

fn state_cookie_name(state: &str) -> String {
    format!(
        "z8_oidc_state_{}",
        hex::encode(Sha256::digest(state.as_bytes()))
    )
}

/// Starts a login (or, with a session token, the explicit-link flow) and
/// checks the redirect to the mock's authorize endpoint and the state cookie.
async fn start(
    app: &Router,
    mock: &MockOidc,
    return_to: &str,
    link_token: Option<&str>,
) -> Started {
    let r = match link_token {
        None => {
            let uri = format!(
                "/auth/oidc/start?return_to={}",
                url::form_urlencoded::byte_serialize(return_to.as_bytes()).collect::<String>()
            );
            get(app, &uri, &[]).await
        }
        Some(token) => {
            call(
                app,
                base_request("POST", "/auth/oidc/link", &[session_cookie(token)])
                    .header("origin", BASE)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
        }
    };
    assert!(r.status.is_redirection(), "start: {} {}", r.status, r.body);
    let authorize_url = r.location();
    assert!(
        authorize_url.starts_with(&format!("{}/authorize?", mock.issuer)),
        "{authorize_url}"
    );
    let url = url::Url::parse(&authorize_url).unwrap();
    let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["client_id"], CLIENT_ID);
    assert_eq!(q["redirect_uri"], format!("{BASE}/auth/oidc/callback"));
    assert_eq!(q["code_challenge_method"], "S256");
    if link_token.is_some() {
        assert_eq!(q.get("prompt").map(String::as_str), Some("login"));
    } else {
        assert!(!q.contains_key("prompt"));
    }
    assert!(!q["code_challenge"].is_empty() && !q["nonce"].is_empty());
    let state = q["state"].clone();

    let line = r
        .set_cookie_lines()
        .into_iter()
        .find(|l| l.starts_with(&state_cookie_name(&state)))
        .unwrap_or_else(|| panic!("no state cookie in {:?}", r.set_cookie_lines()));
    assert!(
        line.contains("HttpOnly") && line.contains("SameSite=Lax"),
        "{line}"
    );
    Started {
        authorize_url,
        state_cookie: format!("{}=1", state_cookie_name(&state)),
        state,
    }
}

/// Delivers a provider redirect to the callback route.
async fn callback(app: &Router, callback_url: &str, cookies: &[String]) -> Resp {
    let path = callback_url
        .strip_prefix(BASE)
        .unwrap_or_else(|| panic!("callback not under {BASE}: {callback_url}"));
    get(app, path, cookies).await
}

/// Full login as `id`: start, approve at the provider, callback.
async fn login(app: &Router, mock: &MockOidc, return_to: &str, id: &Identity) -> Resp {
    let s = start(app, mock, return_to, None).await;
    let cb = mock.approve(&s.authorize_url, id).await;
    callback(app, &cb, &[s.state_cookie]).await
}

#[track_caller]
fn assert_denied(r: &Resp, location: &str) {
    assert!(r.status.is_redirection(), "{} {}", r.status, r.body);
    assert_eq!(r.location(), location);
    assert!(
        r.session().is_none(),
        "a session was issued: {:?}",
        r.cookies()
    );
}

#[track_caller]
fn assert_signed_in(r: &Resp, to: &str) -> String {
    assert!(r.status.is_redirection(), "{} {}", r.status, r.body);
    assert_eq!(r.location(), to);
    r.session().expect("callback issued no z8_session")
}

#[track_caller]
fn assert_session_cookie_flags(r: &Resp, secure: bool) {
    let cookie = r
        .set_cookie_lines()
        .into_iter()
        .find(|line| line.starts_with("z8_session="))
        .expect("callback issued a session cookie");
    assert!(
        cookie.contains("HttpOnly") && cookie.contains("SameSite=Lax") && cookie.contains("Path=/"),
        "{cookie}"
    );
    assert_eq!(cookie.contains("; Secure"), secure, "{cookie}");
}

/// The mock refuses what PKCE, client auth and single use require.
#[allow(clippy::disallowed_methods)] // This test client communicates with the local OIDC mock only.
async fn check_mock_enforces_pkce(mock: &MockOidc) {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let verifier = "a".repeat(64);
    let authorize = |challenge: Option<&str>| {
        let mut url = url::Url::parse(&format!("{}/authorize", mock.issuer)).unwrap();
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("response_type", "code")
                .append_pair("client_id", CLIENT_ID)
                .append_pair("redirect_uri", &format!("{BASE}/auth/oidc/callback"))
                .append_pair("state", "s")
                .append_pair("nonce", "n");
            if let Some(c) = challenge {
                q.append_pair("code_challenge", c)
                    .append_pair("code_challenge_method", "S256");
            }
        }
        url.to_string()
    };
    let redirect = format!("{BASE}/auth/oidc/callback");
    let exchange = |code: String, verifier: String, secret: &'static str| {
        let http = http.clone();
        let redirect = redirect.clone();
        let issuer = mock.issuer.clone();
        async move {
            http.post(format!("{issuer}/token"))
                .basic_auth(CLIENT_ID, Some(secret))
                .form(&[
                    ("grant_type", "authorization_code"),
                    ("code", code.as_str()),
                    ("redirect_uri", redirect.as_str()),
                    ("code_verifier", verifier.as_str()),
                ])
                .send()
                .await
                .unwrap()
        }
    };
    let code_of = |cb: &str| {
        url::Url::parse(cb)
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "code")
            .unwrap()
            .1
            .into_owned()
    };
    let id = Identity::new("pkce-sub", "pkce@idp.example");

    // Authorize without a PKCE challenge is refused.
    let no_pkce = http.get(authorize(None)).send().await.unwrap();
    assert_eq!(no_pkce.status(), StatusCode::BAD_REQUEST);

    // Wrong verifier: refused, and the code is burned for the right one too.
    let cb = mock
        .approve(&authorize(Some(&pkce_challenge(&verifier))), &id)
        .await;
    let code = code_of(&cb);
    let bad = exchange(code.clone(), "b".repeat(64), CLIENT_SECRET).await;
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    let burned = exchange(code, verifier.clone(), CLIENT_SECRET).await;
    assert_eq!(burned.status(), StatusCode::BAD_REQUEST);

    // Wrong client secret: refused.
    let cb = mock
        .approve(&authorize(Some(&pkce_challenge(&verifier))), &id)
        .await;
    let denied = exchange(code_of(&cb), verifier.clone(), "wrong").await;
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

    // Right verifier succeeds once; replaying the code fails.
    let cb = mock
        .approve(&authorize(Some(&pkce_challenge(&verifier))), &id)
        .await;
    let code = code_of(&cb);
    let ok = exchange(code.clone(), verifier.clone(), CLIENT_SECRET).await;
    assert_eq!(ok.status(), StatusCode::OK);
    let body: Value = ok.json().await.unwrap();
    assert!(body["id_token"]
        .as_str()
        .is_some_and(|t| t.split('.').count() == 3));
    let replay = exchange(code, verifier, CLIENT_SECRET).await;
    assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn oidc_sign_in_scenarios() {
    for var in [
        "Z8_RATE_LIMIT_API",
        "Z8_RATE_LIMIT_AUTH",
        "Z8_RATE_LIMIT_HOOK",
    ] {
        std::env::set_var(var, "0");
    }
    std::env::set_var("Z8_CORS_ORIGINS", "http://allowed.test");
    std::env::remove_var("Z8_COOKIE_SECURE");
    for var in [
        "Z8_OIDC_ISSUER",
        "Z8_OIDC_CLIENT_ID",
        "Z8_OIDC_CLIENT_SECRET",
        "Z8_OIDC_REDIRECT_URI",
        "Z8_PUBLIC_BASE_URL",
    ] {
        std::env::remove_var(var);
    }

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    SqliteStorage::from_pool(pool.clone())
        .migrate()
        .await
        .unwrap();

    // --- OIDC not configured: local accounts keep working -------------------
    let mut state = app_state(&pool).await;
    let plain = build_router(Arc::clone(&state));
    let r = get(&plain, "/auth/providers", &[]).await;
    assert_eq!(
        (r.status, &r.body),
        (
            StatusCode::OK,
            &json!({"oidc_enabled": false, "local_enabled": true, "oidc_button_label": null})
        )
    );
    assert_eq!(
        get(&plain, "/auth/oidc/start", &[]).await.status,
        StatusCode::NOT_FOUND
    );
    register(&plain, "plainuser").await;

    let reserved = post_json(
        &plain,
        "/auth/register",
        json!({"email": "reserved@example.com", "username": "oidc-reserved", "password": "password123"}),
    )
    .await;
    assert_eq!(reserved.status, StatusCode::BAD_REQUEST);
    let r = local_login(&plain, "plainuser", "password123").await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.session().is_some());
    assert_eq!(
        local_login(&plain, "plainuser", "wrong-password")
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    // Same AppState (process-global recorder/limiters), now with OIDC enabled.
    drop(plain);

    // --- Provider + OIDC-enabled app ----------------------------------------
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
    check_mock_enforces_pkce(&mock).await;

    std::env::set_var("Z8_OIDC_ISSUER", &issuer);
    std::env::set_var("Z8_OIDC_CLIENT_ID", CLIENT_ID);
    std::env::set_var("Z8_OIDC_CLIENT_SECRET", CLIENT_SECRET);
    std::env::set_var("Z8_PUBLIC_BASE_URL", BASE);
    std::env::set_var("Z8_OIDC_REDIRECT_URI", format!("{BASE}/auth/oidc/callback"));
    let provider = OidcProvider::discover(OidcConfig::from_env().unwrap().unwrap())
        .await
        .expect("discover mock provider");
    Arc::get_mut(&mut state)
        .expect("routers dropped, so the AppState has a single owner")
        .oidc = Some(Arc::new(provider));
    let app = build_router(Arc::clone(&state));

    let r = get(&app, "/auth/providers", &[]).await;
    assert_eq!(
        r.body,
        json!({
            "oidc_enabled": true,
            "local_enabled": true,
            "oidc_button_label": "Continue with single sign-on",
        })
    );
    // Local login still works next to SSO.
    assert_eq!(
        local_login(&app, "plainuser", "password123").await.status,
        StatusCode::OK
    );

    // --- New verified identity: user, session, /auth/session ----------------
    let alice = Identity::new("sub-alice", "alice@idp.example");
    let before = mock.successful_exchanges();
    let s = start(&app, &mock, "/", None).await;
    let cb = mock.approve(&s.authorize_url, &alice).await;
    let r = callback(&app, &cb, std::slice::from_ref(&s.state_cookie)).await;
    let alice_token = assert_signed_in(&r, "/");
    assert_session_cookie_flags(&r, false);
    assert_eq!(mock.successful_exchanges(), before + 1);
    let cleared = format!("{}=;", state_cookie_name(&s.state));
    assert!(
        r.set_cookie_lines()
            .iter()
            .any(|l| l.starts_with(&cleared) && l.contains("Max-Age=0")),
        "state cookie not cleared: {:?}",
        r.set_cookie_lines()
    );
    let user = session_user(&app, &alice_token).await;
    assert_eq!(user["email"], "alice@idp.example");
    assert!(user["username"].as_str().unwrap().starts_with("oidc-"));
    let alice_id = user["id"].as_str().unwrap().to_owned();
    // OIDC-only users have no password.
    assert_eq!(
        post_json(
            &app,
            "/auth/login",
            json!({"email": "alice@idp.example", "password": "password123"})
        )
        .await
        .status,
        StatusCode::UNAUTHORIZED
    );

    // --- Groups claim: stored sorted/deduplicated; refreshed on each login --
    let store = SqliteStorage::from_pool(pool.clone());
    let grouped =
        Identity::new("sub-groups", "groups@idp.example").with_groups(json!(["ops", "eng", "eng"]));
    assert_signed_in(&login(&app, &mock, "/", &grouped).await, "/");
    assert_eq!(
        store.get_oidc_groups(&issuer, "sub-groups").await.unwrap(),
        Some(vec!["eng".to_owned(), "ops".to_owned()])
    );
    let regrouped = Identity::new("sub-groups", "groups@idp.example").with_groups(json!("solo"));
    assert_signed_in(&login(&app, &mock, "/", &regrouped).await, "/");
    assert_eq!(
        store.get_oidc_groups(&issuer, "sub-groups").await.unwrap(),
        Some(vec!["solo".to_owned()])
    );
    // A non-array claim is ignored, not trusted.
    let junk = Identity::new("sub-groups", "groups@idp.example").with_groups(json!({"a": 1}));
    assert_signed_in(&login(&app, &mock, "/", &junk).await, "/");
    assert_eq!(
        store.get_oidc_groups(&issuer, "sub-groups").await.unwrap(),
        Some(vec![])
    );

    // --- Callback replay: second delivery of the same redirect --------------
    let exchanges = mock.successful_exchanges();
    let replay = callback(&app, &cb, std::slice::from_ref(&s.state_cookie)).await;
    assert_denied(&replay, "/login?sso_error=failed");
    assert_eq!(
        mock.successful_exchanges(),
        exchanges,
        "replay reached the token endpoint"
    );

    // --- Same issuer/sub => same user; return_to handling -------------------
    let flow_id = "6f1f7c52-0c47-4c8f-9d6b-2f6f8f6f3b11";
    let r = login(&app, &mock, &format!("/flow/{flow_id}"), &alice).await;
    let t = assert_signed_in(&r, &format!("/flow/{flow_id}"));
    assert_eq!(session_user(&app, &t).await["id"], alice_id.as_str());
    let r = login(&app, &mock, "https://evil.test/steal", &alice).await;
    assert_signed_in(&r, "/");

    // --- Same email, different sub: conflict, no session --------------------
    let r = login(
        &app,
        &mock,
        "/",
        &Identity::new("sub-alice-2", "alice@idp.example"),
    )
    .await;
    assert_denied(&r, "/login?sso_error=conflict");
    // ...also against a local account's email (no email auto-link).
    let (local_token, local_id) = register(&app, "localuser").await;
    let duplicate_case_variant = post_json(
        &app,
        "/auth/register",
        json!({"email": "LOCALUSER@example.com", "username": "anotheruser", "password": "password123"}),
    )
    .await;
    assert_eq!(duplicate_case_variant.status, StatusCode::CONFLICT);
    let r = login(
        &app,
        &mock,
        "/",
        &Identity::new("sub-local", "LOCALUSER@EXAMPLE.COM"),
    )
    .await;
    assert_denied(&r, "/login?sso_error=conflict");

    // --- Explicit link by a signed-in local user ----------------------------
    // Start requires a browser session, an allowed Origin and a cookie (not bearer).
    let r = call(
        &app,
        base_request("POST", "/auth/oidc/link", &[])
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = call(
        &app,
        base_request("POST", "/auth/oidc/link", &[])
            .header("authorization", format!("Bearer {local_token}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = call(
        &app,
        base_request("POST", "/auth/oidc/link", &[session_cookie(&local_token)])
            .header("origin", "http://evil.test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);

    // Linking also requires an Origin when the session cookie is present.
    let r = call(
        &app,
        base_request("POST", "/auth/oidc/link", &[session_cookie(&local_token)])
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);

    // Callback without the linking session must not link or sign in.
    let s = start(&app, &mock, "/", Some(&local_token)).await;
    let cb = mock
        .approve(
            &s.authorize_url,
            &Identity::new("sub-unlinked", "nolink@idp.example"),
        )
        .await;
    let r = callback(&app, &cb, std::slice::from_ref(&s.state_cookie)).await;
    assert_denied(&r, "/login?sso_error=failed");

    // A different signed-in browser cannot complete another user's link.
    let mismatched_identity = Identity::new("sub-link-mismatch", "link-mismatch@idp.example");
    let s = start(&app, &mock, "/", Some(&local_token)).await;
    let cb = mock.approve(&s.authorize_url, &mismatched_identity).await;
    let r = callback(
        &app,
        &cb,
        &[s.state_cookie.clone(), session_cookie(&alice_token)],
    )
    .await;
    assert_denied(&r, "/?sso_error=failed");
    let t = assert_signed_in(&login(&app, &mock, "/", &mismatched_identity).await, "/");
    assert_ne!(session_user(&app, &t).await["id"], local_id.as_str());

    // Identity already owned by another user cannot be linked.
    let s = start(&app, &mock, "/", Some(&local_token)).await;
    let cb = mock.approve(&s.authorize_url, &alice).await;
    let r = callback(
        &app,
        &cb,
        &[s.state_cookie.clone(), session_cookie(&local_token)],
    )
    .await;
    assert_denied(&r, "/?sso_error=conflict");

    // A fresh identity links; later SSO login lands on the local user.
    let linked = Identity::new("sub-linked", "linked@idp.example");
    let s = start(&app, &mock, "/", Some(&local_token)).await;
    let cb = mock.approve(&s.authorize_url, &linked).await;
    let r = callback(
        &app,
        &cb,
        &[s.state_cookie.clone(), session_cookie(&local_token)],
    )
    .await;
    assert!(r.status.is_redirection(), "link: {} {}", r.status, r.body);
    assert_eq!(r.location(), "/");
    let r = login(&app, &mock, "/", &linked).await;
    let t = assert_signed_in(&r, "/");
    let user = session_user(&app, &t).await;
    assert_eq!(user["id"], local_id.as_str());
    assert_eq!(user["email"], "localuser@example.com");

    // --- Invalid state ------------------------------------------------------
    let s = start(&app, &mock, "/", None).await;
    let fresh = Identity::new("sub-state", "state@idp.example");
    let cb = mock.approve(&s.authorize_url, &fresh).await;
    let good_url = url::Url::parse(&cb).unwrap();
    let code = good_url
        .query_pairs()
        .find(|(k, _)| k == "code")
        .unwrap()
        .1
        .into_owned();
    let with_state = |state: &str| {
        format!(
            "{BASE}/auth/oidc/callback?code={code}&state={}",
            url::form_urlencoded::byte_serialize(state.as_bytes()).collect::<String>()
        )
    };
    // Unknown state, with a matching (attacker-made) cookie.
    let r = callback(
        &app,
        &with_state("bogus"),
        &[format!("{}=1", state_cookie_name("bogus"))],
    )
    .await;
    assert_denied(&r, "/login?sso_error=failed");
    // Right state but no correlation cookie (login-CSRF).
    let r = callback(&app, &cb, &[]).await;
    assert_denied(&r, "/login?sso_error=failed");
    // Missing state.
    let r = callback(&app, &format!("{BASE}/auth/oidc/callback?code={code}"), &[]).await;
    assert_denied(&r, "/login?sso_error=failed");
    // None of that consumed the real attempt.
    let r = callback(&app, &cb, std::slice::from_ref(&s.state_cookie)).await;
    assert_signed_in(&r, "/");
    // --- Rejected ID tokens: no session --------------------------------------
    for (n, tamper) in [
        Tamper::WrongNonce,
        Tamper::WrongIssuer,
        Tamper::WrongAudience,
        Tamper::Expired,
        Tamper::Hs256,
    ]
    .into_iter()
    .enumerate()
    {
        let email = format!("tamper{n}@idp.example");
        let sub = format!("sub-tamper-{n}");
        let r = login(
            &app,
            &mock,
            "/",
            &Identity::new(&sub, &email).tampered(tamper),
        )
        .await;
        assert_denied(&r, "/login?sso_error=failed");
        // Nothing was created: the same identity can still sign in cleanly.
        let r = login(&app, &mock, "/", &Identity::new(&sub, &email)).await;
        assert_signed_in(&r, "/");
    }
    let unverified = Identity::new("sub-unverified", "unverified@idp.example").unverified();
    assert_denied(
        &login(&app, &mock, "/", &unverified).await,
        "/login?sso_error=failed",
    );
    let r = login(
        &app,
        &mock,
        "/",
        &Identity::new("sub-unverified", "unverified@idp.example"),
    )
    .await;
    assert_signed_in(&r, "/");

    // --- Signing-key rotation: one JWKS refresh, then sign-in works ---------
    let fetches = mock.jwks_fetches();
    mock.rotate_key().await;
    let r = login(&app, &mock, "/", &alice).await;
    let t = assert_signed_in(&r, "/");
    assert_eq!(session_user(&app, &t).await["id"], alice_id.as_str());
    assert_eq!(
        mock.jwks_fetches(),
        fetches + 1,
        "unknown kid must trigger exactly one JWKS refresh"
    );
    // The refreshed key set is kept: no further fetch for the next login.
    assert_signed_in(&login(&app, &mock, "/", &alice).await, "/");
    assert_eq!(mock.jwks_fetches(), fetches + 1);

    // --- Provider denial -----------------------------------------------------
    let s = start(&app, &mock, "/", None).await;
    let r = callback(
        &app,
        &format!(
            "{BASE}/auth/oidc/callback?error=access_denied&state={}",
            s.state
        ),
        std::slice::from_ref(&s.state_cookie),
    )
    .await;
    assert_denied(&r, "/login?sso_error=denied");
    let cleared = format!("{}=;", state_cookie_name(&s.state));
    assert!(
        r.set_cookie_lines()
            .iter()
            .any(|line| line.starts_with(&cleared) && line.contains("Max-Age=0")),
        "error callback did not clear state cookie: {:?}",
        r.set_cookie_lines()
    );

    // --- Expired attempt (5-minute lifetime) ---------------------------------
    let s = start(&app, &mock, "/", None).await;
    let cb = mock
        .approve(
            &s.authorize_url,
            &Identity::new("sub-late", "late@idp.example"),
        )
        .await;
    sqlx::query("UPDATE oidc_attempts SET expires_at = '2000-01-01T00:00:00+00:00'")
        .execute(&pool)
        .await
        .unwrap();
    let exchanges = mock.successful_exchanges();
    let r = callback(&app, &cb, &[s.state_cookie]).await;
    assert_denied(&r, "/login?sso_error=failed");
    assert_eq!(
        mock.successful_exchanges(),
        exchanges,
        "expired attempt reached the token endpoint"
    );

    // --- OIDC-only mode: password sign-in and registration are refused ------
    drop(app);
    std::env::set_var("Z8_OIDC_ONLY", "1");
    std::env::set_var("Z8_OIDC_BUTTON_LABEL", "Sign in with Keycloak");
    let provider = OidcProvider::discover(OidcConfig::from_env().unwrap().unwrap())
        .await
        .expect("discover mock provider");
    Arc::get_mut(&mut state)
        .expect("router dropped, so the AppState has a single owner")
        .oidc = Some(Arc::new(provider));
    let app = build_router(Arc::clone(&state));
    let r = get(&app, "/auth/providers", &[]).await;
    assert_eq!(
        r.body,
        json!({
            "oidc_enabled": true,
            "local_enabled": false,
            "oidc_button_label": "Sign in with Keycloak",
        })
    );
    let r = local_login(&app, "plainuser", "password123").await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(
        r.body["error"]["message"],
        "Password sign-in is disabled; use single sign-on"
    );
    let r = post_json(
        &app,
        "/auth/register",
        json!({"email": "new@example.com", "username": "newuser", "password": "password123"}),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // SSO still works.
    assert_signed_in(
        &login(
            &app,
            &mock,
            "/",
            &Identity::new("sub-only", "only@idp.example"),
        )
        .await,
        "/",
    );
}
