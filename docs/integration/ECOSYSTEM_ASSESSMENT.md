# Integration ecosystem assessment

Status: proposed / research. This is a candidate assessment, not a product decision, integration contract, compatibility claim, or statement of shipped support. [ADR 0002](../decisions/0002-generic-connectors-and-capability-plugins.md) remains proposed. The [generic connector contract](CONNECTOR_CONTRACT.md) is the authority for z8run connector wire behavior.

## Roles and fit

| System | Role | Fit and constraints |
| --- | --- | --- |
| **Local-environment services** | Future connector domain; not shipped. | The roadmap targets integrations with local-environment services through generic plugin/connector extension points. No connector is selected here; use the [generic contract](CONNECTOR_CONTRACT.md) for current z8run ingress behavior. |
| **Resonate** | Adjacent durable-execution platform with SDK-defined durable functions, a server, task transports, retries, and replay. | This overlaps z8run's workflow execution responsibilities. Consider interoperability only after choosing which system owns workflow state, retry policy, side effects, and run history; otherwise duplicate histories and retry owners can cause repeated external effects. Resonate's reviewed [security documentation](https://docs.resonatehq.io/deploy/security) describes server/SDK authentication, but does not establish workspace-scoped authorization. See the [Resonate repository](https://github.com/resonatehq/resonate), [message transports](https://docs.resonatehq.io/deploy/message-transports), [determinism and idempotency constraints](https://docs.resonatehq.io/develop/constraints), and [production readiness](https://docs.resonatehq.io/deploy/production-readiness). No z8run support or connector is implemented. |
| **GoRules ZEN** | Business-rules/decision engine, not an event-ingress connector. | **Local evaluation** embeds the Rust engine; its async evaluation future is `!Send` and must finish on the thread where it started, which needs an explicit execution-model fit before considering a local node ([Rust SDK](https://docs.gorules.io/developers/sdks/rust)). **Remote evaluation** through BRMS or Agent is a separate service integration with different egress, authentication, availability, and versioning requirements ([API overview](https://docs.gorules.io/api-reference/introduction), [Agent overview](https://docs.gorules.io/developers/deployment/agent/overview)). For a remote Agent, configure evaluation-token authentication in the deployed release: GoRules documents that an Agent with no evaluation tokens accepts requests without authentication. Keep tokens in host-managed secret storage, never flow configuration ([authentication](https://docs.gorules.io/api-reference/authentication)). z8run's WASM plugins have no host I/O; do not expose network access to them to enable remote evaluation. Neither option is integrated or supported in z8run today. |

## Connector admission criteria

Before proposing an integration, establish:

- A clear user use case and ownership boundary for each system.
- Workspace/tenant authorization enforced at a trusted server boundary, not inferred from flow input or editor state.
- Secret provisioning, storage, rotation, revocation, and ownership; credentials stay out of flow configuration.
- Fixed or allowlisted egress for remote calls; WASM HTTP access is opt-in and limited to approved manifest hosts and host-injected credentials.
- One explicit owner for retries and idempotency, including protection against repeating external side effects.
- Immutable or version-pinned rules and inputs wherever replay or reproducibility matters.
- Defined error/status semantics, observability, and operational ownership for failures and upgrades.
- Capability and governance review before any third-party plugin release, consistent with the proposed [ADR 0002](../decisions/0002-generic-connectors-and-capability-plugins.md#decision).

This assessment selects no integration and does not change product status. Any future proposal needs a concrete ownership boundary and evidence for tenant authorization, secret handling, and execution behavior before implementation or support claims.
