# Changelog

All notable changes to Awaken are documented in this file.

## [1.0.0] - Unreleased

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
- Publish verified Linux, macOS, and Windows archives (`install.sh` /
  `install.ps1`) with SHA-256 checksums, proof-carrying `.verification.json`
  manifests, Cosign-signed GHCR images (`awaken`, `awaken-control`,
  `awaken-coordinator`, `awaken-worker`, `awaken-sandbox`), official Kubernetes
  Helm chart (`oci://ghcr.io/awakenworks/charts/awaken`), and GitHub
  build-provenance attestations.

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

[1.0.0]: https://github.com/awakenworks/awaken/releases/tag/v1.0.0
