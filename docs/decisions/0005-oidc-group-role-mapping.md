# 0005: OIDC group to workspace role mapping

Status: proposed

## Context

- Workspaces have roles `owner|editor|viewer` (`crates/z8run-storage/src/repository.rs`), checked live per request by `workspace_middleware` (`crates/z8run-api/src/workspace.rs`). Members were only added manually by an owner.
- ADR 0004 stores the last-seen verified IdP groups per identity (`oidc_identities.groups_json`) but nothing used them.
- Sessions last 24 hours (`Max-Age=86400`, `crates/z8run-api/src/auth.rs`).

## Decision

- Roles stay `owner|editor|viewer`. Blueprint names (admin/developer) are not adopted: renaming would break stored data, JWT checks and the UI.
- Migration V11 adds `workspace_members.source` (`manual|oidc_group`, existing rows `manual`) and `workspace_group_mappings (workspace_id, oidc_group, role editor|viewer)` with `UNIQUE (workspace_id, oidc_group)`.
- A mapping can grant only `editor` or `viewer`; ownership is always manual. The API rejects `owner`, and the schema `CHECK` refuses it.
- Reconciliation: the desired role per workspace is the highest mapped role (`editor` > `viewer`) over the user's groups. `manual` memberships (any role) are never changed or deleted; `oidc_group` memberships are created, re-roled or deleted to match. The rule is one pure planner shared by SQLite and PostgreSQL, applied in one transaction.
- Reconciliation runs at OIDC login (user scope, using the groups just verified) and after every mapping create/delete (workspace scope, using each identity's last-seen groups).
- Owner-only API: `GET|POST /api/v1/workspaces/{id}/group-mappings`, `DELETE /api/v1/workspaces/{id}/group-mappings/{mapping_id}` (duplicate group 409, unknown mapping 404, invalid role 4xx). UI: `/workspace/settings`.
- Removing a group-sourced member by hand works, but they return at the next login or mapping change while still mapped.

## Consequences

- Revoking access in the IdP takes effect in z8run only at the user's next OIDC login or a mapping change; an existing session may keep group-granted access up to 24 hours. Accepted risk, bounded by the session lifetime.
- Deleting a mapping revokes the group-sourced access of affected users immediately, because membership is re-read per request.
- Group names are case-sensitive exact matches; Keycloak full-path groups must be mapped with the path.
- Not shipped: invites and members list (later slice), group-to-owner mapping, SCIM, per-flow permissions.
- Security review required: authorization and workspace isolation change.
