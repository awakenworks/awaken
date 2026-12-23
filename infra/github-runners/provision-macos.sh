#!/usr/bin/env bash
# Idempotent macOS arm64 provisioner for Awaken self-hosted GitHub Actions runners.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MANIFEST="${SCRIPT_DIR}/manifest.toml"
DOCTOR="${SCRIPT_DIR}/runner_doctor.py"
CANONICAL_PROFILE="macos-arm64"

RUNNER_DIR=""
WORK_FOLDER=""
MIN_FREE_GB=""
PIP_INDEX_URL=""
SCCACHE_ENDPOINT=""
RUNNER_NAME=""
DRY_RUN=0
RUN_CHECK=0
RUN_REGISTER=0

usage() {
  cat <<'EOF'
Usage: provision-macos.sh [options]

Options:
  --runner-dir <path>        Runner installation directory (default from manifest.toml)
  --work-folder <path>       Runner _work directory (default from manifest.toml)
  --min-free-gb <N>          Minimum free disk threshold in GB for disk-guard (default from manifest.toml)
  --pip-index-url <url>      Override pip index-url (default from manifest.toml)
  --sccache-endpoint <url>   Optional LAN shared sccache S3 endpoint
  --runner-name <name>       Runner name for registration
  --dry-run                  Print planned actions without mutating the host
  --check                    Run runner_doctor.py --profile macos-arm64
  --register                 Register runner using runtime GITHUB_RUNNER_TOKEN env var (never logged/saved)
  -h, --help                 Show this help message
EOF
}

log() {
  printf '[provision-macos] %s\n' "$*"
}

warn() {
  printf '[provision-macos] WARN: %s\n' "$*" >&2
}

die() {
  printf '[provision-macos] ERROR: %s\n' "$*" >&2
  exit 1
}

