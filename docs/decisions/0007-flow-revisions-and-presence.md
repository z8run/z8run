# 0007: Flow revisions and editor presence

Status: proposed

## Context

- `Flow.version` is the semantic flow version, not a concurrency token (`crates/z8run-core/src/flow.rs:125`). Flow writes previously used workspace-scoped upserts without a revision check (`crates/z8run-storage/src/repository.rs:351`, `sqlite.rs:125`, `postgres.rs:116`).
- The editor already uses the authenticated `/ws/engine` connection for workspace-scoped events (`crates/z8run-api/src/ws.rs:248`), but it had no collaboration presence; the new in-memory hub tracks entries and joins at `crates/z8run-api/src/presence.rs:29,47`.
- Multi-replica execution uses PostgreSQL coordination only when enabled under [ADR 0003](0003-kubernetes-helm-deployment.md); SQLite remains single-process.

## Decision

- Add `flows.revision`, initialized to 1, as a concurrency token separate from semantic `version`. Every successful save increments it.
- Require `expected_revision` on `PUT /api/v1/flows/{id}`. A stale write returns HTTP 409 with the current revision and last editor; a successful write returns the new revision.
- Store `updated_by` as a nullable foreign key to `users`, set from the authenticated session on successful edits, and clear it when that user is deleted.
- Return revision and last-editor metadata in flow detail and list responses. The editor may reload and discard its local canvas or explicitly overwrite using the latest revision.
- Add `presence.join` and `presence.leave` messages to the existing authenticated WebSocket. The server validates each flow against the session workspace and broadcasts `flow_presence` with usernames only to that workspace.
- Keep the in-memory hub as the local WebSocket broadcast path. PostgreSQL stores shared presence with a 15-second heartbeat TTL and `LISTEN/NOTIFY` refreshes other replicas. Join, leave, heartbeat, and pruning update shared state; SQLite remains process-local. Presence is advisory and never an authorization signal.
- Security review required: presence reveals workspace usernames; only live members can join a flow or receive its updates.

## Consequences

- This is a breaking API change for clients that save flows: they must read and send `expected_revision`; stale saves must handle HTTP 409.
- Existing flows begin at revision 1. Existing rows retain no last-editor attribution until the next successful save; deleting a user clears their `updated_by` references.
- Presence is shared across PostgreSQL-backed replicas and local to a SQLite process. Socket cleanup handles normal disconnects; TTL pruning removes crashed connections. Only current workspace membership authorizes access.
