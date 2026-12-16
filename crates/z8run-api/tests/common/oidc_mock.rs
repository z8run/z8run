//! Local OpenID Connect provider shared by `tests/oidc_auth.rs` and
//! `examples/oidc_mock.rs`.
//!
//! Serves discovery, a JWKS (RS256, ephemeral in-memory RSA key, never written
//! anywhere), an `/authorize` page + decision action and a `/token` endpoint
//! that enforces authorization-code single use, client authentication,
//! redirect-URI equality and PKCE (S256). The ID-token claims a login produces
//! are chosen on the authorize form (`sub`, `email`, `email_verified`,
//! `tamper`), so negative cases exercise the real HTTP flow.
//!
//! Test-only: the client secret and every identity here are fake.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::{Form, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::{Json, Router};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use rand::RngCore;
use rsa::pkcs1::EncodeRsaPrivateKey;
use rsa::traits::PublicKeyParts;
use rsa::RsaPrivateKey;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use url::Url;

/// Authorization codes live this long; a real provider uses seconds to minutes.
const CODE_TTL: Duration = Duration::from_secs(60);

/// Deliberate ID-token defect, chosen per login on the authorize form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tamper {
    None,
    WrongNonce,
    WrongIssuer,
    WrongAudience,
    Expired,
    Hs256,
}

impl Tamper {
    pub fn as_str(self) -> &'static str {
        match self {
            Tamper::None => "none",
            Tamper::WrongNonce => "wrong_nonce",
            Tamper::WrongIssuer => "wrong_issuer",
            Tamper::WrongAudience => "wrong_audience",
            Tamper::Expired => "expired",
            Tamper::Hs256 => "hs256",
        }
    }

    fn parse(value: Option<&str>) -> Option<Self> {
        Some(match value.unwrap_or("none") {
            "" | "none" => Tamper::None,
            "wrong_nonce" => Tamper::WrongNonce,
            "wrong_issuer" => Tamper::WrongIssuer,
            "wrong_audience" => Tamper::WrongAudience,
            "expired" => Tamper::Expired,
            "hs256" => Tamper::Hs256,
            _ => return None,
        })
    }
}

/// Identity the provider asserts for one login.
#[derive(Clone, Debug)]
pub struct Identity {
    pub sub: String,
    pub email: String,
    pub email_verified: bool,
    pub tamper: Tamper,
    /// Raw `groups` ID-token claim; omitted when `None`.
    pub groups: Option<Value>,
}

impl Identity {
    pub fn new(sub: &str, email: &str) -> Self {
        Self {
            sub: sub.to_owned(),
            email: email.to_owned(),
            email_verified: true,
            tamper: Tamper::None,
            groups: None,
        }
    }

    pub fn with_groups(mut self, groups: Value) -> Self {
        self.groups = Some(groups);
        self
    }

    pub fn unverified(mut self) -> Self {
        self.email_verified = false;
        self
    }

    pub fn tampered(mut self, tamper: Tamper) -> Self {
        self.tamper = tamper;
        self
    }
}

/// The one registered client and its callback.
#[derive(Clone)]
pub struct MockConfig {
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uri: String,
}

struct Grant {
    challenge: String,
    nonce: String,
    redirect_uri: String,
    identity: Identity,
    issued: Instant,
}

struct SigningKey {
    kid: String,
    key: EncodingKey,
    jwks: Value,
}

struct Inner {
    issuer: String,
    cfg: MockConfig,
    keys: Mutex<SigningKey>,
    codes: Mutex<HashMap<String, Grant>>,
    jwks_fetches: AtomicUsize,
    exchanged: AtomicUsize,
    rejected: AtomicUsize,
}

/// Fresh ephemeral RSA key with its JWKS; never leaves memory. 2048-bit
/// generation is CPU-bound, so it runs off the reactor.
async fn generate_key() -> SigningKey {
    let private = tokio::task::spawn_blocking(|| {
        RsaPrivateKey::new(&mut rand::rngs::OsRng, 2048).expect("generate RSA key")
    })
    .await
    .expect("RSA key task");
    let der = private.to_pkcs1_der().expect("encode RSA key");
    let kid = random_hex(8);
    let public = private.to_public_key();
    let jwks = json!({"keys": [{
        "kty": "RSA", "use": "sig", "alg": "RS256", "kid": kid,
        "n": URL_SAFE_NO_PAD.encode(public.n().to_bytes_be()),
        "e": URL_SAFE_NO_PAD.encode(public.e().to_bytes_be()),
    }]});
    SigningKey {
        kid,
        key: EncodingKey::from_rsa_der(der.as_bytes()),
        jwks,
    }
}

