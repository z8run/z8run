# 0011: Isolated script jobs

Status: proposed

## Context

- Some flows need small TypeScript, Python, or Bash steps, but running user-authored programs inside the API or worker process would cross the trusted-code boundary.
- Runtime secrets must be resolved for the active workspace and must not be stored in flow snapshots or command arguments.
- A local subprocess fallback would bypass the Kubernetes workload isolation and network policy.

## Decision

- Add a `script` node with a bounded source, scalar JSON Schema parameters, workspace-vault-only environment references, and a 1–300 second timeout. Core calls a gateway; the API resolves the selected workspace vault values and creates one Kubernetes Job per execution.
- Pin each operator-supplied TypeScript, Python, and Bash runtime image by digest. Mount script source, parameters, and selected secret files via a temporary Secret; never place those values in Job environment entries or argv. Delete the Job and Secret when execution finishes; Job TTL and owner references cover API interruption.
- Run the runner as non-root with a read-only root filesystem, no privilege escalation or Linux capabilities, no service-account token, bounded resources and scratch space, and no ingress or egress under the chart's runner NetworkPolicy. The runner passes JSON through stdin/stdout, rejects invalid or oversized output, sanitizes diagnostics, and kills the child process group on timeout.
- Keep script execution disabled by default. The chart requires digest-pinned language images when enabled and grants only the API service account namespace-scoped Job, pod/log, and Secret permissions.

## Consequences

- Operators provide and maintain the runner images and a Kubernetes cluster whose NetworkPolicy implementation enforces the deny rules. There is no host-process fallback.
- Python runs offline without dependency downloads; TypeScript denies permissions by default and does not resolve remote modules. User code must fit the declared resource and I/O limits.
- Fake Kubernetes API tests and local restricted-container smoke tests do not establish scheduling behavior or policy enforcement on a live cluster. A disposable-namespace smoke remains an operational check.
- This decision remains proposed; it records implementation direction, not a claim that the external Kubernetes environment is deployed or validated.
