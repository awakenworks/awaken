# Deploy Awaken

This document is the deployment and operator entry point. Awaken is
**local-first and cloud-native ready**: evaluate with a single Rust binary and
embedded SQLite, or scale out on Kubernetes with split Control, Coordinator,
database-free Workers, hardened per-Session Sandbox Pods, PostgreSQL, NATS wake
signals, Vault CSI, OpenTelemetry, and Cosign-signed OCI artifacts. Local
evaluation is owned by the repository [quickstart](../README.md#try-awaken);
k3d scenarios are distributed verification fixtures rather than a second
installation path.

## Deployment topologies at a glance

| Scenario | Topology | Storage & wake | Isolation, auth & security | Entry point |
|---|---|---|---|---|
| **1. Local dev / solo evaluation** | **Local All-in-One** (`awaken`) | Embedded SQLite under `~/.awaken` (zero external DB) | Embedded IAM (one-time Setup token); Linux `bwrap` Namespace (macOS and Windows default to host-backed Local) | [Quickstart](../README.md#try-awaken) |
| **2. Containerized single-user evaluation** | **Docker Compose** (`deploy/compose.yaml`) | Named volume (`awaken-data`) | Non-root signed Management container; Compose preset uses `sandbox_tier = "local"` (single-user evaluation only) | [Docker Compose quickstart](#docker-compose-quickstart) |
| **3. Small team / single-VM production** | **Hardened single-node All-in-One** (`--config /etc/awaken/config.toml`) | Persistent `data_dir` (SQLite or PostgreSQL) + backed-up `control-seal.key` | TLS reverse proxy, explicit `ai_sdk_browser_origins` for browser UIs, Namespace or Container sandbox (never `local` for shared tenants) | [Process modes](#process-modes) · [Browser AI SDK origin admission](#browser-ai-sdk-origin-admission) |
| **4. Enterprise / multi-tenant cloud-native** | **Kubernetes Split** (`topology=split`: Control + Coordinator + **database-free Workers**) | Shared PostgreSQL (`awaken database migrate` before rollout) + optional NATS wake + PVCs | Public `bind` / private `internal_bind` split + `NetworkPolicy`, K8s Secret / Vault CSI, hardened per-Session Sandbox Pods via native `kube` API (no SA token, dropped caps, `ownerReference` GC, optional reverse dial), OpenTelemetry | [Helm chart](charts/awaken/README.md) · [Split Worker](#split-worker) · [Split service boundaries](#split-service-boundaries) |
| **5. Hybrid workstation (local Codex / Claude CLI)** | **Central Control/Coordinator + workstation `awaken-worker`** | Worker stays database-free; Control/Coordinator owns state | `sandbox_trusted_host_enabled = true` + `acp_clis` + `worker_local_credential_bindings_file`; host CLI logins never leave the workstation | [Local host ACP on a split Worker](#local-host-acp-on-a-split-worker) |
| **6. Embedded inside a Rust process** | **No server daemon** (`awaken-runtime` crate) | Application-supplied store | Process-local boundary owned by the embedding Rust binary | [Rust SDK](../crates/sdk/runtime/awaken-runtime/README.md) |

### Common deployment guardrails

- **Never put secrets in `AWAKEN_*` env vars or Helm `values.yaml`.** Deployment configuration is explicit TOML (`--config` or `~/.awaken/config.toml`), and secrets use file-backed paths (`*_file`) projected via OS permissions, Kubernetes Secrets, or Vault CSI.
- **Keep browser and backend credentials separate.** Backends use Workspace service API keys over Managed Agents; browsers receive short-lived tokens minted by your backend and require explicit `ai_sdk_browser_origins` for `/v1/ai-sdk`.
- **Match Sandbox tier to trust boundary.** `sandbox_tier = "local"` runs host child processes with no OS isolation and is strictly for trusted single-user workstations; use Linux Namespace (`bwrap`), Container, or Kubernetes Sandbox Pods for shared or untrusted workloads.
- **Disable reverse-proxy buffering on SSE routes.** When placing Awaken behind Nginx/Caddy/Ingress for Managed Agents, AI SDK, or AG-UI streaming, set `proxy_buffering off` and long read timeouts (e.g., `3600s`) so event streams flush immediately. See the [self-hosting guide](https://awakenworks.com/docs/agents/how-to/self-host/) and [Kubernetes Helm guide](https://awakenworks.com/docs/agents/how-to/deploy-on-kubernetes/) for copy-paste `systemd`, Nginx, backup/restore, and split-TOML templates.

## Release artifacts

Every protected semver release tag (`vMAJOR.MINOR.PATCH`) publishes two artifact
classes from `.github/workflows/release.yml`, bound to one proof-carrying
verification manifest and GitHub build-provenance attestation:

| Artifact | Targets / Registry | Contents & compiled features | Intended use |
|---|---|---|---|
| Binary archives (`awaken-v<VER>-<target>.tar.gz` / `.zip`) | `x86_64-unknown-linux-gnu`, `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-pc-windows-msvc` | `awaken` + `awaken-sandbox` (`hand`), `README.md`, `LICENSE`, `deploy/compose.yaml`, plus `.sha256` and `.verification.json` (default features: embedded Console, Local/Namespace execution; no `container-*` or `nats`) | Local `all-in-one`, single-node `control` / `coordinator`, CLI tooling (`doctor`, `config`, `database migrate`) |
| Platform installers (`install.sh`, `install.ps1` + `.sha256`) | Linux `x86_64`, macOS `arm64`/`x86_64`, Windows `x86_64` | Downloads, verifies SHA-256, checks `awaken --version` and `awaken-sandbox hand --check`, installs atomically companion-first | Reproducible binary installation & upgrades |
| Management image | `ghcr.io/awakenworks/awaken:<tag>` (`linux/amd64`, Cosign-signed) | `awaken`, `/usr/share/awaken/verification.json`, `/etc/awaken/config.toml`, entrypoint | Docker Compose / single-node containerized AllInOne |
| Runtime role images | `ghcr.io/awakenworks/awaken-control:<tag>`, `ghcr.io/awakenworks/awaken-coordinator:<tag>`, `ghcr.io/awakenworks/awaken-worker:<tag>` (`linux/amd64`, Cosign-signed) | Role-dedicated binaries built with `--features container-k8s`, plus `control-image.json` / `coordinator-image.json` / `worker-image.json` digests on the GitHub Release | Distributed Kubernetes Control, Coordinator & database-free Workers |
| Sandbox image | `ghcr.io/awakenworks/awaken-sandbox:<tag>` (`linux/amd64`, Cosign-signed + provenance attestation) | Isolated container sandbox workload image | Container / Kubernetes sandbox execution tiers |
| Kubernetes Helm chart | `oci://ghcr.io/awakenworks/charts/awaken` (and `awaken-<VER>.tgz` + `.sha256` on GitHub Release) | Official chart ([deploy/charts/awaken](charts/awaken/README.md)) supporting `topology=all-in-one` and `topology=split` with RBAC, PDB, NetworkPolicy, and pre-upgrade migrate Jobs | Production Kubernetes installation & upgrades |

Linux `aarch64` binary archives are not yet part of the tag release matrix;
build from source on Linux `arm64` or when you need optional features
(`container-docker`, `container-podman`, `container-k8s`, `nats`) or a
workstation-native `awaken-worker` binary (`cargo build --release --locked -p awaken-worker --bin awaken-worker`).

Verify an archive's checksum and proof manifest before installing:

```sh
sha256sum -c awaken-v1.0.1-x86_64-unknown-linux-gnu.tar.gz.sha256
python3 scripts/release/verification_manifest.py validate \
  --artifact awaken-v1.0.1-x86_64-unknown-linux-gnu.tar.gz \
  --manifest awaken-v1.0.1-x86_64-unknown-linux-gnu.tar.gz.verification.json \
  --expected-profile standard --require-proof-execution
```

## Process modes

```console
awaken all-in-one --no-browser       # Control + Coordinator + local Worker
awaken control --config /etc/awaken/control.toml
awaken coordinator --config /etc/awaken/coordinator.toml
awaken-worker --config /etc/awaken/worker.toml
awaken database migrate --config /etc/awaken/control.toml
awaken config --json                 # redacted effective configuration
awaken doctor --json                 # check config, storage, and listener readiness
```

`awaken` owns AllInOne, Control, and Coordinator composition. Running `awaken`
or `awaken [OPTIONS]` (for example `awaken --no-browser` or `awaken --port 8181`)
is an exact shorthand for `awaken all-in-one [OPTIONS]`; prefer explicit
`awaken all-in-one` in scripts, service units, and container entrypoints, and
always write explicit subcommands for split roles (`control`, `coordinator`) and
operational tooling (`console`, `database migrate`, `data`, `config`, `doctor`).
Execution-only Worker deployment uses the separate `awaken-worker` binary; there
is no overlapping `awaken worker` compatibility command.

## Docker Compose quickstart

The Compose quickstart ([deploy/compose.yaml](compose.yaml)) runs the signed
Management image (`ghcr.io/awakenworks/awaken:${AWAKEN_VERSION:-v1.0.1}`) with a
named persistent volume (`awaken-data:/var/lib/awaken`):

```sh
AWAKEN_VERSION=v1.0.1 docker compose -f deploy/compose.yaml up -d
docker compose -f deploy/compose.yaml logs awaken
curl -fsS http://127.0.0.1:8080/v1/capabilities
```

Open `http://127.0.0.1:8080` and enter the one-time Setup token printed in the
container logs. The Compose preset intentionally selects `sandbox_tier = "local"`
for single-user evaluation, with the non-root Management container as the outer
boundary. Shared or multi-tenant deployments must select an isolated Namespace
or Kubernetes sandbox and provide its required runtime policy instead of
reusing that evaluation preset.

Production configuration comes only from an explicit `--config` path or the
standard `~/.awaken/config.toml`, followed by typed defaults. `AWAKEN_*`
environment variables are not deployment, model, business, or credential
configuration sources.

## Local execution tiers

The default execution adapter follows the host's implemented capability: Linux
uses bubblewrap (`bwrap`) Namespace isolation, while macOS and Windows default
to host-backed Local execution (macOS Seatbelt lacks mount-namespace path
fidelity for default Session realization, and Windows has no Namespace adapter).
Linux Namespace execution needs usable `bwrap`; use Container or Kubernetes
Sandbox Pods for OS-isolated workloads on non-Linux hosts.
`awaken doctor` reports readiness without creating product state;
`awaken doctor acp` diagnoses supported local ACP runtimes.

To deliberately use host programs, set `sandbox_tier = "local"` in the selected
configuration file. Local execution launches ACP CLIs and shell commands as
host child processes. It has no OS isolation and is for trusted single-user
workstations. Files, repositories, MemoryStores, Skills and outputs still use
Agent resource bindings, but a child can access what the host user can access.
TrustedHost is not a cloud or multi-tenant security boundary.

A Worker whose primary tier is Namespace/Container may opt into exact host
execution with `sandbox_trusted_host_enabled = true`. The Environment must bind
the `trusted_host` + `workdir` execution policy; advertising Worker capability
never silently converts an isolated Environment. See the existing split Worker
instructions below for local ACP credential bindings.

## Release evidence

The release-built Management image carries its original archive verification
manifest at `/usr/share/awaken/verification.json`, read-only to the application
user. The one release workflow validates that manifest before staging and
compares both its bytes and the packaged executable against new and reused
images before promotion. Both image paths pull and check the final immutable
digest and run E2E against that same subject. New images are uploaded to staging
before this check; a failed check leaves an unsigned staging image, never a
promoted release. A prior check of a mutable staging tag cannot authorize signing
another push result. Image signing binds those included bytes; consumers
must still authenticate the exact image digest and signing workflow identity.
The file is evidence of the release profile and its declared proof boundaries,
not a runtime Verified badge. Deployment TCB authentication, freshness/check-use
enforcement and frozen Session evidence remain required for Verified operation.

## Local and shared storage

Kubernetes deployments may use the standard [preallocated local volume
deployment](storage/local-pv/README.md) for ordinary PVCs. Its explicit StorageClass
keeps supply and recycling in the storage controller; application initialization,
data retention and recovery retain their existing owners.

All embedded databases and the generated `control-seal.key` live under the one
data directory. Local mode migrates embedded stores at startup. Shared server
deployments run `awaken database migrate` before application Pods; application
startup then verifies the existing schema without writing DDL. Shared
deployments select Postgres with `runtime_database_url`,
`resource_database_url`, and the per-component Control database fields shown by
`awaken config`; database URLs and key material are always redacted.

The typed configuration file can hold bootstrap settings:

```toml
data_dir = "/srv/awaken"
bind = "127.0.0.1:8080"
mode = "local"
run_local_pool = true
no_browser = false
```

The file also accepts `runtime_database_url`, `resource_database_url`, and
`catalog_db` / `credential_db` / `config_db` / `admin_db` / `data_subject_db` /
`environment_db` / `sessions_db` / `captured_content_db` for server deployments.
A deployment using one PostgreSQL authority for the complete AllInOne management
plane may instead set `management_database_url_file` to an operator-projected
secret file. It cannot be mixed with the per-store URL fields. Seal keys and
Cloud workload credentials likewise use their existing file-backed settings.

## Browser AI SDK origin admission

Cross-origin browser access to `/v1/ai-sdk` is disabled by default. An
AllInOne or Coordinator deployment may admit the exact Workspace UI origins
that are allowed to present short-lived application-access Bearer tokens:

```toml
ai_sdk_browser_origins = [
  "https://agents.example.com",
  "https://agents-admin.example.com:8443",
]
```

Each entry is a canonical origin, not a URL prefix: HTTPS is required except
for loopback HTTP during local development, and paths, wildcards, credentials,
query strings, fragments, duplicates, and more than 64 entries fail startup.
The policy is installed only on the AI SDK application router; it does not
grant access to AG-UI, Managed, authoring, or management routes. Actual
requests still pass the application-token guard and cookies are never allowed.
The preflight contract permits only `GET`/`HEAD`/`POST` with
`Authorization`, `Content-Type`, and `Accept`, exposes the AI SDK stream marker
and cache policy, and caches a successful preflight for at most ten minutes.
Do not add a wildcard CORS policy at an ingress proxy; if a proxy also emits
CORS headers, its allowlist must be identical and verified end to end.

## Split Worker

A split Worker has database-free execution configuration. Credential material
is projected into its trust domain by Kubernetes Secret, Vault CSI, or an
equivalent secret-volume provider:

```toml
role = "worker"
mode = "server"
worker_server = "https://awaken-coordinator:8443"
worker_server_ca_certificate_file = "/run/awaken/worker-server-ca.pem"
worker_request_credential_file = "/run/awaken/worker-request-credential.json"
worker_credential_material_root = "/run/awaken/credentials"
worker_credential_trust_domain = "awaken.worker"
```

The Worker rejects Control/Coordinator/Resource database URLs, Control seal-key
settings, and private Control-to-Coordinator tokens. Registration installs the
claim-fenced File, Memory, Skill, and Repository-verification clients; advertised
capabilities derive from those installed adapters and fail closed when required
adapters are absent.

### Local host ACP on a split Worker

A workstation Worker can opt into its installed Codex/Claude default account
without sending login material to Control. Add these fields to its Worker file:

```toml
data_dir = "/var/lib/awaken/local-worker"
sandbox_tier = "namespace"
sandbox_trusted_host_enabled = true
acp_clis = ["codex", "claude"]
worker_local_credential_bindings_file = "/run/awaken/local-bindings.json"
```

Use platform-native absolute paths on Windows/macOS. The binding file contains
only a JSON array of exact existing Control credential references:

```json
[
  {"credential":{"id":"<existing WorkerLocal source id>","revision":1},"cli_id":"codex","enabled":true}
]
```

The trusted external publisher derives this data through
`awaken_acp_application::project_local_credential_sources`; it must replace
the entire file atomically and protect its directory from workloads. The Worker
only consumes this projection. It neither creates Control intent nor opens a
Control database or CLI authentication file. This is an external projection
integration, **not an automatic Control-to-Worker delivery service**. The default
account is the only supported subject; another subject fails explicitly.

Startup uses the shared host discovery, pinned wrapper acquisition and protocol
probe, storing probe/wrapper directories under `data_dir`. It fails if none of
the explicitly selected host CLIs is routable. Without a binding file, the host
can publish protocol evidence for Provider-owned ACP but cannot advertise
WorkerLocal login authority. Container tiers reject host binding projections.
No ACP selection leaves the existing Native Worker path unchanged.

Every login refresh and exact execution-time check reloads the complete
projection, probes through the CLI, and reads it again. Missing files/empty
arrays revoke bindings; malformed, oversized, unreadable or unexpected entries
fail closed. A changed requested binding during the probe denies use; changed
batch metadata denies heartbeat refresh. The existing Worker cache still owns
observation expiry: failed refreshes do not extend old deadlines. A successful
check is not instant revocation protection during the final check-to-launch
interval, nor protection from a trusted publisher replaying older content.

The portable gate runs `CODEX_ACP_PROFILE=worker-host-fixture` through the
existing `e2e/codex_acp_live_e2e.mjs` resource mission for Codex and Claude. It
first lets normal startup create the source, then removes ACP from the embedded
Worker and launches the production `awaken-worker` artifact with a separate
installation directory, explicit private CA and signed request credential.
An unsigned registration must fail; the exact standalone registry row must
publish and revoke its projected reference without restarting. The same File,
Memory and Repository mission checks default/nested cwd, rendered resource
variables, independent bytes and Git patch application, concurrent Memory
conflicts, graceful/abrupt Worker replacement while Control stays alive, and
physical cleanup plus durable tombstones. The physical marker must reside in
the standalone Worker's root, excluding embedded execution as a passing oracle.

This is a same-host fixture qualification, not real vendor login, HTTPS Git
credential, cross-host cloud failure or automatic projection delivery proof.
The fixture retains the default 30-second observation TTL. The Worker validates
one timing contract: positive probe interval and, after each Coordinator lease
receipt, `observation TTL > probe interval + heartbeat interval + request budget`.
An incompatible initial receipt withdraws registration before claims; a later
incompatible lease drains and terminates that incarnation. Raise the authored
observation TTL to cover the negotiated budget; the Worker never extends old
evidence to hide configuration errors. Slow probes, scheduling stalls and
transport retries can still exhaust evidence and correctly fail closed.

## Split service boundaries

Split Control and Coordinator processes each bind a second private HTTP surface.
`bind` serves public/product routes; `internal_bind` serves authenticated service
routes. Expose each internal port through a separate ClusterIP Service without
Ingress and restrict callers with NetworkPolicy.

```toml
# Control configuration
role = "control"
mode = "server"
bind = "0.0.0.0:8080"
internal_bind = "0.0.0.0:8081"
coordinator_internal_url = "http://awaken-coordinator-private:8081"
executable_agent_registration_token_file = "/var/run/secrets/awaken/agent-registration-token"

# Coordinator configuration; keep this in a separate file.
role = "coordinator"
mode = "server"
bind = "0.0.0.0:8080"
internal_bind = "0.0.0.0:8081"
control_internal_url = "http://awaken-control-private:8081"
control_service_token_file = "/var/run/secrets/awaken/control-service-token"
executable_agent_registration_token_file = "/var/run/secrets/awaken/agent-registration-token"
```

Split roles fail startup when `internal_bind` is absent, malformed, or equal to
`bind`, or when `mode = "server"` is omitted; AllInOne may select `internal_bind`
for external Workers, while Worker rejects it. Token values are loaded from files
and never appear in `awaken config`. `awaken database migrate` also prepares the
Coordinator-owned executable Agent command log when `runtime_database_url` is
configured.

## Upgrades, migrations, and legacy adoption

1. **Back up persistent state first.** Back up `data_dir` (including
   `control-seal.key`) for local/single-node deployments, or take a consistent
   PostgreSQL + object-store snapshot for shared deployments.
2. **First installation vs. ordinary upgrade:**
   - A local `all-in-one` starting against an empty `data_dir` initializes its
     installation identity automatically.
   - For scripted provisioning or shared PostgreSQL deployments, initialize once
     with an explicit operator reference:
     ```console
     awaken database migrate --config /etc/awaken/config.toml \
       --initialize-installation --initialization-reference <operator-ticket-id>
     ```
   - For upgrades of an existing installation, replace the `awaken` and
     `awaken-sandbox` binaries together (for example via `install.sh` /
     `install.ps1`), then run `awaken database migrate --config <PATH>` before
     restarting shared server processes.
   - When adopting an existing pre-binding database without installation metadata,
     pass `--adopt-unbound-existing --adoption-reference <operator-ticket-id>`
     once during `awaken database migrate`.
3. **Verify readiness after restart:** run `awaken doctor --json`,
   `awaken config --json` (confirming secrets and database URLs stay redacted),
   and `curl -fsS http://127.0.0.1:8080/v1/capabilities`.