/// A running mock provider; the server stops when it is dropped.
pub struct MockOidc {
    pub issuer: String,
    inner: Arc<Inner>,
    http: reqwest::Client,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockOidc {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// `BASE64URL(SHA256(verifier))`, the S256 PKCE challenge.
pub fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    hex::encode(buf)
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before 1970")
        .as_secs() as i64
}

impl MockOidc {
    /// Serves the provider on `listener`. `issuer` is the exact string clients
    /// are configured with (and the `iss` of valid tokens).
    #[allow(clippy::disallowed_methods)] // The mock client talks only to its local loopback server.
    pub async fn start(listener: tokio::net::TcpListener, issuer: String, cfg: MockConfig) -> Self {
        Url::parse(&cfg.redirect_uri).expect("redirect_uri must be a URL");
        let inner = Arc::new(Inner {
            issuer: issuer.clone(),
            cfg,
            keys: Mutex::new(generate_key().await),
            codes: Mutex::new(HashMap::new()),
            jwks_fetches: AtomicUsize::new(0),
            exchanged: AtomicUsize::new(0),
            rejected: AtomicUsize::new(0),
        });
        let app = Router::new()
            .route("/.well-known/openid-configuration", get(discovery))
            .route("/jwks", get(jwks))
            .route("/authorize", get(authorize_page).post(authorize_decision))
            .route("/token", axum::routing::post(token))
            .with_state(Arc::clone(&inner));
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("http client");
        Self {
            issuer,
            inner,
            http,
            task,
        }
    }

    /// Replaces the active signing key (new RSA key, JWK and `kid`; the old
    /// key is dropped from the JWKS), as a provider rotation would. Tokens
    /// minted afterwards carry the new `kid`, unknown to clients that pinned
    /// the old JWKS.
    pub async fn rotate_key(&self) {
        let fresh = generate_key().await;
        *self.inner.keys.lock().expect("keys lock") = fresh;
    }

    /// Times the JWKS endpoint was fetched (discovery and refreshes).
    pub fn jwks_fetches(&self) -> usize {
        self.inner.jwks_fetches.load(Ordering::SeqCst)
    }

    /// Token requests that returned tokens (all checks, PKCE included, passed).
    pub fn successful_exchanges(&self) -> usize {
        self.inner.exchanged.load(Ordering::SeqCst)
    }

    /// Token requests refused (bad client, code, redirect URI or PKCE verifier).
    pub fn rejected_exchanges(&self) -> usize {
        self.inner.rejected.load(Ordering::SeqCst)
    }

    /// Submits the authorize form for `authorize_url` as `identity` and returns
    /// the callback URL (with `code` and `state`) the provider redirects to.
    pub async fn approve(&self, authorize_url: &str, identity: &Identity) -> String {
        let url = Url::parse(authorize_url).expect("authorize URL");
        assert!(
            authorize_url.starts_with(&format!("{}/authorize?", self.issuer)),
            "not this provider's authorize URL: {authorize_url}"
        );
        let mut form: Vec<(String, String)> = url.query_pairs().into_owned().collect();
        form.push(("sub".into(), identity.sub.clone()));
        form.push(("email".into(), identity.email.clone()));
        if identity.email_verified {
            form.push(("email_verified".into(), "on".into()));
        }
        form.push(("tamper".into(), identity.tamper.as_str().into()));
        if let Some(groups) = &identity.groups {
            form.push(("groups".into(), groups.to_string()));
        }
        let res = self
            .http
            .post(format!("{}/authorize", self.issuer))
            .form(&form)
            .send()
            .await
            .expect("authorize decision");
        assert_eq!(res.status(), StatusCode::SEE_OTHER, "authorize decision");
        res.headers()[header::LOCATION]
            .to_str()
            .expect("location")
            .to_owned()
    }
}

// --- discovery / JWKS -------------------------------------------------------

async fn discovery(State(s): State<Arc<Inner>>) -> Json<Value> {
    let i = &s.issuer;
    Json(json!({
        "issuer": i,
        "authorization_endpoint": format!("{i}/authorize"),
        "token_endpoint": format!("{i}/token"),
        "jwks_uri": format!("{i}/jwks"),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["RS256"],
        "token_endpoint_auth_methods_supported": ["client_secret_basic", "client_secret_post"],
        "code_challenge_methods_supported": ["S256"],
        "scopes_supported": ["openid", "email"],
        "claims_supported": ["sub", "iss", "aud", "exp", "iat", "nonce", "email", "email_verified"],
    }))
}

async fn jwks(State(s): State<Arc<Inner>>) -> Json<Value> {
    s.jwks_fetches.fetch_add(1, Ordering::SeqCst);
    Json(s.keys.lock().expect("keys lock").jwks.clone())
}

// --- authorize --------------------------------------------------------------

#[derive(Deserialize, Default)]
struct AuthzParams {
    response_type: Option<String>,
    client_id: Option<String>,
    redirect_uri: Option<String>,
    state: Option<String>,
    nonce: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
}

struct ValidAuthz<'a> {
    state: &'a str,
    nonce: &'a str,
    challenge: &'a str,
}

