# Changelog

All notable changes to Awaken are documented in this file.

## [1.0.1] - 2026-12-28

### Added

- Publish the complete release artifact matrix for `v1.0.1`: all 5 Cosign-signed
  GHCR container images (`awaken`, `awaken-control`, `awaken-coordinator`,
  `awaken-worker`, `awaken-sandbox`), the official OCI Kubernetes Helm chart
  (`oci://ghcr.io/awakenworks/charts/awaken:1.0.1`), and checksum-verified
  Linux, macOS (Apple Silicon & Intel), and Windows binaries with
  `.verification.json` provenance manifests.
- Enforce a local 5-image Docker, Buildx, `cosign`, and Helm dry-run gate
  (`scripts/release/verify_release_images_local.sh`) in the `e2e` CI suite so
  container and release packaging regressions are caught before tagging, and
  guard Python application (`test_managed.py`) and `coding-agent-tui` examples
  in CI.

### Fixed

- **Dispatch outbox & commit authority:** make PostgreSQL and SQLite
  `Outbox::stage` and PostgreSQL `append_pending_transaction` atomic so
  concurrent `relay()` deletions cannot trigger spurious idempotency errors;
  use `acquire_commit_authority` on artifact publication and credential grant
  routes.
- **Session renewal starvation:** replace batch `join_all` renewal sweeps in
  `awaken-session-executor` with concurrent `FuturesUnordered` execution and
  periodic resweeps so a stalled lease renewal never starves healthy peer
  sessions into expiry.
- **Dispatch wakeups:** remove mutex held across `.await` in `NatsWakeSignal`
  and add exponential backoff to `PgNotifyWake` reconnect loops.
- **HTTP service cloning:** switch Axum listeners to `into_make_service` to
  avoid per-connection deep `Router` cloning.
- **Sandbox & Kubernetes worker reliability:** avoid fenced disposal livelock
  on unquiescable deleting pods; retry guarded terminal pod deletion on kubelet
  `resourceVersion` 409 conflicts; bound concurrent Worker ACP capability
  probes to 2; make container `dispose()` idempotent after removal to eliminate
  probe reap loops; persist an exhausted ACP probe generation sentinel to stop
  503 storms; return `409 Conflict` on immutable worker-create replay conflicts
  and advance probe generation; add age-gated garbage collection for sealed
  worker create-ledger ConfigMaps.
- **Release & CI pipeline:** fix `awaken-control` image smoke verification,
  `cosign v3` untimestamped unsigned-tag absence parsing, run-ID quality
  evidence artifact naming across workflow reruns, E2E just-in-time port
  allocation, Docker Postgres TCP healthchecks, MCP session idle waits,
  Windows ACP image contract caching (`LNK1104`), heavy-runner TLA+ routing,
  MinIO image fail-closed coverage checks, and Intel macOS binary packaging
  timeout.

### Performance

- Deduplicate historical catalog memory and paginate PostgreSQL replay across
  executable Agent and Environment catalogs.
- Add on-demand historical reload and push down list pagination in catalog
  queries.
- Scope single-agent publication reads and paginate PostgreSQL config replay.
- Shard TLA+ formal verification across 2 LPT-weighted CI runners and start TLC
  execution timeouts post-admission.

### Security

- Fence post-erasure ACP blob fetches and harden atomic erasure receipt writes
  for GDPR data-subject erasure.
- Attest cloud-IMDS-blocking open-egress Kubernetes `NetworkPolicy` for Sandbox
  Pods.

## [1.0.0] - 2026-12-27

### Added

- Ship one `awaken` executable with an embedded web console, `awaken-sandbox`
  hand companion, and local `all-in-one` startup with automatic first-install
  initialization and one-time Setup token browser handoff, plus role-specific
  Control and Coordinator commands.
- Add durable managed Agents, Environments, Sessions, Deployments, native agent
  execution, ACP execution (Codex / Claude with split-worker local credential
  projection), and transcript-prefix continuation.
- Add independently deployable Control, Coordinator, and Worker services with
  PostgreSQL-backed recovery, worker failover, and claim-fenced sandbox state.
- Add local, container, and Kubernetes sandbox execution with exact capability
  and resource publication, plus browser AI SDK origin admission.
- Add workspace-scoped IAM, credential vaulting, brokered model access, and
  least-authority service boundaries.
- Publish checksum-verified Linux, macOS (Apple Silicon & Intel), and Windows
  binary archives (`install.sh` / `install.ps1`) with SHA-256 checksums and
  proof-carrying `.verification.json` manifests (signed GHCR images and the OCI
  Helm chart follow in `1.0.1`).

### Changed

- Replace the earlier standalone/server split with the canonical `awaken`
  launcher and its shared role startup path.
- Make `awaken database migrate` the sole schema writer for shared deployments;
  application startup now verifies existing schemas.
- Freeze selected Agent, Environment, resource, credential, and policy
  references before dispatch so retries and recovery use the same inputs.

### Security

- Separate application, service, worker, and management credentials and reject
  authority-owned database or secret settings at the Worker boundary.
- Add authenticated private Control-to-Coordinator surfaces, exact workspace
  authorization, credential-use binding, and fail-closed capability admission.

[1.0.1]: https://github.com/awakenworks/awaken/compare/v1.0.0...v1.0.1
[1.0.0]: https://github.com/awakenworks/awaken/releases/tag/v1.0.0
