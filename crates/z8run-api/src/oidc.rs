//! Optional, single-provider OpenID Connect client for browser sign-in.

use anyhow::{anyhow, bail, Context, Result};
use openidconnect::core::{
    CoreAuthPrompt, CoreAuthenticationFlow, CoreClient, CoreJsonWebKeySet, CoreProviderMetadata,
};
use openidconnect::{
    AuthorizationCode, ClaimsVerificationError, ClientId, ClientSecret, CsrfToken,
    EndpointMaybeSet, EndpointNotSet, EndpointSet, IssuerUrl, Nonce, PkceCodeChallenge,
    PkceCodeVerifier, RedirectUrl, Scope, SignatureVerificationError, TokenResponse,
};
use reqwest::redirect::Policy;
use std::{sync::Arc, time::Duration};
use tokio::sync::RwLock;
use url::Url;

type OidcClient = CoreClient<
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointSet,
    EndpointMaybeSet,
>;

/// Runtime OIDC settings. The client secret is kept private and is never logged.
pub struct OidcConfig {
    issuer: String,
    client_id: String,
    client_secret: String,
    redirect_uri: String,
    extra_scopes: Vec<String>,
    groups_claim: String,
    only: bool,
    button_label: String,
}

/// Raw optional login-mode settings (`Z8_OIDC_SCOPES`, `Z8_OIDC_GROUPS_CLAIM`,
/// `Z8_OIDC_ONLY`, `Z8_OIDC_BUTTON_LABEL`).
#[derive(Default)]
pub struct OidcOptions {
    pub scopes: Option<String>,
    pub groups_claim: Option<String>,
    pub only: Option<String>,
    pub button_label: Option<String>,
}

/// How the login page offers sign-in methods.
pub struct LoginMode {
    pub only: bool,
    pub button_label: String,
}

const DEFAULT_BUTTON_LABEL: &str = "Continue with single sign-on";
const MAX_GROUPS: usize = 256;

fn all_chars(value: &str, max: usize, allowed: impl Fn(char) -> bool) -> bool {
    (1..=max).contains(&value.len()) && value.chars().all(allowed)
}

impl OidcConfig {
    /// Loads OIDC settings from the environment, rejecting incomplete configuration.
    pub fn from_env() -> Result<Option<Self>> {
        Self::from_values(
            std::env::var("Z8_OIDC_ISSUER").ok(),
            std::env::var("Z8_OIDC_CLIENT_ID").ok(),
            std::env::var("Z8_OIDC_CLIENT_SECRET").ok(),
            std::env::var("Z8_OIDC_REDIRECT_URI").ok(),
            std::env::var("Z8_PUBLIC_BASE_URL").ok(),
            OidcOptions {
                scopes: std::env::var("Z8_OIDC_SCOPES").ok(),
                groups_claim: std::env::var("Z8_OIDC_GROUPS_CLAIM").ok(),
                only: std::env::var("Z8_OIDC_ONLY").ok(),
                button_label: std::env::var("Z8_OIDC_BUTTON_LABEL").ok(),
            },
        )
    }

