# Status

## Now

- z8run remains a standalone product. ADR 0001 covers identity; proposed ADR 0002 covers generic plugins and connectors. The roadmap targets future local-environment integrations; none are shipped.
- Workspace tenancy and role-checked flow/vault authorization are implemented.
- Local-password authentication remains available; optional OIDC sign-in and explicit account linking are implemented.
- z8run implements immutable deployment bindings, generic signed durable connector ingress and run processing, and workspace-scoped run status.
- [ADR 0001](decisions/0001-identity-oauth-oidc.md) (identity) and [ADR 0002](decisions/0002-generic-connectors-and-capability-plugins.md) (plugins and connectors) remain proposed and have not been accepted.
- Flow editor saves use optimistic revisions; editor presence is per-process and advisory ([ADR 0007](decisions/0007-flow-revisions-and-presence.md), proposed).
- Existing databases at the pre-generic connector schema are not automatically converted and may need an explicit manual reset or migration. z8run does not delete database files or data automatically.

## Log

- 2026-12-10 — Added the z8run documentation and agent harness. Verified local links, source anchors, skill/symlink targets, and `.gitignore` rule text; no product behavior changed.
- 2026-12-10 — Implemented workspace tenancy/authorization and optional OIDC login/linking (Stage 1).
- 2026-12-11 — Added approval-pinned plugin capabilities and generic connector ingress on the z8run side. External integrations remain deployment-specific and are not claimed as shipped product features.
- 2026-12-16 — Added the Helm chart (`deploy/helm/z8run`), `GET /api/v1/ready`, and a UI-embedding image with UID 10001 ([ADR 0003](decisions/0003-kubernetes-helm-deployment.md), proposed). Checks: fmt, clippy, storage ping and API readiness tests, docker build, helm lint/template and kubeconform.
- 2026-12-16 — Updated Rust dependencies for current RustSec advisories, moved SQLx to 0.9 and raised the declared MSRV to 1.94; refreshed frontend dependencies and selected the AWS-LC JWT backend. Checks: fmt/clippy/audit, storage SQLite and PostgreSQL, OIDC/readiness/group-mapping/invite API tests, core database and runtime host HTTP, CLI, frontend check/test/build/npm audit, Docker build/readiness/embedded UI.
- 2026-12-16 — OIDC login now captures the verified ID-token groups claim (migration V10), supports `Z8_OIDC_ONLY` (local login/registration disabled), `Z8_OIDC_SCOPES`, `Z8_OIDC_GROUPS_CLAIM` and `Z8_OIDC_BUTTON_LABEL`; `/auth/providers` adds `local_enabled` and `oidc_button_label` ([ADR 0004](decisions/0004-oidc-groups-and-login-modes.md), proposed). Checks: fmt, clippy, OIDC unit and integration tests, storage tests (SQLite and PostgreSQL), frontend check/test/build, helm lint/template.
- 2026-12-16 — OIDC groups can now be mapped to workspace `editor`/`viewer` roles by workspace owners (migration V11, group-mapping API, `/workspace/settings`); reconciled at OIDC login and on mapping changes, manual memberships never touched ([ADR 0005](decisions/0005-oidc-group-role-mapping.md), proposed). Checks: fmt, clippy, storage reconciliation tests (SQLite and PostgreSQL), group-mapping API test, frontend check/test/build.
- 2026-12-16 — Added the workspace members list and shareable invite links (migration V12, owner-only invite API, `/invite/{token}` acceptance page, members and invites sections in `/workspace/settings`); SSO `return_to` accepts invite links ([ADR 0006](decisions/0006-workspace-invitations.md), proposed). Checks: fmt, clippy, storage invite tests (SQLite and PostgreSQL), workspace-invites API test, frontend check/test/build.
- 2026-12-17 — Added flow save revisions (V13), stale-save conflict handling, and per-process editor presence ([ADR 0007](decisions/0007-flow-revisions-and-presence.md), proposed). Checks: Rust fmt and Clippy (passed; Cargo emitted 9 unused manifest/dependency warnings); SQLite and disposable PostgreSQL revision tests; `workspace_auth`, `binding_api`, presence, and PostgreSQL-backed `hook_security`; frontend check, `flowStore` and validation tests, and build; two-editor browser smoke for presence, stale-save conflict, overwrite, and reload.
