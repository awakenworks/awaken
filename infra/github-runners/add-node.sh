#!/usr/bin/env bash
# One-command onboarding, provisioning, and canonical label sync for Awaken self-hosted runners.
# Reads infra/github-runners/manifest.toml as Single Source of Truth.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MANIFEST="${SCRIPT_DIR}/manifest.toml"

SSH_HOST=""
LOCAL_MODE=0
PROFILE=""
RUNNER_NAME=""
RUNNER_DIR=""
WORK_FOLDER=""
SCCACHE_ENDPOINT=""
PROXY_URL=""
REPO=""
SYNC_LABELS_ONLY=0
RUNNER_ID=""
RUN_REGISTER=0
DRY_RUN=0
RUN_SELF_TEST=0

usage() {
  cat <<'EOF'
Usage: add-node.sh --profile <native-heavy|wsl2|base|macos-arm64|windows-x64> [options]

Target selection (choose one, unless --sync-labels-only or --self-test):
  --ssh-host <host>          Provision remote host over SSH (e.g. user@192.0.2.20)
  --local                    Provision the local host directly
  --sync-labels-only         Idempotently apply canonical labels from manifest.toml via gh api (requires --runner-id)

Options:
  --profile <name>           Required. native-heavy | wsl2 | base | macos-arm64 | windows-x64
                             (also accepts canonical names: linux-native-heavy, linux-wsl2, linux-base)
  --runner-name <name>       Optional runner name (passed to provisioner / registration)
  --runner-dir <dir>         Runner install directory (default from manifest.toml)
  --work-folder <dir>        Runner _work directory (default from manifest.toml)
  --sccache-endpoint <url>   Optional LAN shared sccache S3 endpoint
  --proxy <url>              Optional HTTP/SOCKS proxy URL for GitHub git + Cargo
  --repo <owner/repo>        Target GitHub repository (default from manifest.toml: awakenworks/awaken)
  --runner-id <id>           Existing GitHub runner numeric ID (for --sync-labels-only or post-provision label sync)
  --register                 Fetch an ephemeral registration token via gh api and pass via env/stdin (never logged)
  --dry-run                  Print exact planned SSH/provisioning/label commands without executing or leaking secrets
  --self-test                Run built-in offline verification of manifest parsing, labels, dry-run plans, and secret safety
  -h, --help                 Show this help message
EOF
}

log() {
  printf '[add-node] %s\n' "$*"
}