    fn from_values(
        issuer: Option<String>,
        client_id: Option<String>,
        client_secret: Option<String>,
        redirect_uri: Option<String>,
        public_base_url: Option<String>,
        options: OidcOptions,
    ) -> Result<Option<Self>> {
        let only = options.only.as_deref().is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        });
        if issuer.is_none()
            && client_id.is_none()
            && client_secret.is_none()
            && redirect_uri.is_none()
        {
            if only {
                bail!("Z8_OIDC_ONLY requires OIDC to be configured");
            }
            return Ok(None);
        }

        let issuer = issuer.ok_or_else(|| anyhow!("Z8_OIDC_ISSUER is required"))?;
        let client_id = client_id.ok_or_else(|| anyhow!("Z8_OIDC_CLIENT_ID is required"))?;
        let client_secret =
            client_secret.ok_or_else(|| anyhow!("Z8_OIDC_CLIENT_SECRET is required"))?;
        let redirect_uri =
            redirect_uri.ok_or_else(|| anyhow!("Z8_OIDC_REDIRECT_URI is required"))?;
        let public_base_url =
            public_base_url.ok_or_else(|| anyhow!("Z8_PUBLIC_BASE_URL is required for OIDC"))?;

        if client_id.trim().is_empty() || client_secret.trim().is_empty() {
            bail!("Z8_OIDC_CLIENT_ID and Z8_OIDC_CLIENT_SECRET must not be empty");
        }

        let issuer_url = parse_secure_url(&issuer, "Z8_OIDC_ISSUER")?;
        let base_url = parse_secure_url(&public_base_url, "Z8_PUBLIC_BASE_URL")?;
        if base_url.path() != "/" || base_url.query().is_some() || base_url.fragment().is_some() {
            bail!("Z8_PUBLIC_BASE_URL must be an origin without a path, query, or fragment");
        }
        let callback = format!(
            "{}/auth/oidc/callback",
            public_base_url.trim_end_matches('/')
        );
        if redirect_uri != callback {
            bail!("Z8_OIDC_REDIRECT_URI must equal Z8_PUBLIC_BASE_URL/auth/oidc/callback");
        }
        parse_secure_url(&redirect_uri, "Z8_OIDC_REDIRECT_URI")?;
        if issuer_url.query().is_some() || issuer_url.fragment().is_some() {
            bail!("Z8_OIDC_ISSUER must not contain a query or fragment");
        }

        let extra_scopes: Vec<String> = options
            .scopes
            .as_deref()
            .unwrap_or("")
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        if extra_scopes.len() > 10 {
            bail!("Z8_OIDC_SCOPES allows at most 10 scopes");
        }
        if let Some(bad) = extra_scopes.iter().find(|scope| {
            !all_chars(scope, 64, |c| {
                c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '.' | '-' | '/')
            })
        }) {
            bail!("Z8_OIDC_SCOPES contains an invalid scope: {bad}");
        }
        let groups_claim = options.groups_claim.unwrap_or_else(|| "groups".to_owned());
        if !all_chars(&groups_claim, 64, |c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-')
        }) {
            bail!("Z8_OIDC_GROUPS_CLAIM must be 1-64 characters of letters, digits, _ . : -");
        }
        let button_label = match options.button_label {
            Some(label) => {
                let label = label.trim().to_owned();
                if label.is_empty() || label.chars().count() > 64 {
                    bail!("Z8_OIDC_BUTTON_LABEL must be 1-64 characters");
                }
                label
            }
            None => DEFAULT_BUTTON_LABEL.to_owned(),
        };

        Ok(Some(Self {
            issuer,
            client_id,
            client_secret,
            redirect_uri,
            extra_scopes,
            groups_claim,
            only,
            button_label,
        }))
    }
}

/// Reads the groups claim from the payload of an already verified ID token.
fn groups_from_id_token(raw_token: &str, claim: &str) -> Vec<String> {
    use base64::Engine;
    let Some(payload) = raw_token
        .split('.')
        .nth(1)
        .and_then(|segment| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(segment)
                .ok()
        })
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
    else {
        return Vec::new();
    };
    let Some(value) = payload.get(claim) else {
        return Vec::new();
    };
    let items: Vec<&str> = match value {
        serde_json::Value::String(single) => vec![single.as_str()],
        serde_json::Value::Array(values) if values.iter().all(|v| v.is_string()) => {
            values.iter().filter_map(|v| v.as_str()).collect()
        }
        _ => {
            tracing::warn!(claim, "OIDC groups claim ignored: not a string array");
            return Vec::new();
        }
    };
    let mut groups: Vec<String> = items
        .into_iter()
        .filter(|group| (1..=256).contains(&group.chars().count()))
        .map(str::to_owned)
        .collect();
    groups.sort();
    groups.dedup();
    groups.truncate(MAX_GROUPS);
    groups
}

fn parse_secure_url(value: &str, name: &str) -> Result<Url> {
    let url = Url::parse(value).with_context(|| format!("invalid {name}"))?;
    if url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || !secure_or_loopback(&url)
    {
        bail!("{name} must use HTTPS, except on loopback, and contain no credentials");
    }
    Ok(url)
}