while [[ $# -gt 0 ]]; do
  case "$1" in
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
    --min-free-gb)
      [[ $# -ge 2 ]] || die "--min-free-gb requires a value"
      MIN_FREE_GB="$2"
      shift 2
      ;;
    --pip-index-url)
      [[ $# -ge 2 ]] || die "--pip-index-url requires a value"
      PIP_INDEX_URL="$2"
      shift 2
      ;;
    --sccache-endpoint)
      [[ $# -ge 2 ]] || die "--sccache-endpoint requires a value"
      SCCACHE_ENDPOINT="$2"
      shift 2
      ;;
    --runner-name)
      [[ $# -ge 2 ]] || die "--runner-name requires a value"
      RUNNER_NAME="$2"
      shift 2
      ;;
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    --check)
      RUN_CHECK=1
      shift
      ;;
    --register)
      RUN_REGISTER=1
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

manifest_eval() {
  python3 - "$MANIFEST" "$CANONICAL_PROFILE" <<'PY'
import shlex
import sys
import tomllib
from pathlib import Path

manifest = tomllib.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
fleet = manifest["fleet"]
prof = manifest["profiles"][sys.argv[2]]
cargo = prof["cargo_config"]
pip = prof["pip_config"]
git = prof["git_config"]
env = prof["runner_env"]

values = {
    "M_REPO_URL": fleet["repository_url"],
    "M_DEFAULT_RUNNER_DIR": prof["default_runner_dir"],
    "M_DEFAULT_WORK_FOLDER": prof["default_work_folder"],
    "M_MIN_FREE_GB": str(prof["min_free_disk_gb"]),
    "M_STALE_DIAG_DAYS": str(fleet["stale_diag_retention_days"]),
    "M_STALE_TEMP_DAYS": str(fleet["stale_temp_retention_days"]),
    "M_LABELS_CSV": ",".join(prof["labels"]),
    "M_CARGO_INCREMENTAL": "true" if cargo.get("incremental", False) else "false",
    "M_CARGO_DEV_DEBUG": str(cargo.get("dev_debug", "line-tables-only")),
    "M_CARGO_TEST_DEBUG": str(cargo.get("test_debug", "line-tables-only")),
    "M_CARGO_NET_RETRY": str(cargo.get("net_retry", 5)),
    "M_CARGO_HTTP_TIMEOUT": str(cargo.get("http_timeout", 120)),
    "M_PIP_INDEX_URL": str(pip["index_url"]),
    "M_PIP_TIMEOUT": str(pip["timeout"]),
    "M_PIP_RETRIES": str(pip["retries"]),
    "M_GIT_HTTP_VERSION": str(git["http_version"]),
    "M_GIT_POST_BUFFER": str(git["http_post_buffer"]),
    "M_GIT_LOW_SPEED_TIME": str(git["http_low_speed_time"]),
    "M_ENV_SCCACHE_CACHE_SIZE": str(env.get("SCCACHE_CACHE_SIZE", "20G")),
    "M_ENV_NEXTEST_THREADS": str(env.get("NEXTEST_TEST_THREADS", "4")),
}
for k, v in values.items():
    print(f"{k}={shlex.quote(v)}")
PY
}

eval "$(manifest_eval)"

resolve_path() {
  python3 - "$1" <<'PY'
import os, sys
from pathlib import Path
print(Path(os.path.expandvars(os.path.expanduser(sys.argv[1]))).resolve(strict=False))
PY
}

HOME_RESOLVED="$(resolve_path "$HOME")"
RUNNER_DIR="$(resolve_path "${RUNNER_DIR:-$M_DEFAULT_RUNNER_DIR}")"
WORK_FOLDER="$(resolve_path "${WORK_FOLDER:-$M_DEFAULT_WORK_FOLDER}")"
MIN_FREE_GB="${MIN_FREE_GB:-$M_MIN_FREE_GB}"
PIP_INDEX_URL="${PIP_INDEX_URL:-$M_PIP_INDEX_URL}"
RUNNER_NAME="${RUNNER_NAME:-mac-arm64-awaken-mac}"

write_file_idempotent() {
  local target="$1"
  local content="$2"
  local mode="${3:-0644}"
  if [[ "$DRY_RUN" -eq 1 ]]; then
    log "[dry-run] would ensure file: ${target} (mode ${mode})"
    return 0
  fi
  mkdir -p "$(dirname "$target")"
  local tmp
  tmp="$(mktemp "${target}.tmp.XXXXXX")"
  printf '%s' "$content" > "$tmp"
  if [[ -f "$target" ]] && cmp -s "$tmp" "$target"; then
    rm -f "$tmp"
    chmod "$mode" "$target"
    log "unchanged: ${target}"
    return 0
  fi
  chmod "$mode" "$tmp"
  mv "$tmp" "$target"
  log "updated: ${target}"
}

check_macos_prerequisites() {
  if [[ "$(uname -s)" != "Darwin" ]]; then
    if [[ "$DRY_RUN" -eq 1 ]]; then
      log "[dry-run] host OS is $(uname -s); skipping Darwin-only prerequisite execution"
      return 0
    fi
    die "provision-macos.sh must run on macOS (or pass --dry-run to preview)"
  fi

  local missing=()
  if ! xcode-select -p >/dev/null 2>&1; then
    missing+=("xcode-clt (run: xcode-select --install)")
  fi
  for tool in brew git cargo rustup cargo-nextest node pnpm python3; do
    if ! command -v "$tool" >/dev/null 2>&1; then
      missing+=("$tool")
    fi
  done
  if [[ ${#missing[@]} -gt 0 ]]; then
    warn "missing macOS runner tools: ${missing[*]}"
  else
    log "verified Xcode CLT, Homebrew, Rust, cargo-nextest, Node, pnpm, Python 3, Git"
  fi

  if command -v pmset >/dev/null 2>&1; then
    local pmset_out sleep_disabled sleep_val
    pmset_out="$(pmset -g 2>/dev/null || true)"
    sleep_disabled="$(printf '%s\n' "$pmset_out" | awk '$1 == "SleepDisabled" { print $2; exit }')"
    sleep_val="$(printf '%s\n' "$pmset_out" | awk '$1 == "sleep" { print $2; exit }')"
    if [[ "$sleep_disabled" == "1" || "$sleep_val" == "0" ]]; then
      log "verified macOS idle sleep prevention (sleep=${sleep_val:-unset}, SleepDisabled=${sleep_disabled:-unset})"
    else
      warn "macOS idle sleep is enabled (sleep=${sleep_val:-unknown}); run 'sudo pmset -c sleep 0 disablesleep 1' or start runner under 'caffeinate -dimsu'"
    fi
  fi
}

configure_git() {
  if [[ "$DRY_RUN" -eq 1 ]]; then
    log "[dry-run] would configure git http.version=${M_GIT_HTTP_VERSION}, http.postBuffer=${M_GIT_POST_BUFFER}, http.lowSpeedTime=${M_GIT_LOW_SPEED_TIME}"
    return 0
  fi
  git config --global http.version "$M_GIT_HTTP_VERSION"
  git config --global http.postBuffer "$M_GIT_POST_BUFFER"
  git config --global http.lowSpeedTime "$M_GIT_LOW_SPEED_TIME"
  log "configured global git HTTP hardening"
}

render_cargo_config() {
  local out=""
  out+="# Managed by infra/github-runners/provision-macos.sh (profile: ${CANONICAL_PROFILE})"$'\n'
  out+="[build]"$'\n'
  out+="incremental = ${M_CARGO_INCREMENTAL}"$'\n'
  out+=$'\n'"[profile.dev]"$'\n'
  out+="debug = \"${M_CARGO_DEV_DEBUG}\""$'\n'
  out+=$'\n'"[profile.test]"$'\n'
  out+="debug = \"${M_CARGO_TEST_DEBUG}\""$'\n'
  out+=$'\n'"[net]"$'\n'
  out+="retry = ${M_CARGO_NET_RETRY}"$'\n'
  out+=$'\n'"[http]"$'\n'
  out+="timeout = ${M_CARGO_HTTP_TIMEOUT}"$'\n'
  write_file_idempotent "${HOME_RESOLVED}/.cargo/config.toml" "$out" 0644
}

render_pip_config() {
  local out=""
  out+="# Managed by infra/github-runners/provision-macos.sh (profile: ${CANONICAL_PROFILE})"$'\n'
  out+="[global]"$'\n'
  out+="index-url = ${PIP_INDEX_URL}"$'\n'
  out+="timeout = ${M_PIP_TIMEOUT}"$'\n'
  out+="retries = ${M_PIP_RETRIES}"$'\n'
  write_file_idempotent "${HOME_RESOLVED}/.config/pip/pip.conf" "$out" 0644
}

render_runner_env() {
  local out=""
  out+="PATH=/opt/homebrew/bin:${HOME_RESOLVED}/.cargo/bin:${HOME_RESOLVED}/.local/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"$'\n'
  out+="SCCACHE_CACHE_SIZE=${M_ENV_SCCACHE_CACHE_SIZE}"$'\n'
  out+="NEXTEST_TEST_THREADS=${M_ENV_NEXTEST_THREADS}"$'\n'
  out+="AWAKEN_SCCACHE_ENDPOINT=${SCCACHE_ENDPOINT}"$'\n'
  if [[ -n "$SCCACHE_ENDPOINT" ]]; then
    out+="SCCACHE_ENDPOINT=${SCCACHE_ENDPOINT}"$'\n'
  fi
  write_file_idempotent "${RUNNER_DIR}/.env" "$out" 0644
}

install_disk_guard_launchagent() {
  local guard_script="${RUNNER_DIR}/awaken-disk-guard.sh"
  local plist_path="${HOME_RESOLVED}/Library/LaunchAgents/com.awaken.runner-disk-guard.plist"
  local log_dir="${HOME_RESOLVED}/Library/Logs/awaken-runner"

  local guard_body
  guard_body="$(cat <<'EOF'
#!/usr/bin/env bash
# Periodic safe disk-guard for the macOS arm64 GitHub Actions runner.
set -euo pipefail

RUNNER_DIR="${AWAKEN_RUNNER_DIR:?AWAKEN_RUNNER_DIR must be set}"
WORK_FOLDER="${AWAKEN_WORK_FOLDER:-${RUNNER_DIR}/_work}"
MIN_FREE_GB="${AWAKEN_MIN_FREE_GB:-30}"
STALE_DIAG_DAYS="${AWAKEN_STALE_DIAG_DAYS:-7}"
STALE_TEMP_DAYS="${AWAKEN_STALE_TEMP_DAYS:-2}"

REPO_CHECKOUT="${WORK_FOLDER}/awaken/awaken"
DISK_SCRIPT="${REPO_CHECKOUT}/scripts/ci/check_runner_disk.py"
DOCTOR_SCRIPT="${REPO_CHECKOUT}/infra/github-runners/runner_doctor.py"

if [[ -f "$DISK_SCRIPT" ]] && command -v python3 >/dev/null 2>&1; then
  python3 "$DISK_SCRIPT" \
    --path "$RUNNER_DIR" \
    --reclaim-runner-root "$RUNNER_DIR" \
    --min-free-gb "$MIN_FREE_GB" \
    --stale-days "$STALE_DIAG_DAYS" && exit 0 || true
fi

if [[ -f "$DOCTOR_SCRIPT" ]] && command -v python3 >/dev/null 2>&1; then
  python3 "$DOCTOR_SCRIPT" --profile macos-arm64 --runner-dir "$RUNNER_DIR" --work-folder "$WORK_FOLDER" --reclaim && exit 0 || true
fi

# Safe built-in fallback: prune expired _diag logs and _work/_temp files only.
if [[ -d "${RUNNER_DIR}/_diag" ]]; then
  find "${RUNNER_DIR}/_diag" -type f -mtime "+${STALE_DIAG_DAYS}" -delete || true
fi
if [[ -d "${WORK_FOLDER}/_temp" ]]; then
  find "${WORK_FOLDER}/_temp" -mindepth 1 -maxdepth 2 -mtime "+${STALE_TEMP_DAYS}" -exec rm -rf {} + || true
fi

free_kb="$(df -k "$RUNNER_DIR" | awk 'NR==2 {print $4}')"
free_gb="$((free_kb / 1024 / 1024))"
printf '[awaken-disk-guard] runner_dir=%s free_gb=%s min_free_gb=%s\n' "$RUNNER_DIR" "$free_gb" "$MIN_FREE_GB"
if [[ "$free_gb" -lt "$MIN_FREE_GB" ]]; then
  printf '[awaken-disk-guard] WARN: free disk (%s GB) below threshold (%s GB)\n' "$free_gb" "$MIN_FREE_GB" >&2
  exit 1
fi
EOF
)"
  write_file_idempotent "$guard_script" "$guard_body" 0755

  local plist_body
  plist_body="$(python3 - "${SCRIPT_DIR}/templates/com.awaken.runner-disk-guard.plist.tmpl" \
    "GUARD_SCRIPT=${guard_script}" \
    "RUNNER_DIR=${RUNNER_DIR}" \
    "WORK_FOLDER=${WORK_FOLDER}" \
    "MIN_FREE_GB=${MIN_FREE_GB}" \
    "STALE_DIAG_DAYS=${M_STALE_DIAG_DAYS}" \
    "STALE_TEMP_DAYS=${M_STALE_TEMP_DAYS}" \
    "LOG_DIR=${log_dir}" <<'PY'
import sys
from pathlib import Path

text = Path(sys.argv[1]).read_text(encoding="utf-8")
for pair in sys.argv[2:]:
    k, v = pair.split("=", 1)
    text = text.replace("{{" + k + "}}", v)
print(text, end="")
PY
)"
  write_file_idempotent "$plist_path" "$plist_body" 0644

  if [[ "$DRY_RUN" -eq 1 ]]; then
    log "[dry-run] would create ${log_dir} and load LaunchAgent ${plist_path} via launchctl"
    return 0
  fi
  mkdir -p "$log_dir"
  local uid
  uid="$(id -u)"
  launchctl bootout "gui/${uid}/com.awaken.runner-disk-guard" 2>/dev/null || true
  launchctl bootstrap "gui/${uid}" "$plist_path" 2>/dev/null || launchctl load -w "$plist_path"
  log "loaded LaunchAgent com.awaken.runner-disk-guard"
}

register_runner() {
  if [[ "$RUN_REGISTER" -eq 0 ]]; then
    return 0
  fi
  if [[ "$DRY_RUN" -eq 1 ]]; then
    log "[dry-run] would run ${RUNNER_DIR}/config.sh --unattended --url ${M_REPO_URL} --name ${RUNNER_NAME} --labels ${M_LABELS_CSV} --work ${WORK_FOLDER} using GITHUB_RUNNER_TOKEN env var"
    return 0
  fi
  [[ -n "${GITHUB_RUNNER_TOKEN:-}" ]] || die "--register requires GITHUB_RUNNER_TOKEN in the environment"
  [[ -x "${RUNNER_DIR}/config.sh" ]] || die "${RUNNER_DIR}/config.sh not found or not executable"
  (
    cd "$RUNNER_DIR"
    ./config.sh \
      --unattended \
      --replace \
      --url "$M_REPO_URL" \
      --token "$GITHUB_RUNNER_TOKEN" \
      --name "$RUNNER_NAME" \
      --labels "$M_LABELS_CSV" \
      --work "$WORK_FOLDER"
  )
  unset GITHUB_RUNNER_TOKEN
  log "runner registered with labels: ${M_LABELS_CSV}"
}

main() {
  log "profile=${CANONICAL_PROFILE} runner_dir=${RUNNER_DIR} work_folder=${WORK_FOLDER} min_free_gb=${MIN_FREE_GB} dry_run=${DRY_RUN}"
  check_macos_prerequisites
  if [[ "$DRY_RUN" -eq 0 ]]; then
    mkdir -p "$RUNNER_DIR" "$WORK_FOLDER"
  else
    log "[dry-run] would ensure directories: ${RUNNER_DIR}, ${WORK_FOLDER}"
  fi
  configure_git
  render_cargo_config
  render_pip_config
  render_runner_env
  install_disk_guard_launchagent
  log 'note: prevent idle sleep during long macOS jobs via `sudo pmset -c sleep 0 disablesleep 1` or run `./svc.sh start` under `caffeinate -dimsu`'
  register_runner

  if [[ "$RUN_CHECK" -eq 1 ]]; then
    log "running runner_doctor.py verification..."
    python3 "$DOCTOR" \
      --profile "$CANONICAL_PROFILE" \
      --runner-dir "$RUNNER_DIR" \
      --work-folder "$WORK_FOLDER"
  fi
}

main