fn nonempty(v: &Option<String>) -> Option<&str> {
    v.as_deref().filter(|v| !v.is_empty())
}

/// Rejects anything a conforming PKCE-S256 code request would not send.
fn validate<'a>(cfg: &MockConfig, p: &'a AuthzParams) -> Result<ValidAuthz<'a>, &'static str> {
    if p.response_type.as_deref() != Some("code") {
        return Err("response_type must be code");
    }
    if p.client_id.as_deref() != Some(cfg.client_id.as_str()) {
        return Err("unknown client_id");
    }
    if p.redirect_uri.as_deref() != Some(cfg.redirect_uri.as_str()) {
        return Err("redirect_uri does not match the registered callback");
    }
    if p.code_challenge_method.as_deref() != Some("S256") {
        return Err("PKCE required: code_challenge_method must be S256");
    }
    Ok(ValidAuthz {
        challenge: nonempty(&p.code_challenge).ok_or("PKCE required: missing code_challenge")?,
        state: nonempty(&p.state).ok_or("missing state")?,
        nonce: nonempty(&p.nonce).ok_or("missing nonce")?,
    })
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

async fn authorize_page(State(s): State<Arc<Inner>>, Query(p): Query<AuthzParams>) -> Response {
    if let Err(e) = validate(&s.cfg, &p) {
        return (StatusCode::BAD_REQUEST, e).into_response();
    }
    let hidden = [
        ("response_type", &p.response_type),
        ("client_id", &p.client_id),
        ("redirect_uri", &p.redirect_uri),
        ("state", &p.state),
        ("nonce", &p.nonce),
        ("code_challenge", &p.code_challenge),
        ("code_challenge_method", &p.code_challenge_method),
    ]
    .iter()
    .map(|(name, value)| {
        format!(
            r#"<input type="hidden" name="{name}" value="{}">"#,
            escape(value.as_deref().unwrap_or(""))
        )
    })
    .collect::<String>();
    Html(format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Mock identity provider</title></head>
<body>
<main>
<h1>Mock identity provider</h1>
<p>Test-only. Choose the identity this login asserts for <code>{client}</code>.</p>
<form method="post" action="/authorize">
{hidden}
<p><label>Subject <input name="sub" value="mock-user-1" required></label></p>
<p><label>Email <input name="email" type="email" value="user@example.com" required></label></p>
<p><label><input name="email_verified" type="checkbox" checked> Email verified</label></p>
<p><label>Token defect
<select name="tamper">
<option value="none">none</option>
<option value="wrong_nonce">wrong nonce</option>
<option value="wrong_issuer">wrong issuer</option>
<option value="wrong_audience">wrong audience</option>
<option value="expired">expired</option>
</select></label></p>
<p><button type="submit">Sign in</button>
<button type="submit" name="deny" value="1" formnovalidate>Deny</button></p>
</form>
</main>
</body></html>"#,
        client = escape(&s.cfg.client_id),
    ))
    .into_response()
}

#[derive(Deserialize)]
struct Decision {
    #[serde(flatten)]
    authz: AuthzParams,
    sub: Option<String>,
    email: Option<String>,
    email_verified: Option<String>,
    tamper: Option<String>,
    groups: Option<String>,
    deny: Option<String>,
}

async fn authorize_decision(State(s): State<Arc<Inner>>, Form(d): Form<Decision>) -> Response {
    let v = match validate(&s.cfg, &d.authz) {
        Ok(v) => v,
        Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
    };
    let mut callback = Url::parse(&s.cfg.redirect_uri).expect("validated at start");
    if d.deny.is_some() {
        callback
            .query_pairs_mut()
            .append_pair("error", "access_denied")
            .append_pair("state", v.state);
        return Redirect::to(callback.as_str()).into_response();
    }
    let (Some(sub), Some(email), Some(tamper)) = (
        nonempty(&d.sub),
        nonempty(&d.email),
        Tamper::parse(d.tamper.as_deref()),
    ) else {
        return (
            StatusCode::BAD_REQUEST,
            "sub, email and a valid tamper are required",
        )
            .into_response();
    };
    let code = random_hex(32);
    s.codes.lock().expect("codes lock").insert(
        code.clone(),
        Grant {
            challenge: v.challenge.to_owned(),
            nonce: v.nonce.to_owned(),
            redirect_uri: s.cfg.redirect_uri.clone(),
            identity: Identity {
                sub: sub.to_owned(),
                email: email.to_owned(),
                email_verified: d.email_verified.is_some(),
                tamper,
                groups: d
                    .groups
                    .as_deref()
                    .and_then(|raw| serde_json::from_str(raw).ok()),
            },
            issued: Instant::now(),
        },
    );
    callback
        .query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", v.state);
    Redirect::to(callback.as_str()).into_response()
}