fn secure_or_loopback(url: &Url) -> bool {
    if url.scheme() == "https" {
        return true;
    }
    if url.scheme() != "http" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn validate_endpoint(value: &str, name: &str) -> Result<()> {
    let url = Url::parse(value).with_context(|| format!("invalid OIDC {name}"))?;
    if url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || !secure_or_loopback(&url)
    {
        bail!("OIDC {name} must use HTTPS, except on loopback, and contain no credentials");
    }
    Ok(())
}

fn validate_metadata(metadata: &CoreProviderMetadata, expected_issuer: &str) -> Result<()> {
    if metadata.issuer().as_str() != expected_issuer {
        bail!("OIDC discovery issuer does not match Z8_OIDC_ISSUER");
    }
    validate_endpoint(
        metadata.authorization_endpoint().as_str(),
        "authorization endpoint",
    )?;
    validate_endpoint(metadata.jwks_uri().as_str(), "JWKS endpoint")?;
    let token_endpoint = metadata
        .token_endpoint()
        .ok_or_else(|| anyhow!("OIDC provider has no token endpoint"))?;
    validate_endpoint(token_endpoint.as_str(), "token endpoint")
}

fn build_client(metadata: CoreProviderMetadata, config: &OidcConfig) -> Result<OidcClient> {
    let token_endpoint = metadata
        .token_endpoint()
        .cloned()
        .ok_or_else(|| anyhow!("OIDC provider has no token endpoint"))?;
    let client = CoreClient::from_provider_metadata(
        metadata,
        ClientId::new(config.client_id.clone()),
        Some(ClientSecret::new(config.client_secret.clone())),
    )
    .set_token_uri(token_endpoint)
    .set_redirect_uri(
        RedirectUrl::new(config.redirect_uri.clone()).context("invalid OIDC redirect URI")?,
    );
    Ok(client)
}

struct ProviderState {
    metadata: CoreProviderMetadata,
    client: Arc<OidcClient>,
}

/// Discovered OIDC provider with redirect-free, bounded HTTP requests.
pub struct OidcProvider {
    config: OidcConfig,
    http_client: reqwest::Client,
    provider: RwLock<ProviderState>,
}

/// Authorization values persisted for the one-use OIDC attempt.
pub struct OidcAuthorization {
    pub url: String,
    pub state: String,
    pub nonce: String,
    pub pkce_verifier: String,
}

/// Verified identity data extracted from an ID token.
pub struct OidcIdentity {
    pub issuer: String,
    pub subject: String,
    pub email: String,
    /// Last-seen IdP groups (sorted, deduplicated) from the verified ID token.
    pub groups: Vec<String>,
}

impl OidcProvider {
    /// Login-page behaviour configured by the operator.
    pub fn login_mode(&self) -> LoginMode {
        LoginMode {
            only: self.config.only,
            button_label: self.config.button_label.clone(),
        }
    }

    /// Discovers the configured issuer and pins its metadata/JWKS for token verification.
    #[allow(clippy::disallowed_methods)] // The OIDC library requires reqwest; this client is limited to the configured HTTPS issuer and never follows redirects.
    pub async fn discover(config: OidcConfig) -> Result<Self> {
        let http_client = reqwest::Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(10))
            .build()
            .context("could not build OIDC HTTP client")?;
        let issuer = IssuerUrl::new(config.issuer.clone()).context("invalid OIDC issuer")?;
        let metadata = CoreProviderMetadata::discover_async(issuer, &http_client)
            .await
            .context("OIDC provider discovery failed")?;
        validate_metadata(&metadata, &config.issuer)?;
        let client = Arc::new(build_client(metadata.clone(), &config)?);
        Ok(Self {
            config,
            http_client,
            provider: RwLock::new(ProviderState { metadata, client }),
        })
    }

    /// Starts authorization-code login with PKCE S256 and a fresh nonce/state.
    pub async fn authorization(&self, reauth: bool) -> OidcAuthorization {
        let client = self.provider.read().await.client.clone();
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let mut request = client
            .authorize_url(
                CoreAuthenticationFlow::AuthorizationCode,
                CsrfToken::new_random,
                Nonce::new_random,
            )
            .add_scope(Scope::new("openid".to_owned()))
            .add_scope(Scope::new("email".to_owned()))
            .set_pkce_challenge(challenge);
        for scope in &self.config.extra_scopes {
            request = request.add_scope(Scope::new(scope.clone()));
        }
        let request = if reauth {
            request.add_prompt(CoreAuthPrompt::Login)
        } else {
            request
        };
        let (url, state, nonce) = request.url();
        OidcAuthorization {
            url: url.to_string(),
            state: state.secret().to_owned(),
            nonce: nonce.secret().to_owned(),
            pkce_verifier: verifier.secret().to_owned(),
        }
    }

    /// Exchanges a code and returns only ID-token identity claims, never provider tokens.
    pub async fn exchange(
        &self,
        code: &str,
        nonce: &str,
        pkce_verifier: &str,
    ) -> Result<OidcIdentity> {
        let client = self.provider.read().await.client.clone();
        let token_response = client
            .exchange_code(AuthorizationCode::new(code.to_owned()))
            .set_pkce_verifier(PkceCodeVerifier::new(pkce_verifier.to_owned()))
            .request_async(&self.http_client)
            .await
            .context("OIDC authorization code exchange failed")?;
        let id_token = token_response
            .id_token()
            .ok_or_else(|| anyhow!("OIDC token response has no ID token"))?;
        let nonce = Nonce::new(nonce.to_owned());
        let claims = match id_token.claims(&client.id_token_verifier(), &nonce) {
            Ok(claims) => claims,
            Err(ClaimsVerificationError::SignatureVerification(
                SignatureVerificationError::NoMatchingKey,
            )) => {
                let refreshed = self.refresh_jwks().await?;
                let refreshed_claims = id_token
                    .claims(&refreshed.id_token_verifier(), &nonce)
                    .map_err(|_| anyhow!("OIDC ID token validation failed after JWKS refresh"))?;
                refreshed_claims
            }
            Err(_) => bail!("OIDC ID token validation failed"),
        };

        let subject = claims.subject().as_str();
        let email = claims
            .email()
            .map(|value| value.as_str())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("OIDC ID token is missing a subject or email"))?;
        if subject.is_empty() {
            bail!("OIDC ID token is missing a subject or email");
        }

        if claims.email_verified() != Some(true) {
            bail!("OIDC email is not verified");
        }

        Ok(OidcIdentity {
            issuer: self.config.issuer.clone(),
            subject: subject.to_owned(),
            email: email.to_owned(),
            groups: groups_from_id_token(&id_token.to_string(), &self.config.groups_claim),
        })
    }

    async fn refresh_jwks(&self) -> Result<Arc<OidcClient>> {
        let (jwks_uri, metadata) = {
            let provider = self.provider.read().await;
            (
                provider.metadata.jwks_uri().clone(),
                provider.metadata.clone(),
            )
        };
        let jwks = CoreJsonWebKeySet::fetch_async(&jwks_uri, &self.http_client)
            .await
            .context("OIDC JWKS refresh failed")?;
        let metadata = metadata.set_jwks(jwks);
        validate_metadata(&metadata, &self.config.issuer)?;
        let client = Arc::new(build_client(metadata.clone(), &self.config)?);
        let mut provider = self.provider.write().await;
        provider.metadata = metadata;
        provider.client = Arc::clone(&client);
        Ok(client)
    }
}

