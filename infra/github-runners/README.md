# Awaken Self-Hosted GitHub Actions Runner IaC

Declarative, idempotent provisioning and drift-auditing for Awaken's self-hosted GitHub Actions runner fleet (`awakenworks/awaken`, runner group `local-runners`).

All canonical labels, Cargo/pip/Git hardening parameters, disk thresholds, and tool expectations are defined once in [manifest.toml](manifest.toml).

## Fleet Topology

| Profile | Host Class | OS / Arch | Canonical Labels | Recommended `workFolder` | Min RAM / Free Disk |
| --- | --- | --- | --- | --- | --- |
| `linux-native-heavy` (`native-heavy`) | `linux-x64-heavy` | Linux / `x64` | `self-hosted, linux, x64, awaken-full-gate, awaken-heavy, cap-base, cap-podman, cap-cluster, cap-formal` | `/srv/awaken-runner/_work` | 32 GB / 50 GB |
| `linux-wsl2` (`wsl2`) | `linux-x64-wsl2` | Linux (WSL2) / `x64` | `self-hosted, linux, x64, awaken-full-gate, awaken-wsl2, cap-base, cap-podman, cap-formal` | `/srv/awaken-runner/_work` | 20 GB / 30 GB |
| `linux-base` (`base`) | `linux-x64-base` | Linux / `x64` | `self-hosted, linux, x64, awaken-full-gate, cap-base` | `/srv/awaken-runner/_work` | 16 GB / 30 GB |
| `macos-arm64` | `mac-arm64-awaken-mac` | macOS / `arm64` | `self-hosted, macos, arm64, awaken-mac, cap-mac` | `/Users/Shared/awaken-runner/_work` | 16 GB / 30 GB |
| `windows-x64` | `win-x64-awaken-win` | Windows / `x64` | `self-hosted, windows, x64, awaken-win, cap-win` | `C:\actions-runner\_work` | 32 GB / 30 GB |

## Capability Labels & Stage Routing

Each profile declares fine-grained capability labels alongside backward-compatible labels (`awaken-full-gate`, `awaken-heavy`, `awaken-wsl2`, `awaken-mac`, `awaken-win`):

| Label | Substrate Requirement | Routed `quality.yml` Stages |
| --- | --- | --- |
| `cap-base` | Rust + Node + `bwrap` (no Podman/Docker/Kani/k3d needed) | `quality_core_static`, `quality_core_rust`, `quality_core_reliability`, `quality_frontend` |
| `cap-podman` | Rootless Podman + Docker + systemd user D-Bus | `quality_cluster_pg` (`postgres,kubernetes`), `quality_e2e` (`e2e`), `quality_sandbox` (`sandbox`) |
| `cap-cluster` | Docker + `k3d` + Postgres (native bare-metal SLA) | `quality_cluster_k3d` (`k3d`) |
| `cap-formal` | Kani/CBMC + JDK/TLA+ + high memory | `quality_formal_kani_1`, `quality_formal_kani_2`, `quality_formal_tla_1`, `quality_formal_tla_2` |
| `cap-mac` | Apple Silicon macOS `arm64` native host | Native macOS portability/session checks |
| `cap-win` | Windows `x64` MSVC native host | Native Windows portability checks |

## One-Command Node Onboarding & Label Sync (`add-node.sh`)

`infra/github-runners/add-node.sh` reads [manifest.toml](manifest.toml) as its single source of truth to provision a local or remote SSH host, optionally register it using an ephemeral runtime token (never written to disk or printed), or idempotently sync canonical capability labels onto an existing GitHub runner:

```bash
# Preview provisioning a new lightweight Linux base node over SSH
./infra/github-runners/add-node.sh \
  --ssh-host runner@192.0.2.20 \
  --profile base \
  --runner-name linux-x64-cloud-01 \
  --sccache-endpoint http://192.0.2.16:9000 \
  --dry-run

# Provision the local host as a linux-base runner
./infra/github-runners/add-node.sh --local --profile base --runner-name "$(hostname -s)-base"

# Idempotently sync all canonical capability labels onto an existing GitHub runner ID
./infra/github-runners/add-node.sh \
  --sync-labels-only \
  --profile native-heavy \
  --runner-id <RUNNER_ID>

# Run add-node.sh offline self-test suite
./infra/github-runners/add-node.sh --self-test
```

## Key Hardening Invariants Codified Here

1. **No ancestor `.cargo/config.toml` above `workFolder`**: `scripts/ci/check_dependency_fetch.py` refuses any cold fetch whose temp tree sits under a directory containing `.cargo/config.toml`. Both Linux profiles and Windows keep `workFolder` outside `$HOME` / `%USERPROFILE%`.
2. **LF-only `.runner` JSON**: Strips/blocks `\r` (CRLF) corruption that silently breaks `workFolder` path resolution on WSL2.
3. **WSL2 `_tool/Python/3.12.3/x64` system symlink guard**: Symlinks `_tool/Python/3.12.3/x64/bin/{python,python3,python3.12}` to `/usr/bin/python3` and writes `x64.complete` so `bwrap` sandbox tests never fail with `_ctypes.so: undefined symbol: _PyErr_SetLocaleString`.
4. **Network resilience**: Cargo `net.retry = 5`, `http.timeout = 120`, Git `http.version = HTTP/1.1`, `http.postBuffer = 524288000`, `http.lowSpeedTime = 120`, configurable pip mirror (default TUNA mirror for `singbox_tun` hosts), and optional GitHub proxy injection.
5. **Automated disk guard**: Hourly systemd timer on Linux and `launchd` LaunchAgent (`com.awaken.runner-disk-guard`) on macOS prune expired `_diag/` logs and `_work/_temp/` entries without touching active workspaces.