die() {
  printf '[add-node] ERROR: %s\n' "$*" >&2
  exit 1
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --ssh-host)
      [[ $# -ge 2 ]] || die "--ssh-host requires a value"
      SSH_HOST="$2"
      shift 2
      ;;
    --local)
      LOCAL_MODE=1
      shift
      ;;
    --profile)
      [[ $# -ge 2 ]] || die "--profile requires a value"
      PROFILE="$2"
      shift 2
      ;;
    --runner-name)
      [[ $# -ge 2 ]] || die "--runner-name requires a value"
      RUNNER_NAME="$2"
      shift 2
      ;;
    --runner-dir)
      [[ $# -ge 2 ]] || die "--runner-dir requires a value"
      RUNNER_DIR="$2"
      shift 2
      ;;
    --work-folder)
      [[ $# -ge 2 ]] || die "--work-folder requires a value"
      WORK_FOLDER="$2"
      shift 2
      ;;
    --sccache-endpoint)
      [[ $# -ge 2 ]] || die "--sccache-endpoint requires a value"
      SCCACHE_ENDPOINT="$2"
      shift 2
      ;;
    --proxy)
      [[ $# -ge 2 ]] || die "--proxy requires a value"
      PROXY_URL="$2"
      shift 2
      ;;
    --repo)
      [[ $# -ge 2 ]] || die "--repo requires a value"
      REPO="$2"
      shift 2
      ;;
    --sync-labels-only)
      SYNC_LABELS_ONLY=1
      shift
      ;;
    --runner-id)
      [[ $# -ge 2 ]] || die "--runner-id requires a value"
      RUNNER_ID="$2"
      shift 2
      ;;
    --register)
      RUN_REGISTER=1
      shift
      ;;
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    --self-test)
      RUN_SELF_TEST=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "Unknown option: $1 (use --help)"
      ;;
  esac
done

command -v python3 >/dev/null 2>&1 || die "python3 (3.11+ with tomllib) is required"
[[ -f "$MANIFEST" ]] || die "Manifest not found: $MANIFEST"

run_self_test() {
  python3 - "$0" "$MANIFEST" <<'PY'
import os
import subprocess
import sys
import tomllib
from pathlib import Path

script = Path(sys.argv[1]).resolve()
manifest_path = Path(sys.argv[2]).resolve()
manifest = tomllib.loads(manifest_path.read_text(encoding="utf-8"))

builtin_labels = {"self-hosted", "linux", "macos", "windows", "x64", "arm64"}
alias_map = {
    "native-heavy": "linux-native-heavy",
    "wsl2": "linux-wsl2",
    "base": "linux-base",
    "macos-arm64": "macos-arm64",
    "windows-x64": "windows-x64",
}

def invoke(args: list[str], extra_env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
    env = dict(os.environ)
    if extra_env:
        env.update(extra_env)
    return subprocess.run(
        ["bash", str(script), *args],
        capture_output=True,
        text=True,
        env=env,
        check=False,
    )

# 1. Verify dry-run plan generation for every profile (local, ssh, and sync-labels-only).
sentinel = "awaken-" + "dryrun-placeholder-value"
for short_name, canonical in alias_map.items():
    prof = manifest["profiles"][canonical]
    custom_labels = [lbl for lbl in prof["labels"] if lbl.lower() not in builtin_labels]
    assert custom_labels, f"expected custom labels for {canonical}"

    # Local dry-run
    res_local = invoke(
        [
            "--local",
            "--profile", short_name,
            "--runner-name", f"test-{short_name}",
            "--sccache-endpoint", "http://192.0.2.16:9000",
            "--dry-run",
        ],
        extra_env={"GITHUB_RUNNER_TOKEN": sentinel},
    )
    assert res_local.returncode == 0, f"local dry-run failed for {short_name}: {res_local.stderr}"
    assert f"profile={canonical}" in res_local.stdout, res_local.stdout
    assert sentinel not in res_local.stdout and sentinel not in res_local.stderr

    # SSH dry-run with --register (must never leak token or place token on CLI)
    res_ssh = invoke(
        [
            "--ssh-host", "runner@192.0.2.10",
            "--profile", short_name,
            "--runner-name", f"remote-{short_name}",
            "--proxy", "http://127.0.0.1:10808",
            "--register",
            "--dry-run",
        ],
        extra_env={"GITHUB_RUNNER_TOKEN": sentinel},
    )
    assert res_ssh.returncode == 0, f"ssh dry-run failed for {short_name}: {res_ssh.stderr}"
    assert "runner@192.0.2.10" in res_ssh.stdout, res_ssh.stdout
    assert sentinel not in res_ssh.stdout and sentinel not in res_ssh.stderr
    assert "--token " not in res_ssh.stdout, "must never pass literal --token on CLI"

    # Sync-labels-only dry-run (must include every canonical custom label and omit built-in read-only labels)
    res_sync = invoke(
        [
            "--sync-labels-only",
            "--profile", short_name,
            "--runner-id", "42",
            "--dry-run",
        ],
        extra_env={"GITHUB_RUNNER_TOKEN": sentinel},
    )
    assert res_sync.returncode == 0, f"sync-labels dry-run failed for {short_name}: {res_sync.stderr}"
    assert "repos/awakenworks/awaken/actions/runners/42/labels" in res_sync.stdout, res_sync.stdout
    for lbl in custom_labels:
        assert f"labels[]={lbl}" in res_sync.stdout, f"missing label {lbl} for {canonical}: {res_sync.stdout}"
    for builtin in builtin_labels:
        assert f"labels[]={builtin}" not in res_sync.stdout, f"built-in label {builtin} must not be posted"
    assert sentinel not in res_sync.stdout and sentinel not in res_sync.stderr

# 2. Verify argument validation failures.
for bad_args, expected_err in [
    (["--dry-run"], "--profile is required"),
    (["--profile", "unknown-prof", "--local", "--dry-run"], "Unsupported profile"),
    (["--profile", "base", "--local", "--ssh-host", "host", "--dry-run"], "mutually exclusive"),
    (["--profile", "base", "--dry-run"], "specify --local, --ssh-host"),
    (["--profile", "base", "--sync-labels-only", "--dry-run"], "--runner-id is required"),
    (["--profile", "base", "--sync-labels-only", "--runner-id", "not-a-number", "--dry-run"], "positive integer"),
    (["--unknown-flag"], "Unknown option"),
]:
    res = invoke(bad_args)
    assert res.returncode != 0, f"expected failure for {bad_args}"
    assert expected_err in res.stderr, f"expected {expected_err!r} in stderr for {bad_args}, got: {res.stderr!r}"

print(f"add-node.sh self-test passed ({len(alias_map)} profiles, local/ssh/sync-labels/secret-safety verified)")
PY
}

if [[ "$RUN_SELF_TEST" -eq 1 ]]; then
  run_self_test
  exit 0
fi

case "$PROFILE" in
  native-heavy|linux-native-heavy)
    CANONICAL_PROFILE="linux-native-heavy"
    ;;
  wsl2|linux-wsl2)
    CANONICAL_PROFILE="linux-wsl2"
    ;;
  base|linux-base)
    CANONICAL_PROFILE="linux-base"
    ;;
  macos-arm64)
    CANONICAL_PROFILE="macos-arm64"
    ;;
  windows-x64)
    CANONICAL_PROFILE="windows-x64"
    ;;
  "")
    die "--profile is required (native-heavy|wsl2|base|macos-arm64|windows-x64)"
    ;;
  *)
    die "Unsupported profile: $PROFILE (expected native-heavy|wsl2|base|macos-arm64|windows-x64)"
    ;;
