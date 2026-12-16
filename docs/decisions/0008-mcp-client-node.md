# 0008: MCP client node and tool inspector

Status: proposed

## Context

- The existing HTTP Request node resolves payload templates with the shared helper (`crates/z8run-core/src/nodes/http_request.rs:81`, `crates/z8run-core/src/utils/node_helpers.rs:240`) and sends requests through the shared egress client (`crates/z8run-core/src/egress.rs:343-407`). Egress checks schemes, DNS results, redirect hops, and response-size limits (`egress.rs:9-14`).
- Flow configuration resolves `vault:` references against the active workspace before execution (`crates/z8run-api/src/routes.rs:773`); flow save and import reject raw MCP bearer values (`routes.rs:282,373,1984`). Workspace-scoped routes run behind JWT and live-membership middleware (`routes.rs:28-30`); editors and owners are distinguished by `WorkspaceContext::require_editor` (`crates/z8run-api/src/workspace.rs:36`).
- The [MCP Streamable HTTP transport](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports) supports JSON and SSE responses, initialization, optional session IDs, and protocol-version headers.
- Tool metadata and calls follow `tools/list` and `tools/call` ([MCP tools specification](https://modelcontextprotocol.io/specification/2025-11-25/server/tools)). MCP tools are remote operations and may have side effects.

## Decision

- Add a built-in MCP Tool node using Streamable HTTP only. Do not spawn stdio servers or add `rmcp`; the server owns outbound HTTP through z8run's egress client and the workspace vault.
- Request the latest supported protocol version (`2025-11-25`); accept compatible server versions `2025-11-25`, `2025-06-18`, and `2025-03-26`. Send `notifications/initialized` before `tools/list` or `tools/call`.
- Support JSON and SSE replies, including interleaved notifications. A response must match its JSON-RPC request ID. Server-initiated requests, GET streams, sampling, elicitation, prompts, and resources are unsupported.
- Preserve `MCP-Session-Id` and `MCP-Protocol-Version` on subsequent requests. Close sessions best-effort with DELETE; when a session request returns HTTP 404, reinitialize and retry the operation once, as required by the current transport spec.
- Follow `tools/list` cursors for at most 10 pages, at most 1000 tools, and at most 1 MiB of total response data. Apply the configured timeout to each HTTP request and the inspector's 15-second limit to the complete discovery operation.
- Add editor/owner-only `POST /api/v1/mcp/tools` for discovery. It may resolve a workspace `vault:` bearer-token reference, returns tool definitions only, and never invokes a tool.
- Bound inspector discovery to four concurrent requests per API process; excess requests return HTTP 429.
- Persistent node configs accept bearerToken only as a workspace `vault:<key>` reference; the inspector resolves its request token without storing it.
- Node calls use the configured egress policy, reject credentials embedded in endpoint URLs, send bearer tokens only in the Authorization header, and never log or return the configured token. Transport, timeout, HTTP, JSON-RPC, and protocol failures go to the node's `error` port. An MCP result with `isError: true` also goes to `error` while preserving the tool result fields.
- Keep editor-side tool metadata in memory. Persist the selected tool name and argument object in the flow; resolve `{path}` templates in argument values at execution time.
- Security review required: a flow can invoke remote MCP tools and their side effects. Only live workspace editors can use the inspector; outbound destinations remain governed by the existing egress policy.

## Consequences

- Operators must configure `Z8_EGRESS_ALLOW` for private or in-cluster MCP servers; no egress exceptions are added by this feature.
- The inspector is a discovery aid, not an approval or execution sandbox. Users must review a server's tool descriptions and flow wiring before running it.
- The client is intentionally limited to one request/response session per operation, with 10 pages, 1000 tools, and 1 MiB of tool-list response data. At most four inspector requests run concurrently per process; excess requests receive 429. Long-lived server push, session reuse across runs, and non-HTTP transports are not implemented.
- The generic plugin and connector boundaries are unchanged; this is a built-in node that uses the same host-controlled egress and workspace-scoped vault.
