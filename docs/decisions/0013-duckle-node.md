# 0013: Duckle pipeline execution node

Status: proposed

## Context

- Duckle documents a synchronous `POST /api/run` endpoint taking `{ "file": "pipelines/<id>.json", "params": { ... } }` with bearer authentication. The response may use HTTP 200 while reporting `status: "error"` or `"cancelled"`; callers must inspect the body. The endpoint returns no run ID to poll. Source: [Duckle CI/CD and External Orchestrators](https://github.com/slothflowlabs/duckle/blob/main/docs/current/ci-and-orchestration.md).
- z8run already has a shared egress client with destination policy, response-size limits, and a no-redirect variant (`crates/z8run-core/src/egress.rs`). Flow compilation resolves `vault:` references in the active workspace (`crates/z8run-api/src/routes.rs`).
- A timeout cannot establish whether Duckle started or finished the pipeline. Retrying with no idempotency key could repeat external side effects.

## Decision

- Add a `duckle` node that invokes only `POST /api/run`. It does not deploy, edit, poll, or schedule Duckle pipelines.
- Configure an HTTP(S) origin, a workspace-vault `bearerToken`, a single `.json` file directly under `pipelines/`, a JSON `params` object with normal input templates, and `timeoutMs` from 1 through 300,000 (default 30,000). Reject URL userinfo, path, query, and fragment; reject absolute and traversing file paths.
- Resolve the bearer reference from the flow's trusted workspace during compilation. Saved flow/job snapshots retain only the `vault:` reference. Missing credentials remain unresolved and fail closed; raw tokens and reserved integration vault references are rejected at the API boundary.
- Send only the configured `file` and templated `params`, using workspace-vault bearer auth and the no-redirect egress client. Egress response limits continue to use `Z8_EGRESS_MAX_RESPONSE_BYTES` (10 MiB by default); no node-specific egress exception is added.
- Route a valid response with `status: "ok"` to `output`. Route non-2xx responses, malformed bodies, transport errors, and HTTP 200 responses with `status: "error"` or `"cancelled"` to `error`. A timeout is marked `state: "indeterminate"`; the node never retries automatically.

## Consequences

- Operators must allow private or in-cluster Duckle origins through `Z8_EGRESS_ALLOW`; HTTPS is recommended for bearer credentials.
- A timeout may leave an external pipeline running or completed without a recorded result. Flow-job lease recovery also treats uncertain side effects as indeterminate rather than replaying the run.
- This node is an outbound API client, not a first-party Duckle service or generic connector. Duckle deployment and pipeline management remain external responsibilities.
- The documented API is synchronous; asynchronous submission, polling, and idempotency are unsupported.
