# 0012: Local ZEN decision node

Status: proposed

## Context

- Flows need to evaluate version-pinned business rules without calling a mutable remote rules service.
- JDM decisions and incoming flow payloads may contain sensitive data; diagnostics must not echo decision contents or evaluation context.
- `zen-engine` uses non-`Send` evaluation state, which cannot run directly inside z8run's Tokio `NodeExecutor` future.

## Decision

- Add a `zen_decision` node backed by `zen-engine` 2.x. Each node's flow snapshot carries its JDM JSON decision, limited to 256 KiB; no remote decision loader is configured.
- Compile and validate the decision when configuring the node. API canvas validation uses the same ZEN parser for saves and execution. Invalid JDM or context configuration is rejected before persistence/start; runtime failures use the node's `error` output with sanitized messages.
- Evaluate on a dedicated current-thread Tokio runtime and `LocalSet` owned by the node worker. The compiled decision stays on that thread and is reused for messages processed by that node. Only JSON crosses the worker channel. A blank context template uses the incoming payload; a configured JSON template resolves against that payload.
- Emit only the decision result as JSON on `output`. Do not log the input, decision, or raw evaluator diagnostics. Do not claim sub-millisecond execution without measured evidence.

## Consequences

- An executing `zen_decision` node owns one worker thread and one compiled decision. Dropping the executor closes the worker channel; cancellation drops the active evaluation when its response receiver closes.
- Decision changes require saving a new flow revision and use the immutable snapshot selected for that execution.
- JDM syntax and graph structure are validated by `zen-engine`; this does not add a general-purpose schema/type checker for every expression or prove a throughput target.
- This decision remains proposed; it records implementation direction, not a claim about deployment or benchmark performance.