## Onboarding & Re-Provisioning

### Linux Native Heavy (`192.168.96.16`)

```bash
# Preview without mutating host
./infra/github-runners/provision-linux.sh \
  --profile native-heavy \
  --runner-dir /build/scratch/actions-runner \
  --work-folder /build/scratch/actions-runner/_work \
  --dry-run

# Apply idempotently and audit
./infra/github-runners/provision-linux.sh \
  --profile native-heavy \
  --runner-dir /build/scratch/actions-runner \
  --work-folder /build/scratch/actions-runner/_work \
  --check
```

### Linux WSL2 (`192.168.96.13`)

```bash
# Provision WSL2 runner outside $HOME with optional host proxy and LAN sccache
./infra/github-runners/provision-linux.sh \
  --profile wsl2 \
  --runner-dir /srv/awaken-runner \
  --work-folder /srv/awaken-runner/_work \
  --proxy http://127.0.0.1:10808 \
  --sccache-endpoint http://192.168.96.16:9000 \
  --check
```

To register a fresh runner non-interactively (never save tokens to disk):

```bash
GITHUB_RUNNER_TOKEN="$(gh api -X POST repos/awakenworks/awaken/actions/runners/registration-token --jq .token)" \
  ./infra/github-runners/provision-linux.sh \
  --profile wsl2 \
  --runner-dir /srv/awaken-runner \
  --work-folder /srv/awaken-runner/_work \
  --register
```

### macOS arm64 (`mac-arm64-awaken-mac`)

```bash
# Preview first
./infra/github-runners/provision-macos.sh --dry-run

# Apply Git/Cargo/pip config + com.awaken.runner-disk-guard LaunchAgent and verify
./infra/github-runners/provision-macos.sh \
  --runner-dir "$HOME/actions-runner" \
  --work-folder /Users/Shared/awaken-runner/_work \
  --min-free-gb 30 \
  --check
```

### Windows x64 (`win-x64-awaken-win`)

Run in an elevated PowerShell prompt when enabling the `AwakenStartV2rayN` Scheduled Task:

```powershell
# Preview first
.\infra\github-runners\provision-windows.ps1 -DryRun

# Apply Git/Cargo/.wslconfig + v2rayN auto-start task and audit
.\infra\github-runners\provision-windows.ps1 `
  -RunnerDir C:\actions-runner `
  -WorkFolder C:\actions-runner\_work `
  -WslDistro awaken-wsl-runner `
  -ProxyPort 10808 `
  -EnableProxyTask `
  -V2rayNPath C:\tools\v2rayN\v2rayN.exe `
  -Check
```

After updating `%USERPROFILE%\.wslconfig`, run `wsl --shutdown` from PowerShell to apply the memory/CPU/mirrored-networking limits.

## Applying Canonical Capability Labels on GitHub

List existing runner IDs and labels:

```bash
gh api repos/awakenworks/awaken/actions/runners \
  --jq '.runners[] | {id, name, status, labels: [.labels[].name]}'
```

Sync canonical labels from [manifest.toml](manifest.toml) onto each runner idempotently (GitHub preserves built-in `self-hosted`, OS, and architecture labels automatically):

```bash
# Replace <*_RUNNER_ID> with IDs from the listing above
./infra/github-runners/add-node.sh --sync-labels-only --profile native-heavy --runner-id <HEAVY_RUNNER_ID>
./infra/github-runners/add-node.sh --sync-labels-only --profile wsl2 --runner-id <WSL2_RUNNER_ID>
./infra/github-runners/add-node.sh --sync-labels-only --profile macos-arm64 --runner-id <MAC_RUNNER_ID>
./infra/github-runners/add-node.sh --sync-labels-only --profile windows-x64 --runner-id <WIN_RUNNER_ID>
```

Verify label conformance with `runner_doctor.py`:

```bash
python3 infra/github-runners/runner_doctor.py \
  --profile linux-native-heavy \
  --runner-dir /build/scratch/actions-runner \
  --work-folder /build/scratch/actions-runner/_work \
  --check-github-labels
```

## Enabling Optional LAN Shared `sccache`

See [sccache-server/README.md](sccache-server/README.md) for the Docker Compose MinIO setup, firewall rules, and per-runner `.env` configuration.

## Running `runner_doctor.py` and Offline Verification

```bash
# Audit local host against a profile (add --json for CI/monitoring pipelines)
python3 infra/github-runners/runner_doctor.py --profile linux-native-heavy --json

# Safe dry-run preview of stale _diag and _work/_temp reclamation
python3 infra/github-runners/runner_doctor.py --profile linux-native-heavy --reclaim --dry-run

# Validate manifest.toml schema, template paths, and shell syntax
python3 infra/github-runners/runner_doctor.py --validate-manifest

# Run complete offline unit test suite
python3 infra/github-runners/runner_doctor.py --self-test
```
