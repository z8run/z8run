# 0014: Flyte 2 task execution node

Status: proposed

## Context

- z8run executes durable flow jobs from immutable snapshots and already has workspace-scoped vault credentials, an egress policy, and encrypted continuation checkpoints.
- Flyte 2 exposes `CreateRun` and `GetRunDetails` for launching and reconciling task executions. A lost or ambiguous `CreateRun` response cannot safely be retried as a new remote side effect.
- Flow nodes must remain tenant-scoped and cannot persist raw credentials in saved snapshots or checkpoints.

## Decision

- Add a built-in `flyte2` node that launches one configured Flyte 2 task. It does not install Flyte, create or edit task definitions, deploy workflows, or claim live Flyte availability.
- Configure only an HTTP(S) server origin, org, project, domain, pinned task name and version, and a flat object of scalar JSON inputs. Inputs support normal flow templates and are translated into Flyte primitive literals; nested values are rejected.
- Require `bearerToken` to reference a non-reserved workspace vault key. Keep the reference in saved snapshots; the API resolves the secret only in the trusted workspace. The API overwrites hidden workspace, flow, and node identity fields during snapshot compilation.
- Use the existing no-redirect egress client and its destination policy. Do not add a Flyte-specific egress exception. Reject URL userinfo, paths, queries, and fragments.
- Reserve a deterministic Flyte run identity from workspace, flow, trace, and node IDs before `CreateRun`. Bind it to the input hash. On a duplicate request with changed inputs, return a conflict; on an ambiguous prior result, reconcile with `GetRunDetails` rather than automatically submitting another run.
- `waitForCompletion` defaults to true. `pollSeconds` defaults to 5 and is bounded from 1 through 300; `maxWaitHours` defaults to 24 and is bounded from 1 through 168. A durable flow job stores an encrypted checkpoint while waiting and resumes from the next graph-step boundary after reconciliation. Non-durable execution cannot suspend and reports that a durable run is required.
- A successful node output contains `run_id`, `phase`, and an optional `output_uri`; z8run does not fetch or materialize the remote output. Failed or indeterminate runs use the node's error output.
- Local stop and `maxWaitHours` do not abort the remote Flyte run. A remote run may continue after z8run stops waiting; its eventual state remains available through reconciliation.

## Consequences

- Operators must permit the Flyte origin through the existing `Z8_EGRESS_ALLOW` policy. HTTPS is recommended because the workspace bearer credential is sent to the configured server.
- The Flyte registry and `waiting_external` state require the versioned V18 storage migration in SQLite and PostgreSQL.
- Checkpoint decryption depends on the persistent JWT-derived key. Rotating that key while a flow is waiting makes its checkpoint unreadable and the job fails closed.
- A task may finish after local stop or timeout. z8run records its run identity and status but does not claim remote cancellation or output download.
- This is an outbound Flyte 2 task client, not a bundled Flyte service, local-environment integration, or generic connector contract change.