esac

if [[ "$LOCAL_MODE" -eq 1 && -n "$SSH_HOST" ]]; then
  die "--local and --ssh-host are mutually exclusive"
fi

if [[ "$SYNC_LABELS_ONLY" -eq 1 ]]; then
  [[ -n "$RUNNER_ID" ]] || die "--runner-id is required when --sync-labels-only is set"
else
  if [[ "$LOCAL_MODE" -eq 0 && -z "$SSH_HOST" ]]; then
    die "specify --local, --ssh-host <host>, or --sync-labels-only --runner-id <id>"
  fi
fi

if [[ -n "$RUNNER_ID" ]] && [[ ! "$RUNNER_ID" =~ ^[0-9]+$ ]]; then
  die "--runner-id must be a positive integer (got: $RUNNER_ID)"
fi

# Load declarative profile metadata from manifest.toml.
load_manifest_vars() {
  python3 - "$MANIFEST" "$CANONICAL_PROFILE" <<'PY'
import shlex
import sys
import tomllib
from pathlib import Path

manifest = tomllib.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
prof_name = sys.argv[2]
fleet = manifest["fleet"]
prof = manifest["profiles"][prof_name]

builtin = {"self-hosted", "linux", "macos", "windows", "x64", "arm64"}
labels = list(prof["labels"])
custom_labels = [lbl for lbl in labels if lbl.lower() not in builtin]

values = {
    "M_REPO": fleet["repository"],
    "M_SHORT_NAME": prof.get("short_name", prof_name),
    "M_OS": prof["os"],
    "M_DEFAULT_RUNNER_DIR": prof["default_runner_dir"],
    "M_DEFAULT_WORK_FOLDER": prof["default_work_folder"],
    "M_LABELS_CSV": ",".join(labels),
    "M_CUSTOM_LABELS_SPACE": " ".join(custom_labels),
}
for k, v in values.items():
    print(f"{k}={shlex.quote(v)}")
PY
}

eval "$(load_manifest_vars)"

REPO="${REPO:-$M_REPO}"
RUNNER_DIR="${RUNNER_DIR:-$M_DEFAULT_RUNNER_DIR}"
WORK_FOLDER="${WORK_FOLDER:-$M_DEFAULT_WORK_FOLDER}"

format_cmd() {
  local out="" arg escaped
  for arg in "$@"; do
    if [[ "$arg" =~ ^[A-Za-z0-9_./:@%+=,-]+$ ]]; then
      out+="${arg} "
    else
      escaped="${arg//\'/\'\\\'\'}"
      out+="'${escaped}' "
    fi
  done
  printf '%s' "${out% }"
}

