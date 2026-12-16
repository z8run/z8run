# z8run agent guide

This file is canonical. `CLAUDE.md` points here.

## Product boundary

- Keep z8run a standalone SaaS product. Integrations use generic plugins and connectors; future local-environment integrations remain roadmap-only.
- Do not fold z8run into a unified App Builder or describe proposed SaaS behavior as shipped.

## Start each task here

1. Read `docs/status.md` for current facts.
2. Read the relevant accepted or proposed ADR and verified knowledge. For connector changes, read `docs/integration/CONNECTOR_CONTRACT.md` too.
3. Check the owning code and its callers. Follow the nearest existing convention; keep changes limited to the task.

## Code map

- `crates/z8run-core`: flow model, graph execution, built-in nodes.
- `crates/z8run-storage`: repository traits and SQLite/PostgreSQL implementations; migrations are versioned in `crates/z8run-storage/src/migration.rs`.
- `crates/z8run-runtime`: plugin registry, WASM sandbox, plugin execution.
- `crates/z8run-api`: HTTP/WebSocket routes, auth, API state.
- `bins/z8run-cli`: CLI commands and server startup.
- `frontend`: React/Vite editor.

## Change planning

- Trace each changed symbol to its callers, persisted data, exports, and user-visible behavior before editing.
- Keep public API changes deliberate. Update every direct caller and assertion that depends on changed behavior.
- Prefer the existing abstraction and dependencies. Do not add wrappers, fallbacks, configuration, or dependencies without a current need.
- Keep changes scoped to the request; do not reformat or rewrite adjacent code.
- For non-trivial behavior, add a focused test for a consumer-visible outcome. Do not test implementation wiring or source text.
- For documentation-only work, validate links and source anchors; do not run builds or migrations.

## Engineering and security

- Reuse local types and conventions. Before storage changes, check both SQLite and PostgreSQL implementations and their tests.
- Treat authentication, authorization, workspace isolation, vault access, plugin I/O, and connector ingress as security-sensitive. Flag them for security review; do not infer isolation from an ID or UI filter.
- The current hook is synchronous; unapproved WASM plugins have no host I/O, while approved plugins receive only `z8.http_fetch` to declared hosts with credentials injected host-side. Confirm `docs/knowledge/PLUGIN_RUNTIME.md` before relying on either behavior.
- Never read, print, echo, or copy `.env*`, private keys, JWT/vault secrets, or vault data. Do not put secrets in examples, logs, or tests.
- Use a disposable database for local verification. Never run destructive checks against user or production data.
- z8run migrations are versioned in `crates/z8run-storage/src/migration.rs`; follow this repository's migration path and local error-handling conventions.
- Keep validation and authorization at trust boundaries. Avoid adding fallback behavior that hides errors or weakens tenant scoping.

## Layer notes

- In `z8run-api`, check route authorization, request limits, response semantics, and every caller affected by a route change.
- In `z8run-storage`, keep repository contracts and SQLite/PostgreSQL behavior aligned; update the versioned migration path when schema changes.
- In `z8run-runtime`, treat manifest declarations and actual sandbox capabilities separately. Preserve fuel, memory, timeout, and cancellation limits.
- In `z8run-core`, preserve graph and node semantics across triggers, execution state, and serialized flows.
- In `frontend`, use existing React/Vite patterns and accessible controls; avoid adding a second component or styling convention.
- In `z8run-cli`, keep startup and operator commands consistent with the API/runtime lifecycle.

## Cross-product work

- Treat `docs/integration/` as the only authority for connector wire details; update it when the agreed contract changes.
- A connector proposal is not an implemented feature. Check its status and current-source evidence before claiming support.
- Derive tenant and workspace authorization from trusted server-side bindings, not request-body identifiers or editor state.
- Keep service credentials host-resolved and scoped. Never put database credentials, browser cookies, or user tokens into a flow.

## Completion

- Run the narrow check after the final edit; include named edge cases when the task specifies them.
- Report exact checks and results. Name unverified behavior and material risks; never claim a proposal or unrun check is complete.

## Checks

Use the smallest check that covers the change:

- `make check` runs Rust formatting, Clippy, and frontend checks.
- Target Rust tests: `cargo test -p <crate> <filter>`.
- Target UI tests: `cd frontend && npm run test -- <filter>`.
- Use `make ci` only when the change warrants the full build and test pipeline.

Do not run migrations, production workflows, or broad tests just for documentation edits. Report checks actually run and any relevant risk.

## Documentation

- Record lasting product choices in `docs/decisions/` as ADRs; keep proposed decisions labeled proposed until accepted.
- Keep cross-product wire behavior in `docs/integration/`, source-backed current behavior in `docs/knowledge/`, and present facts in `docs/status.md`.
- Update status only with facts. Do not turn a roadmap into an implementation claim.
