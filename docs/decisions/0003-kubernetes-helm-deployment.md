# 0003: Kubernetes deployment with a Helm chart

Status: proposed

## Context

- No Kubernetes packaging exists; `README.md` lists a Helm chart as roadmap.
- `Dockerfile` built the server without `embed-ui` and a separate nginx image served the UI (`deploy/Dockerfile.nginx`). The feature is defined in `crates/z8run-api/Cargo.toml` and forwarded by `bins/z8run-cli/Cargo.toml`.
- `GET /api/v1/health` (`crates/z8run-api/src/routes.rs`) is static and says nothing about the database.
- At baseline, the in-memory engine, hook limits, and global startup interruption assumed one process per database. V16 adds PostgreSQL execution ownership, shared hook leases/cancellation, presence and event fan-out; SQLite remains single-process.
- Secrets: `Z8_JWT_SECRET` is required for PostgreSQL (`bins/z8run-cli/src/main.rs`), `Z8_VAULT_SECRET` falls back to the JWT secret or a key file (`bins/z8run-cli/src/secrets.rs`). Plugins, SQLite and generated keys live under `Z8_DATA_DIR` (`/app/data`).
- Outbound node requests use the strict egress policy, which blocks private ranges (`crates/z8run-core/src/egress.rs`).

## Decision

- Build the image with Rust 1.95: locked dependencies (wasmtime/cranelift 0.135) require it, so the previous `rust:1.91` base no longer compiled.
- Add chart `deploy/helm/z8run` (Deployment, Service, optional Ingress, PVC, ServiceAccount) with a `values.schema.json`.
- Single replica remains the default. `replicaCount > 1` requires `cluster.postgres=true` and `persistence.enabled=false`; the chart uses `RollingUpdate` only in that case.
- The chart manages `Z8_CLUSTER_MODE`; when enabled, runtime startup requires PostgreSQL and an empty local plugin directory.
- PostgreSQL replicas coordinate execution ownership, hook-slot leases and cancellation, presence, and event fan-out. SQLite remains single-process.
- Credentials come only from an existing Secret loaded with `envFrom`: `Z8_JWT_SECRET`, `Z8_VAULT_SECRET` required; `Z8_DB_URL` (so the database password never sits in values) and `Z8_OIDC_CLIENT_SECRET` optional.
- The image embeds the UI (`embed-ui`, build arg `Z8_FEATURES`), runs as UID/GID 10001 with a read-only root filesystem; writable paths are the data PVC at `/app/data` and an `emptyDir` at `/tmp`.
- Add `GET /api/v1/ready`: 200 `{"status":"ready"}` when `SELECT 1` succeeds, 503 `{"status":"unavailable"}` otherwise, with no error detail in the body. Kubernetes uses `/health` for startup and liveness (a database outage must not restart the pod) and `/ready` for readiness.
- Egress stays `strict`; `config.egressAllow` (`Z8_EGRESS_ALLOW`) lists in-cluster targets.
- OIDC values render `Z8_OIDC_REDIRECT_URI` as `<publicBaseUrl>/auth/oidc/callback`; the chart fails when OIDC is enabled without issuer, client id or base URL.
- CI lints, renders and validates the chart with kubeconform; PR workflows also run for `feat/**` base branches so stacked PRs get CI.

## Consequences

- Operators create the Secret and choose the database. Cluster distribution (for example k0s/k0rdent) and PostgreSQL operators (for example CloudNativePG) are outside the chart; use one logical database and a least-privilege role per product (z8run, and any companion services).
- With SQLite, `persistence.enabled` must stay true or data is lost on restart.
- One replica uses `Recreate`; multiple replicas use `RollingUpdate` and require operator-provided PostgreSQL. The chart does not provision a database.
- Recovery interrupts only executions with a recorded owner and stale heartbeat. Pre-V16 running rows without an owner are preserved and require operator review.
- The Docker build now needs the frontend built first; the nginx image and `docker-compose.yml` are unchanged.
