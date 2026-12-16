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
        )
    }

    fn from_values(
        issuer: Option<String>,
        client_id: Option<String>,
        client_secret: Option<String>,
        redirect_uri: Option<String>,
        public_base_url: Option<String>,
    ) -> Result<Option<Self>> {
        if issuer.is_none()
            && client_id.is_none()
            && client_secret.is_none()
            && redirect_uri.is_none()
        {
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

        Ok(Some(Self {
            issuer,
            client_id,
            client_secret,
            redirect_uri,
        }))
    }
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
}

impl OidcProvider {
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
        let request = client
            .authorize_url(
                CoreAuthenticationFlow::AuthorizationCode,
                CsrfToken::new_random,
                Nonce::new_random,
            )
            .add_scope(Scope::new("openid".to_owned()))
            .add_scope(Scope::new("email".to_owned()))
            .set_pkce_challenge(challenge);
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
    use super::OidcConfig;

    #[test]
    fn oidc_config_requires_complete_secure_provider_settings() {
        assert!(OidcConfig::from_values(None, None, None, None, None)
            .unwrap()
            .is_none());
        assert!(OidcConfig::from_values(
            Some("https://issuer.example".into()),
            Some("client".into()),
            None,
            Some("https://app.example/auth/oidc/callback".into()),
            Some("https://app.example".into()),
        )
        .is_err());
        assert!(OidcConfig::from_values(
            Some("http://issuer.example".into()),
            Some("client".into()),
            Some("secret".into()),
            Some("http://app.example/auth/oidc/callback".into()),
            Some("http://app.example".into()),
        )
        .is_err());
        assert!(OidcConfig::from_values(
            Some("https://issuer.example".into()),
            Some("client".into()),
            Some("secret".into()),
            Some("https://app.example/wrong".into()),
            Some("https://app.example".into()),
        )
        .is_err());
        assert!(OidcConfig::from_values(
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