// --- token ------------------------------------------------------------------

#[derive(Deserialize)]
struct TokenForm {
    grant_type: Option<String>,
    code: Option<String>,
    redirect_uri: Option<String>,
    code_verifier: Option<String>,
    client_id: Option<String>,
    client_secret: Option<String>,
}

fn oauth_error(s: &Inner, status: StatusCode, error: &str) -> Response {
    s.rejected.fetch_add(1, Ordering::SeqCst);
    let mut res = (status, Json(json!({ "error": error }))).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().expect("header"));
    res
}

/// Percent-decodes an RFC 6749 §2.3.1 Basic credential component.
fn form_decode(raw: &str) -> String {
    url::form_urlencoded::parse(format!("v={raw}").as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
}

/// Client credentials from the Basic header (preferred) or the form body.
fn client_credentials(headers: &HeaderMap, f: &TokenForm) -> (Option<String>, Option<String>) {
    if let Some(basic) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
        .and_then(|v| STANDARD.decode(v.trim()).ok())
        .and_then(|v| String::from_utf8(v).ok())
    {
        if let Some((id, secret)) = basic.split_once(':') {
            return (Some(form_decode(id)), Some(form_decode(secret)));
        }
    }
    (f.client_id.clone(), f.client_secret.clone())
}

async fn token(
    State(s): State<Arc<Inner>>,
    headers: HeaderMap,
    Form(f): Form<TokenForm>,
) -> Response {
    let (id, secret) = client_credentials(&headers, &f);
    if id.as_deref() != Some(s.cfg.client_id.as_str())
        || secret.as_deref() != Some(s.cfg.client_secret.as_str())
    {
        return oauth_error(&s, StatusCode::UNAUTHORIZED, "invalid_client");
    }
    if f.grant_type.as_deref() != Some("authorization_code") {
        return oauth_error(&s, StatusCode::BAD_REQUEST, "unsupported_grant_type");
    }
    // Single use: the code is gone after any attempt, successful or not.
    let grant = f
        .code
        .as_deref()
        .and_then(|c| s.codes.lock().expect("codes lock").remove(c));
    let Some(grant) = grant.filter(|g| g.issued.elapsed() < CODE_TTL) else {
        return oauth_error(&s, StatusCode::BAD_REQUEST, "invalid_grant");
    };
    if f.redirect_uri.as_deref() != Some(grant.redirect_uri.as_str()) {
        return oauth_error(&s, StatusCode::BAD_REQUEST, "invalid_grant");
    }
    // PKCE S256: the verifier must hash to the challenge sent at authorize.
    let verifier_ok = f
        .code_verifier
        .as_deref()
        .is_some_and(|v| (43..=128).contains(&v.len()) && pkce_challenge(v) == grant.challenge);
    if !verifier_ok {
        return oauth_error(&s, StatusCode::BAD_REQUEST, "invalid_grant");
    }

    let id = &grant.identity;
    let now = unix_now();
    let (iat, exp) = match id.tamper {
        Tamper::Expired => (now - 7200, now - 3600),
        _ => (now, now + 300),
    };
    let mut claims = json!({
        "iss": if id.tamper == Tamper::WrongIssuer { format!("{}/other", s.issuer) } else { s.issuer.clone() },
        "sub": id.sub,
        "aud": if id.tamper == Tamper::WrongAudience { "another-client".to_owned() } else { s.cfg.client_id.clone() },
        "iat": iat,
        "exp": exp,
        "nonce": if id.tamper == Tamper::WrongNonce { "not-the-nonce-sent".to_owned() } else { grant.nonce.clone() },
        "email": id.email,
        "email_verified": id.email_verified,
    });
    if let Some(groups) = &id.groups {
        claims["groups"] = groups.clone();
    }
    let id_token = {
        let k = s.keys.lock().expect("keys lock");
        if id.tamper == Tamper::Hs256 {
            let mut jwt_header = Header::new(Algorithm::HS256);
            jwt_header.kid = Some(k.kid.clone());
            jsonwebtoken::encode(
                &jwt_header,
                &claims,
                &EncodingKey::from_secret(s.cfg.client_secret.as_bytes()),
            )
            .expect("sign HS256 ID token")
        } else {
            let mut jwt_header = Header::new(Algorithm::RS256);
            jwt_header.kid = Some(k.kid.clone());
            jsonwebtoken::encode(&jwt_header, &claims, &k.key).expect("sign ID token")
        }
    };

    s.exchanged.fetch_add(1, Ordering::SeqCst);
    let mut res = Json(json!({
        "access_token": random_hex(16),
        "token_type": "Bearer",
        "expires_in": 300,
        "id_token": id_token,
    }))
    .into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().expect("header"));
    res
}
