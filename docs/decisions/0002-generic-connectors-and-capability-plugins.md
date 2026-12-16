# 0002: Capability-based plugins and generic connectors

Status: proposed

## Context

Integrations should work across product boundaries without turning z8run into an execution subsystem owned by a unified App Builder. WASM plugins require explicit, enforced capabilities before host I/O. The roadmap targets future integrations with local-environment services through generic plugin and connector extension points; no such integration is currently shipped.

z8run owns flows, immutable deployment revisions, runs, workspace authorization, the vault, and plugin capabilities. External systems own their source data and are not authorized by a binding or payload alone.

## Decision

- Keep z8run standalone; integrations do not merge product identity or authorization.
- Maintain a generic plugin system for arbitrary integrations; do not bind it to one first-party connector.
- Plugins declare allowed HTTP hosts, named host-side credentials, and inbound event types. Capability requests require operator approval at install or update; approval pins the manifest and WASM module by SHA-256.
- Plugin code never receives credential values. Approved plugins get only `z8.http_fetch`, restricted to declared hosts and credentials and mediated by the strict egress client. Databases, SMTP, and MQTT remain built-in-node responsibilities.
- Use connector-agnostic `integration_*` storage and signed envelope-v2 ingress. Connector specs and event declarations use generic registration paths.
- One external account maps to one workspace per connector. Bindings use `(connector, external_account_id, source_kind, source_ref)` and pin immutable deployment revisions.
- Derive tenant and workspace authorization from the server-side binding; never trust identifiers in event payloads or flow input.
- Local-environment integrations are roadmap-only. Do not describe them as implemented or shipped.
- Third-party plugin release requires publisher signatures, revocation, and audit controls.

## Consequences

- Installed plugins that request capabilities require `z8run plugin approve` after review; approved host I/O remains limited to the declared import and capability set.
- The generic connector boundary is implemented in z8run; no specific external connector or local-environment integration is currently shipped.
- High-availability execution and third-party plugin governance remain release gates for broader production use.
- This ADR remains proposed; current implementation facts and roadmap items are tracked separately in [status](../status.md).