sync_labels() {
  local runner_id="$1"
  local gh_cmd=(gh api -X POST "repos/${REPO}/actions/runners/${runner_id}/labels")
  local lbl
  for lbl in $M_CUSTOM_LABELS_SPACE; do
    gh_cmd+=(-f "labels[]=${lbl}")
  done

  if [[ "$DRY_RUN" -eq 1 ]]; then
    log "[dry-run] sync canonical labels for profile=${CANONICAL_PROFILE} (runner_id=${runner_id}):"
    log "[dry-run]   $(format_cmd "${gh_cmd[@]}")"
    return 0
  fi

  command -v gh >/dev/null 2>&1 || die "gh CLI is required for syncing runner labels"
  log "applying canonical custom labels [${M_CUSTOM_LABELS_SPACE}] to runner ${runner_id} in ${REPO}..."
  "${gh_cmd[@]}" >/dev/null
  log "synced labels for runner ${runner_id}: ${M_LABELS_CSV}"
}

build_provision_cmd() {
  local base_dir="$1"
  PROVISION_CMD=()
  case "$M_OS" in
    linux)
      PROVISION_CMD=(bash "${base_dir}/provision-linux.sh" --profile "$M_SHORT_NAME" --runner-dir "$RUNNER_DIR" --work-folder "$WORK_FOLDER")
      [[ -n "$RUNNER_NAME" ]] && PROVISION_CMD+=(--runner-name "$RUNNER_NAME")
      [[ -n "$SCCACHE_ENDPOINT" ]] && PROVISION_CMD+=(--sccache-endpoint "$SCCACHE_ENDPOINT")
      [[ -n "$PROXY_URL" ]] && PROVISION_CMD+=(--proxy "$PROXY_URL")
      [[ "$RUN_REGISTER" -eq 1 ]] && PROVISION_CMD+=(--register)
      PROVISION_CMD+=(--check)
      ;;
    macos)
      PROVISION_CMD=(bash "${base_dir}/provision-macos.sh" --runner-dir "$RUNNER_DIR" --work-folder "$WORK_FOLDER")
      [[ -n "$RUNNER_NAME" ]] && PROVISION_CMD+=(--runner-name "$RUNNER_NAME")
      [[ -n "$SCCACHE_ENDPOINT" ]] && PROVISION_CMD+=(--sccache-endpoint "$SCCACHE_ENDPOINT")
      [[ "$RUN_REGISTER" -eq 1 ]] && PROVISION_CMD+=(--register)
      PROVISION_CMD+=(--check)
      ;;
    windows)
      PROVISION_CMD=(pwsh -NoProfile -ExecutionPolicy Bypass -File "${base_dir}/provision-windows.ps1" -RunnerDir "$RUNNER_DIR" -WorkFolder "$WORK_FOLDER")
      [[ -n "$RUNNER_NAME" ]] && PROVISION_CMD+=(-RunnerName "$RUNNER_NAME")
      [[ -n "$SCCACHE_ENDPOINT" ]] && PROVISION_CMD+=(-SccacheEndpoint "$SCCACHE_ENDPOINT")
      [[ "$RUN_REGISTER" -eq 1 ]] && PROVISION_CMD+=(-Register)
      PROVISION_CMD+=(-Check)
      ;;
    *)
      die "Unsupported profile OS: $M_OS"
      ;;
  esac
}

run_local_provision() {
  build_provision_cmd "$SCRIPT_DIR"
  if [[ "$DRY_RUN" -eq 1 ]]; then
    if [[ "$RUN_REGISTER" -eq 1 ]]; then
      log "[dry-run] would fetch ephemeral registration token via: gh api -X POST repos/${REPO}/actions/runners/registration-token --jq .token (held in GITHUB_RUNNER_TOKEN env only)"
    fi
    log "[dry-run] local command: $(format_cmd "${PROVISION_CMD[@]}")"
    return 0
  fi

  if [[ "$RUN_REGISTER" -eq 1 && -z "${GITHUB_RUNNER_TOKEN:-}" ]]; then
    command -v gh >/dev/null 2>&1 || die "gh CLI (or pre-set GITHUB_RUNNER_TOKEN) is required for --register"
    IFS= read -r GITHUB_RUNNER_TOKEN < <(gh api -X POST "repos/${REPO}/actions/runners/registration-token" --jq .token)
    export GITHUB_RUNNER_TOKEN
  fi
  "${PROVISION_CMD[@]}"
  unset GITHUB_RUNNER_TOKEN || true
}

