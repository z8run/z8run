# 0009: OpenAPI operation node and workspace spec library

Status: proposed

## Context

- Workspace routes authenticate the session and re-check live membership before they attach a trusted `WorkspaceContext` (`crates/z8run-api/src/workspace.rs:44-83`). Editor mutations use `WorkspaceContext::require_editor` (`workspace.rs:36`).
- Flow compilation resolves `vault:` references in node configuration against the active workspace (`crates/z8run-api/src/routes.rs:1151`). OpenAPI calls use the shared no-redirect egress client (`crates/z8run-core/src/egress.rs:434`), which checks destinations and caps response bodies (`egress.rs:343-407).
- Existing nodes resolve message templates through `resolve_template_value` (`crates/z8run-core/src/utils/node_helpers.rs:253`). Storage migrations are versioned; V14 adds the workspace OpenAPI table (`crates/z8run-storage/src/migration.rs:1658`).
- OpenAPI specifications can describe request paths and authentication, but remote `$ref` fetching and generated client code would introduce nondeterministic network access and a larger runtime surface.

- OpenAPI JSON is parsed without network access (`crates/z8run-core/src/openapi.rs:190`), and runtime calls use the operation snapshot (`crates/z8run-core/src/nodes/openapi.rs:23`). Workspace routes are mounted behind live session and membership middleware (`crates/z8run-api/src/routes.rs:30,45-51`).

## Decision

- Add a workspace-scoped OpenAPI spec library in storage migration V14. Editors may create and delete specs; any current workspace member may list specs and read their operations. Every query includes the active workspace ID from server-side middleware.
- Accept JSON only and require an `openapi` version beginning with `3.0.` or `3.1.`. Limit spec uploads to 2 MiB and parsed operations to 2,000. Limit each parameter list and merged operation to 200 parameters, total materialized parameter instances to 20,000, and estimated parser expansion to 8 MiB. Return parser failures as 422 responses; do not fetch remote references.
- Resolve one level of supported local references for parameters, request bodies, and schemas. Merge path-level parameters with operation-level parameters by `(name, location)`, with the operation-level entry taking precedence. Ignore cookie parameters.
- Add an `openapi` node that stores an operation snapshot (`operationId`, method, path, parameter names/locations/required flags, and whether the operation has a body). The node never reads the mutable spec library at execution time, so existing flow revisions remain unchanged when a library spec is edited or deleted.
- Resolve path, query, and header parameter values from the configured `params` object using the existing template helper. Require an HTTP(S) base URL without userinfo, query, or fragment. URL-encode path parameter values and reject any final `.` or `..` path segment; read optional JSON request bodies from `bodyPath` (`""` sends none; `"."` uses the whole payload).
- Support only no auth, bearer, API-key header, and API-key query auth. Persistent credentials are workspace vault references; raw tokens in saved MCP or OpenAPI node configs are rejected. OAuth2 flows and credential discovery are not implemented.
- Send requests through the shared no-redirect egress client. Return 2xx responses on `output`; non-2xx responses and transport/configuration errors go to `error`. Expose only response headers `content-type`, `etag`, and `location`.
- Security review required: the node sends workspace-configured HTTP requests and handles vault credentials. It must not fetch remote `$ref` values, log secrets or full request URLs, or follow redirects that could forward credentials.

## Consequences

- Operators must add private or in-cluster API hosts to `Z8_EGRESS_ALLOW`; no OpenAPI-specific egress exception is added.
- Specs and selected operations are workspace-scoped for authoring. Deployed flows remain deterministic because each node stores its operation snapshot; updating a library spec does not update existing nodes.
- YAML, OpenAPI 2.0, remote `$ref` resolution, client code generation, OAuth2, redirects, and response headers outside the allowlist are unsupported. Convert YAML to JSON before importing a spec; a 3xx response is returned on the `error` port.
- Large specifications are limited to 2 MiB and 2,000 parsed operations; parser expansion is additionally capped by parameter count and estimated materialized size. The feature remains a generic HTTP/OpenAPI client, not a first-party connector or a replacement for the plugin and connector boundaries.