#[cfg(test)]
mod tests {
    use super::{groups_from_id_token, OidcConfig, OidcOptions};
    use base64::Engine;

    fn config(options: OidcOptions) -> anyhow::Result<Option<OidcConfig>> {
        OidcConfig::from_values(
            Some("https://issuer.example".into()),
            Some("client".into()),
            Some("secret".into()),
            Some("https://app.example/auth/oidc/callback".into()),
            Some("https://app.example".into()),
            options,
        )
    }

    fn token(payload: serde_json::Value) -> String {
        let encode = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        format!(
            "{}.{}.sig",
            encode(b"{}"),
            encode(payload.to_string().as_bytes())
        )
    }

    #[test]
    fn login_mode_options_are_validated() {
        let err = |options| config(options).err().unwrap().to_string();
        let ok = config(OidcOptions::default()).unwrap().unwrap();
        assert!(!ok.only);
        assert_eq!(ok.groups_claim, "groups");
        assert_eq!(ok.button_label, "Continue with single sign-on");

        let scopes = |value: &str| OidcOptions {
            scopes: Some(value.into()),
            ..Default::default()
        };
        assert_eq!(
            config(scopes("groups  profile"))
                .unwrap()
                .unwrap()
                .extra_scopes,
            ["groups", "profile"]
        );
        assert!(err(scopes("bad;scope")).contains("invalid scope"));
        assert!(err(scopes(&"s ".repeat(11))).contains("at most 10"));
        assert!(err(OidcOptions {
            groups_claim: Some("bad claim".into()),
            ..Default::default()
        })
        .contains("Z8_OIDC_GROUPS_CLAIM"));
        assert!(err(OidcOptions {
            button_label: Some("  ".into()),
            ..Default::default()
        })
        .contains("Z8_OIDC_BUTTON_LABEL"));
        assert!(
            config(OidcOptions {
                only: Some("true".into()),
                button_label: Some("Sign in with Keycloak".into()),
                ..Default::default()
            })
            .unwrap()
            .unwrap()
            .only
        );
        let no_oidc = OidcConfig::from_values(
            None,
            None,
            None,
            None,
            None,
            OidcOptions {
                only: Some("1".into()),
                ..Default::default()
            },
        );
        assert!(no_oidc
            .err()
            .unwrap()
            .to_string()
            .contains("Z8_OIDC_ONLY requires OIDC to be configured"));
    }

