# 0010: Resonate durable-promise bridge

Status: proposed

## Context

- z8run needs durable promise invocation and settlement without embedding Resonate storage, worker code, or bearer secrets in flow snapshots.
- The supported server contract is Resonate v0.9.8's versioned `POST /` envelope protocol (`promise.create`, `promise.get`, `promise.settle`), not the older REST examples.
- Flows are workspace-scoped; outbound requests use the API-owned egress client and vault credentials are resolved for the active workspace.
- A callback must not let its request body select a workspace, server URL, or credential. A valid HMAC alone is insufficient without timestamp freshness and one-time nonce storage.

## Decision

- Add the `resonate` node as a gateway-backed executor registered by the API after ordinary built-ins. Core owns the protocol-neutral node contract; the API adapter owns storage, vault access, and HTTP transport.
- Pin the wire envelope version to `2026-04-01`. Invoke IDs are derived from trusted workspace, flow, trace, and node IDs. Parameters are JSON encoded into the Resonate `param.data` field; target selection uses `poll://any@<group>`.
- Store promise bindings in migration V17 under `(workspace_id, promise_id)`, including the server origin and vault key name but never its plaintext value. Repeated IDs must match their original request data. Resolve only a promise binding owned by the current workspace and flow; child approvals must be registered under their parent and the same flow namespace.
- Reconcile an ambiguous create or settlement using the same promise ID. Never retry with a new ID. Settlement reserves one `(state, value hash)`; an identical repeat is idempotent and a different settlement conflicts.
- Use no-redirect outbound HTTP, workspace-vault-only credentials, bounded requests/responses, and sanitized errors. Callback routes accept only replay-protected HMAC over `timestamp LF nonce LF raw_body`, with a five-minute window; consume each nonce once before callback side effects. Resolve paths must be reachable from a webhook trigger configured with this auth mode and a non-reserved workspace vault key.
- Add an optional single-replica Helm companion, disabled by default. Operators supply a dedicated PostgreSQL URL Secret and a public-key Secret; the chart exposes only internal HTTP and metrics Services. Resonate workers and user functions remain external.

## Consequences

- Operators must allowlist the Resonate hostname in z8run egress policy and supply the server's bearer credential through the workspace vault.
- The chart does not install PostgreSQL or provision secrets. It does not package a user's SWE worker. Python SDK interoperability is not assumed.
- SQLite supports one z8run process; shared multi-replica operation continues to require the existing PostgreSQL cluster mode.
- Fake-server contract tests do not establish compatibility with an operator's live Resonate deployment. A disposable v0.9.8 server smoke remains separate operational evidence.