run_ssh_provision() {
  local remote_stage=".cache/awaken-runner-iac"
  build_provision_cmd "\$HOME/${remote_stage}"

  # Build remote command string cleanly (keep $HOME unexpanded locally so remote shell resolves it).
  local remote_cmd=""
  if [[ "$M_OS" == "windows" ]]; then
    build_provision_cmd "${remote_stage}"
    remote_cmd="$(format_cmd "${PROVISION_CMD[@]}")"
  else
    local remote_args=()
    build_provision_cmd "__REMOTE_STAGE__"
    local part
    for part in "${PROVISION_CMD[@]}"; do
      if [[ "$part" == __REMOTE_STAGE__/* ]]; then
        remote_args+=("\$HOME/${remote_stage}/${part#__REMOTE_STAGE__/}")
      else
        remote_args+=("$(printf '%q' "$part")")
      fi
    done
    remote_cmd="${remote_args[*]}"
  fi

  if [[ "$DRY_RUN" -eq 1 ]]; then
    log "[dry-run] sync IaC bundle to ${SSH_HOST}:~/${remote_stage}:"
    log "[dry-run]   tar -C $(printf '%q' "$SCRIPT_DIR") --exclude=__pycache__ -cf - . | ssh $(printf '%q' "$SSH_HOST") 'mkdir -p \$HOME/${remote_stage} && tar -xf - -C \$HOME/${remote_stage}'"
    if [[ "$RUN_REGISTER" -eq 1 ]]; then
      log "[dry-run] would fetch ephemeral registration token via gh api and pipe to remote stdin -> GITHUB_RUNNER_TOKEN env (never on CLI or disk)"
      log "[dry-run]   ssh $(printf '%q' "$SSH_HOST") 'IFS= read -r GITHUB_RUNNER_TOKEN; export GITHUB_RUNNER_TOKEN; ${remote_cmd}; unset GITHUB_RUNNER_TOKEN'"
    else
      log "[dry-run]   ssh $(printf '%q' "$SSH_HOST") '${remote_cmd}'"
    fi
    return 0
  fi

  command -v ssh >/dev/null 2>&1 || die "ssh is required for --ssh-host"
  command -v tar >/dev/null 2>&1 || die "tar is required for --ssh-host bundle sync"

  log "syncing infra/github-runners IaC bundle to ${SSH_HOST}:~/${remote_stage}..."
  tar -C "$SCRIPT_DIR" --exclude=__pycache__ -cf - . \
    | ssh "$SSH_HOST" "mkdir -p \"\$HOME/${remote_stage}\" && tar -xf - -C \"\$HOME/${remote_stage}\""

  if [[ "$RUN_REGISTER" -eq 1 ]]; then
    local reg_val="${GITHUB_RUNNER_TOKEN:-}"
    if [[ -z "$reg_val" ]]; then
      command -v gh >/dev/null 2>&1 || die "gh CLI (or pre-set GITHUB_RUNNER_TOKEN) is required for --register"
      IFS= read -r reg_val < <(gh api -X POST "repos/${REPO}/actions/runners/registration-token" --jq .token)
    fi
    log "executing remote provisioning + registration on ${SSH_HOST} (token passed via stdin only)..."
    printf '%s\n' "$reg_val" \
      | ssh "$SSH_HOST" "IFS= read -r GITHUB_RUNNER_TOKEN; export GITHUB_RUNNER_TOKEN; ${remote_cmd}; rc=\$?; unset GITHUB_RUNNER_TOKEN; exit \$rc"
    unset reg_val
  else
    log "executing remote provisioning on ${SSH_HOST}..."
    ssh "$SSH_HOST" "${remote_cmd}"
  fi
}

main() {
  log "profile=${CANONICAL_PROFILE} repo=${REPO} runner_dir=${RUNNER_DIR} work_folder=${WORK_FOLDER} labels=${M_LABELS_CSV} dry_run=${DRY_RUN}"

  if [[ "$SYNC_LABELS_ONLY" -eq 1 ]]; then
    sync_labels "$RUNNER_ID"
    return 0
  fi

  if [[ "$LOCAL_MODE" -eq 1 ]]; then
    run_local_provision
  else
    run_ssh_provision
  fi

  if [[ -n "$RUNNER_ID" ]]; then
    sync_labels "$RUNNER_ID"
  fi
}

main