    #[test]
    fn groups_are_read_from_array_or_string_and_bounded() {
        let groups = |payload| groups_from_id_token(&token(payload), "groups");
        assert_eq!(
            groups(serde_json::json!({"groups": ["b", "a", "a"]})),
            ["a", "b"]
        );
        assert_eq!(groups(serde_json::json!({"groups": "solo"})), ["solo"]);
        assert!(groups(serde_json::json!({"groups": [1, "a"]})).is_empty());
        assert!(groups(serde_json::json!({"groups": {"a": 1}})).is_empty());
        assert!(groups(serde_json::json!({})).is_empty());
        assert!(groups_from_id_token("garbage", "groups").is_empty());
        let many: Vec<String> = (0..300).map(|i| format!("g{i:03}")).collect();
        let kept = groups(serde_json::json!({ "groups": many }));
        assert_eq!(kept.len(), 256);
        assert_eq!(kept[0], "g000");
        assert!(groups(serde_json::json!({"groups": ["", "x".repeat(257)]})).is_empty());
    }

    #[test]
    fn oidc_config_requires_complete_secure_provider_settings() {
        let from = |a, b, c, d, e| OidcConfig::from_values(a, b, c, d, e, OidcOptions::default());
        assert!(from(None, None, None, None, None).unwrap().is_none());
        assert!(from(
            Some("https://issuer.example".into()),
            Some("client".into()),
            None,
            Some("https://app.example/auth/oidc/callback".into()),
            Some("https://app.example".into()),
        )
        .is_err());
        assert!(from(
            Some("http://issuer.example".into()),
            Some("client".into()),
            Some("secret".into()),
            Some("http://app.example/auth/oidc/callback".into()),
            Some("http://app.example".into()),
        )
        .is_err());
        assert!(from(
            Some("https://issuer.example".into()),
            Some("client".into()),
            Some("secret".into()),
            Some("https://app.example/wrong".into()),
            Some("https://app.example".into()),
        )
        .is_err());
        assert!(from(
            Some("http://localhost:7800".into()),
            Some("client".into()),
            Some("secret".into()),
            Some("http://localhost:5173/auth/oidc/callback".into()),
            Some("http://localhost:5173".into()),
        )
        .unwrap()
        .is_some());
    }
}
