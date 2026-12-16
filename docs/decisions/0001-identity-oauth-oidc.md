# 0001: Identity — local accounts with OAuth 2.0 / OIDC sign-in

Status: proposed

## Context

z8run issues local password/JWT sessions and supports optional single-provider OIDC. OIDC is configured with `Z8_OIDC_ISSUER`, `Z8_OIDC_CLIENT_ID`, `Z8_OIDC_CLIENT_SECRET`, and `Z8_OIDC_REDIRECT_URI`; the redirect URI must equal `Z8_PUBLIC_BASE_URL/auth/oidc/callback` (`crates/z8run-api/src/oidc.rs`). Login uses the OAuth 2.0 authorization-code flow with PKCE S256, a nonce, and a state cookie. The callback issues a z8run session rather than using the IdP token to authorize z8run APIs (`crates/z8run-api/src/auth.rs::oidc_callback_inner` → `issue_session`).

z8run remains a standalone product with its own users, workspaces, memberships, roles, and authorization boundary.

## Decision

- z8run owns users, workspaces, memberships, and roles.
- OIDC over OAuth 2.0 authorization code with PKCE is the only external login protocol.
- Map external identities by `(issuer, sub)`.
- A verified-email collision requires an authenticated explicit link; never link accounts by email alone.
- IdP access tokens do not authorize z8run APIs; z8run-issued sessions do.
- Workspace membership is the only authorization source.
- Broker SAML through the IdP into OIDC rather than adding SAML login to z8run.
- Future integrations may link to z8run flows, but z8run sessions and workspace membership remain the only authorization boundary.
- Keep z8run's product identity and authorization independent of the office products it connects to.

## Consequences

- The configured provider limit is one. OIDC login and explicit linking are implemented as recorded in [status](../status.md).
- This ADR remains proposed; implementation facts do not imply the decision has been accepted.
