# 0004: OIDC groups claim and login modes

Status: proposed

## Context

- OIDC login exists (ADR 0001): PKCE S256, nonce, one-use attempts, identities keyed `(issuer, subject)` in `oidc_identities` (`crates/z8run-api/src/oidc.rs`, `crates/z8run-api/src/auth.rs`). Scopes were fixed to `openid email` and the verified identity carried only `issuer`, `subject`, `email` (`OidcIdentity`).
- There was no way to receive IdP groups, to turn off local passwords, or to rename the login button (hard-coded in `frontend/src/features/auth/LoginPage.tsx`).
- `GET /auth/providers` returned only `{ "oidc_enabled": bool }`.
- Keycloak exposes groups through a "Group Membership" protocol mapper that must have "Add to ID token" on; it rejects unknown requested scopes. Group-to-role mapping is a separate decision (ADR 0005).

## Decision

- Groups are read only from the ID token after the library verified signature, issuer, audience, expiry and nonce: the payload of that same token is decoded for the configured claim (`Z8_OIDC_GROUPS_CLAIM`, default `groups`). No second trust path, no userinfo call, IdP access tokens never authorize z8run APIs.
- Accepted claim shapes: array of strings or one string. Entries are 1-256 characters, deduplicated, sorted, at most 256 kept. Any other shape yields an empty list and a warning.
- Groups are stored as a last-seen snapshot on the identity (`oidc_identities.groups_json`, `groups_updated_at`, migration V10) on every OIDC login and link, and read back with `get_oidc_groups`. They have no effect by themselves; ADR 0005 uses them for role mapping.
- Extra scopes are configurable (`Z8_OIDC_SCOPES`, at most 10, `^[A-Za-z0-9_:.\-/]{1,64}$`) because some IdPs reject unknown scopes; none are requested by default beyond `openid email`.
- `Z8_OIDC_ONLY=1|true|yes` disables `POST /auth/login` and `POST /auth/register` (403 `Password sign-in is disabled; use single sign-on`). Startup fails if it is set without complete OIDC configuration. There is no break-glass bypass: operators recover by unsetting the variable and restarting.
- `Z8_OIDC_BUTTON_LABEL` (1-64 characters, default `Continue with single sign-on`) sets the button text.
- `GET /auth/providers` returns `{ "oidc_enabled", "local_enabled", "oidc_button_label" }` (`local_enabled = !(oidc_enabled && only)`); the login page hides the password form and register link, and the register page shows a notice, when `local_enabled` is false.
- Helm values `oidc.only`, `oidc.buttonLabel`, `oidc.scopes`, `oidc.groupsClaim` map to these variables.

## Consequences

- Keycloak operators add a Group Membership mapper with "Add to ID token" on (full path off recommended) and, if they use a custom claim name, set `Z8_OIDC_GROUPS_CLAIM`.
- Existing sessions keep working after enabling OIDC-only; only new password sign-ins and registrations are refused. Pre-existing local-only users cannot sign in until they link an identity beforehand or the mode is unset.
- Group snapshots are as fresh as the user's last OIDC login; nothing acts on them yet.
- Not shipped here: group-to-workspace-role mapping (ADR 0005), per-provider multi-IdP, token refresh, back-channel logout.
