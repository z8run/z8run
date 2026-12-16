# 0006: Workspace member list and invite links

Status: proposed

## Context

- Members could only be added by an owner who knew an existing user's email (`add_member`, `crates/z8run-api/src/workspace.rs`); there was no members list.
- ADR 0005 added `workspace_members.source` (`manual|oidc_group`). Workspace access is re-read live per request by `workspace_middleware`.
- The OIDC `return_to` whitelist (`safe_oidc_return_to`, `crates/z8run-api/src/auth.rs`) only allowed `/` and `/flow/{uuid}`.

## Decision

- Migration V12 adds `workspace_invites (token_hash UNIQUE, invited_email?, role editor|viewer, max_uses?, uses_count, expires_at, revoked_at?)`.
- Invite tokens are bearer secrets: `z8inv_` + 43 base64url characters from 32 OS-random bytes. Only `hex(sha256(token))` is stored; the token and URL are returned once at creation and never logged.
- Defaults: 7-day expiry (1 to 720 hours), single use (1 to 1000). Unlimited uses require no email pin. An email pin is matched case-insensitively against the accepting user's account email.
- Roles are `editor|viewer` only; ownership is never granted by an invite.
- Acceptance is one transaction (`FOR UPDATE` on PostgreSQL, `BEGIN IMMEDIATE` on SQLite) that re-validates the invite, inserts a `manual` membership and increments `uses_count`. An existing member gets 409 and consumes no use.
- Unknown, malformed, expired, revoked and exhausted invites all return the same 404 `Invite is invalid or expired`, so the endpoint is not an oracle. An email mismatch returns 403.
- API: `GET /api/v1/workspaces/{id}/members` (any member; non-member 404); owner-only `GET|POST /api/v1/workspaces/{id}/invites` and `DELETE /api/v1/workspaces/{id}/invites/{invite_id}`; session-only `GET /api/v1/invites/{token}` (preview) and `POST /api/v1/invites/{token}/accept`.
- Invite links do not create accounts: the invitee still registers or signs in (including SSO; `return_to` now also accepts a well-formed `/invite/{token}`). The UI reuses the existing `return_to` login redirect, then switches to the joined workspace.
- Webhook URLs stay `/hook/{flow_id}` and routes keep the session-claimed workspace. UUID routes plus server-side workspace resolution already isolate tenants; a workspace slug in URLs would leak tenant names and break deployed hooks. The blueprint's `/api/v1/w/{slug}` prefix is not adopted.

## Consequences

- Anyone holding a live link can join until it expires, is revoked or is used up; owners should prefer an email pin and a single use for sensitive workspaces.
- Revoking an invite does not remove members who already joined; use member removal.
- A manually removed member can rejoin only with a new valid invite.
- Not shipped: invite emails (links are shared out of band), per-invite rate limiting beyond the global API limiter, invite-based owner grants.
- Security review required: authorization, workspace isolation and a new bearer-credential path.
