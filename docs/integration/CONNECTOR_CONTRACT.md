# Generic connector contract

Governing ADRs: [0002](../decisions/0002-generic-connectors-and-capability-plugins.md), [0001](../decisions/0001-identity-oauth-oidc.md) (identity)

Status: z8run implements generic connector bindings, signed envelope-v2 ingress, durable run processing, and workspace-scoped run status. No product-specific connector or local-environment integration is shipped. Future local-environment integrations remain roadmap-only.

## Ownership and registration

z8run owns workspaces, flows, immutable deployment revisions, integration keys, receipts, runs, and the vault. A connector owns its upstream data model, event production, payload privacy, and retry sender. Connector-specific semantics do not become built-in product behavior by appearing in an event payload.

Connectors are registered as a `ConnectorSpec`; plugin manifests may declare inbound event types, source kinds, and the exact subject fields accepted for each event. The binding maps `(connector, external_account_id, source_kind, source_ref)` to a workspace and pinned `(flow_id, deployment_revision_id)`. Ingress derives workspace and account authorization from that server-side binding, never from request data.

The roadmap targets future integrations with local-environment services through these generic extension points. No local-environment connector is implemented or selected by this contract.

## Binding API

Workspace owners provision a binding through `POST /api/v1/integrations/connectors/{connector}/bindings` with `external_account_id`, `source: {kind, ref}`, `flow_id`, and `deployment_revision_id`:

```json
{"external_account_id":"account-1","source":{"kind":"queue","ref":"source-1"},"flow_id":"<flow UUID>","deployment_revision_id":"<revision UUID>"}
```

The server validates the registered connector and source kind, workspace ownership, flow, and pinned revision. The response is `201` with `z8_binding_id`, `key_id`, and a generated `secret`; it is `no-store`, and the secret is shown only once. Provisioning requires an owner and an allowed public base URL.

- Rotate a key with `POST /api/v1/integrations/connectors/{connector}/bindings/{z8_binding_id}/rotate`.
- Retire a key with `DELETE /api/v1/integrations/connectors/{connector}/bindings/{z8_binding_id}/keys/{key_id}`.
- Disable a binding with `DELETE /api/v1/integrations/connectors/{connector}/bindings/{z8_binding_id}`.

Rotation returns the new key secret once. An external account maps to one workspace per connector. A binding remains pinned to its deployment revision after redeployment; changing source or revision requires a new binding.

## Signed event envelope v2

Ingress accepts an event only when its type, source kind, and subject fields match the connector declaration and its source reference matches the binding:

```json
{"schema_version":2,"event_id":"event-1","type":"record.created","occurred_at":"2026-01-01T00:00:00Z","source":{"kind":"queue","ref":"source-1"},"subject":{"record_id":"record-1"},"data":{}}
```

The envelope must contain exactly `schema_version`, `event_id`, `type`, `occurred_at`, `source`, `subject`, and `data`. `schema_version` is integer `2`; `event_id` is non-empty ASCII, at most 128 bytes, and contains no ASCII control characters; `occurred_at` is RFC 3339; `data` is a JSON object. `source` contains exactly `kind` and `ref`; `ref` is non-blank and at most 128 bytes. `subject` contains exactly the fields declared for the event, each a non-blank string of at most 128 bytes. z8run validates envelope shape, not per-field privacy or authorization; the connector must exclude values it is not allowed to disclose.

Send `POST /api/v1/integrations/events/{z8_binding_id}` with:

- `X-Z8-Timestamp`: Unix seconds; the exact header text is signed.
- `X-Z8-Nonce`: 16 random bytes encoded as exactly 32 lowercase hexadecimal characters.
- `X-Z8-Key-Id`: UUID of an active or retiring integration key.
- `X-Z8-Signature`: `sha256=<hex>` HMAC-SHA-256. The key is the UTF-8 bytes of the provisioned 64-character lowercase-hex secret; do not hex-decode it first.

The signed message is the exact concatenation `timestamp-header-text + LF + nonce-header-text + LF + canonical-binding-UUID-text + LF + raw-HTTP-body-bytes`. Sign the body as received; do not parse and reserialize JSON before signing.

Provisioning encodes 32 random bytes as the one-time 64-character lowercase-hex secret. The receiver accepts timestamps within 300 seconds of server time, rejects a nonce reused for a binding during its 300-second window, and rejects disabled keys. Rotation permits one active and at most one retiring key; retire the old key before rotating again.

| Outcome | Response |
| --- | --- |
| New event durably queued | `202 {"run_id":"…"}`; queued, not completed |
| Same event ID and byte-identical raw body | `200 {"run_id":"…"}` with the original run ID |
| Same event ID and different raw body bytes | `409` |
| Invalid authentication, timestamp, nonce, signature, or unavailable key | `401` |
| Malformed JSON, invalid envelope, undeclared event, or source-kind mismatch | `400` |
| Body exceeds 256 KiB | `413` |
| Missing/inactive binding or mismatched source reference | `404` |
| Workspace queue is full | `429` |
| Internal ingress or storage failure | `500` |

The workspace queue limit is 1,000 queued runs; `429` currently has no `Retry-After` header. The sender must keep the same `event_id` and byte-identical body across retries, while generating a fresh timestamp, nonce, and signature for each attempt. Retry transient network errors, `429`, and `5xx` with bounded backoff; correct invalid payloads, authentication/clock issues, binding errors, and `409` conflicts instead of blindly retrying. Expose production ingress only over HTTPS; HMAC authenticates but does not encrypt the body.

## Durable execution and plugin boundary

The worker executes the pinned revision and exposes workspace-scoped run status. Expired in-flight leases become `indeterminate` rather than replaying an unknown side effect. The existing `/hook/{flow_id}` route remains synchronous and separate from durable connector ingress.

Receipts have no expiry column or cleanup path in the reviewed implementation; no event-ID retention duration is promised. Runs can execute concurrently and complete out of claim order.

WASM plugins receive no ambient networking. An approved plugin with declared HTTP hosts gets only the `z8.http_fetch` host import, limited to those hosts and host-injected credentials. Plugin code does not receive credential values. This capability boundary does not authorize incoming connector events or grant a plugin access to another workspace.
