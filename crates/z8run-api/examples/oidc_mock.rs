//! Browser-usable mock OpenID Connect provider for local z8run SSO testing.
//!
//! ```text
//! cargo run -p z8run-api --example oidc_mock
//! ```
//!
//! Listens on `127.0.0.1:7800` (issuer `http://localhost:7800`). Client id,
//! secret and callback default to the values in the z8run dev instructions and
//! follow `Z8_OIDC_CLIENT_ID`, `Z8_OIDC_CLIENT_SECRET` and
//! `Z8_OIDC_REDIRECT_URI` when set, so one environment configures both sides.
//! The default secret `mock-only-value` is not a credential. Test-only: never
//! point production at this provider.

#[path = "../tests/common/oidc_mock.rs"]
mod oidc_mock;

use oidc_mock::{MockConfig, MockOidc};

const ADDR: &str = "127.0.0.1:7800";
const ISSUER: &str = "http://localhost:7800";

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let cfg = MockConfig {
        client_id: env_or("Z8_OIDC_CLIENT_ID", "test-client"),
        client_secret: env_or("Z8_OIDC_CLIENT_SECRET", "mock-only-value"),
        redirect_uri: env_or(
            "Z8_OIDC_REDIRECT_URI",
            "http://localhost:5173/auth/oidc/callback",
        ),
    };
    let listener = tokio::net::TcpListener::bind(ADDR).await?;
    println!("Generating an ephemeral RSA signing key...");
    let redirect_uri = cfg.redirect_uri.clone();
    let _mock = MockOidc::start(listener, ISSUER.to_owned(), cfg).await;
    println!("Mock OIDC provider ready");
    println!("  issuer:       {ISSUER}");
    println!("  callback:     {redirect_uri}");
    println!("Set Z8_OIDC_ISSUER={ISSUER} for z8run. Press Ctrl-C to stop.");
    tokio::signal::ctrl_c().await
}
