#!/usr/bin/env bash
# Idempotent Linux provisioner for Awaken self-hosted GitHub Actions runners.
# Profiles: native-heavy (linux-native-heavy) | wsl2 (linux-wsl2) | base (linux-base)
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MANIFEST="${SCRIPT_DIR}/manifest.toml"
DOCTOR="${SCRIPT_DIR}/runner_doctor.py"

PROFILE=""
RUNNER_DIR=""
WORK_FOLDER=""
PROXY_URL=""
SCCACHE_ENDPOINT=""
PIP_INDEX_URL=""
RUNNER_NAME=""
SYSTEM_SERVICE=0
DRY_RUN=0
RUN_CHECK=0
RUN_REGISTER=0

usage() {
  cat <<'EOF'
Usage: provision-linux.sh --profile <native-heavy|wsl2|base> [options]

Options:
  --profile <name>           Required. native-heavy (linux-native-heavy), wsl2 (linux-wsl2), or base (linux-base)
  --runner-dir <path>        Runner installation directory (default from manifest.toml)
  --work-folder <path>       Runner _work directory (must be outside $HOME for wsl2)
  --proxy <url>              Optional HTTP/SOCKS proxy for GitHub git + Cargo [http]
  --sccache-endpoint <url>   Optional LAN shared sccache S3 endpoint
  --pip-index-url <url>      Override pip index-url (default from manifest.toml)
  --runner-name <name>       Runner name for service description / registration
  --system-service           Install systemd units under /etc/systemd/system instead of ~/.config/systemd/user
  --dry-run                  Print planned actions without mutating the host
  --check                    Run runner_doctor.py verification after provisioning (or standalone)
  --register                 Register runner using runtime GITHUB_RUNNER_TOKEN env var (never logged/saved)
  -h, --help                 Show this help message
EOF
}

log() {
  printf '[provision-linux] %s\n' "$*"
}

warn() {
  printf '[provision-linux] WARN: %s\n' "$*" >&2
}

die() {
  printf '[provision-linux] ERROR: %s\n' "$*" >&2
  exit 1
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --profile)
      [[ $# -ge 2 ]] || die "--profile requires a value"
      PROFILE="$2"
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
    --proxy)
      [[ $# -ge 2 ]] || die "--proxy requires a value"
      PROXY_URL="$2"
      shift 2
      ;;
    --sccache-endpoint)
      [[ $# -ge 2 ]] || die "--sccache-endpoint requires a value"
      SCCACHE_ENDPOINT="$2"
      shift 2
      ;;
    --pip-index-url)
      [[ $# -ge 2 ]] || die "--pip-index-url requires a value"
      PIP_INDEX_URL="$2"
      shift 2
      ;;
    --runner-name)
      [[ $# -ge 2 ]] || die "--runner-name requires a value"
      RUNNER_NAME="$2"
      shift 2
      ;;
    --system-service)
      SYSTEM_SERVICE=1
      shift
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
  "")
    die "--profile is required (native-heavy|wsl2|base)"
    ;;
  *)
    die "Unsupported Linux profile: $PROFILE (expected native-heavy|wsl2|base)"
    ;;
esac

command -v python3 >/dev/null 2>&1 || die "python3 (3.11+ with tomllib) is required"
[[ -f "$MANIFEST" ]] || die "Manifest not found: $MANIFEST"

# Load declarative defaults from manifest.toml using stdlib tomllib.
manifest_eval() {
  python3 - "$MANIFEST" "$CANONICAL_PROFILE" <<'PY'
import shlex
import sys
import tomllib
from pathlib import Path

manifest = tomllib.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
prof_name = sys.argv[2]
fleet = manifest["fleet"]
prof = manifest["profiles"][prof_name]
cargo = prof["cargo_config"]
pip = prof["pip_config"]
git = prof["git_config"]
env = prof["runner_env"]
wsl = prof.get("wsl2_specific", {})
wfp = prof["work_folder_policy"]

values = {
    "M_REPO": fleet["repository"],
    "M_REPO_URL": fleet["repository_url"],
    "M_RUNNER_GROUP": fleet["runner_group"],
    "M_STALE_DIAG_DAYS": str(fleet["stale_diag_retention_days"]),
    "M_STALE_TEMP_DAYS": str(fleet["stale_temp_retention_days"]),
    "M_DEFAULT_RUNNER_DIR": prof["default_runner_dir"],
    "M_DEFAULT_WORK_FOLDER": prof["default_work_folder"],
    "M_LABELS_CSV": ",".join(prof["labels"]),
    "M_MUST_OUTSIDE_HOME": "1" if wfp.get("must_be_outside_home") else "0",
    "M_CARGO_WRAPPER": str(cargo.get("rustc_wrapper", "")),
    "M_CARGO_INCREMENTAL": "true" if cargo.get("incremental", False) else "false",
    "M_CARGO_JOBS": str(cargo.get("jobs", "")),
    "M_CARGO_BUILD_DIR": str(cargo.get("build_dir", "")),
    "M_CARGO_DEV_DEBUG": str(cargo.get("dev_debug", "")),
    "M_CARGO_TEST_DEBUG": str(cargo.get("test_debug", "")),
    "M_CARGO_TARGET": str(cargo.get("target_triple", "")),
    "M_CARGO_LINKER": str(cargo.get("linker", "")),
    "M_CARGO_RUSTFLAGS": ",".join(cargo.get("rustflags", [])),
    "M_CARGO_NET_RETRY": str(cargo.get("net_retry", 5)),
    "M_CARGO_HTTP_TIMEOUT": str(cargo.get("http_timeout", 120)),
    "M_CARGO_GIT_CLI": "true" if cargo.get("net_git_fetch_with_cli", False) else "false",
    "M_PIP_INDEX_URL": str(pip["index_url"]),
    "M_PIP_TIMEOUT": str(pip["timeout"]),
    "M_PIP_RETRIES": str(pip["retries"]),
    "M_GIT_HTTP_VERSION": str(git["http_version"]),
    "M_GIT_POST_BUFFER": str(git["http_post_buffer"]),
    "M_GIT_LOW_SPEED_TIME": str(git["http_low_speed_time"]),
    "M_GIT_PROXY_KEY": str(git["optional_github_proxy_key"]),
    "M_ENV_SCCACHE_CACHE_SIZE": str(env.get("SCCACHE_CACHE_SIZE", "30G")),
    "M_ENV_NEXTEST_THREADS": str(env.get("NEXTEST_TEST_THREADS", "4")),
    "M_WSL_PY_VERSION": str(wsl.get("tool_python_version", "3.12.3")),
    "M_WSL_PY_ARCH": str(wsl.get("tool_python_arch", "x64")),
    "M_WSL_PY_SYS_BIN": str(wsl.get("tool_python_system_bin", "/usr/bin/python3")),
}
for k, v in values.items():
    print(f"{k}={shlex.quote(v)}")
PY
}

eval "$(manifest_eval)"

RUNNER_DIR="${RUNNER_DIR:-$M_DEFAULT_RUNNER_DIR}"
WORK_FOLDER="${WORK_FOLDER:-$M_DEFAULT_WORK_FOLDER}"
PIP_INDEX_URL="${PIP_INDEX_URL:-$M_PIP_INDEX_URL}"
RUNNER_NAME="${RUNNER_NAME:-$(hostname -s)-${CANONICAL_PROFILE}}"

# Resolve paths cleanly without requiring directories to already exist.
resolve_path() {
  python3 - "$1" <<'PY'
import os, sys
from pathlib import Path
print(Path(os.path.expandvars(os.path.expanduser(sys.argv[1]))).resolve(strict=False))
PY
}

HOME_RESOLVED="$(resolve_path "$HOME")"
RUNNER_DIR="$(resolve_path "$RUNNER_DIR")"
WORK_FOLDER="$(resolve_path "$WORK_FOLDER")"

# Enforce work_folder policy: for wsl2 (and whenever must_be_outside_home=1),
# reject work_folder inside $HOME so ancestor .cargo/config.toml never trips check_dependency_fetch.py.
validate_work_folder() {
  python3 - "$WORK_FOLDER" "$HOME_RESOLVED" "$CANONICAL_PROFILE" "$M_MUST_OUTSIDE_HOME" <<'PY'
import sys
from pathlib import Path

work = Path(sys.argv[1]).resolve(strict=False)
home = Path(sys.argv[2]).resolve(strict=False)
profile = sys.argv[3]
must_outside = sys.argv[4] == "1"

inside_home = work == home or home in work.parents
if must_outside and inside_home:
    print(
        f"ERROR: work_folder '{work}' is inside HOME '{home}' for profile '{profile}'. "
        "Place work_folder outside $HOME (e.g. /srv/awaken-runner/_work or /build/scratch/actions-runner/_work) "
        "so ancestor $HOME/.cargo/config.toml never trips scripts/ci/check_dependency_fetch.py.",
        file=sys.stderr,
    )
    sys.exit(1)

for ancestor in (work, *work.parents):
    for name in ("config", "config.toml"):
        candidate = ancestor / ".cargo" / name
        if candidate.exists():
            print(
                f"ERROR: work_folder '{work}' has an ancestor Cargo config at '{candidate}'. "
                "Relocate work_folder to a path with no ancestor .cargo/config.toml.",
                file=sys.stderr,
            )
            sys.exit(1)
PY
}

validate_work_folder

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

ensure_dir() {
  local dir="$1"
  if [[ "$DRY_RUN" -eq 1 ]]; then
    log "[dry-run] would ensure directory: ${dir}"
  else
    mkdir -p "$dir"
  fi
}

# 1. Validate/normalize .runner JSON (enforce LF-only, no CRLF corruption)
check_runner_json_lf() {
  local runner_json="${RUNNER_DIR}/.runner"
  if [[ ! -f "$runner_json" ]]; then
    log "note: ${runner_json} not present yet (will be created on --register)"
    return 0
  fi
  if python3 - "$runner_json" <<'PY'
import json, sys
from pathlib import Path
raw = Path(sys.argv[1]).read_bytes()
has_cr = b"\r" in raw
data = json.loads(raw.decode("utf-8-sig"))
wf = data.get("workFolder", "")
if has_cr or "\r" in wf:
    sys.exit(2)
PY
  then
    log "verified LF-only .runner JSON: ${runner_json}"
  else
    if [[ "$DRY_RUN" -eq 1 ]]; then
      log "[dry-run] would strip CR/CRLF bytes from ${runner_json} and validate JSON"
    else
      python3 - "$runner_json" <<'PY'
import json, sys
from pathlib import Path
p = Path(sys.argv[1])
raw = p.read_bytes().replace(b"\r\n", b"\n").replace(b"\r", b"")
data = json.loads(raw.decode("utf-8-sig"))
if isinstance(data.get("workFolder"), str):
    data["workFolder"] = data["workFolder"].strip()
cleaned = json.dumps(data, indent=2) + "\n"
tmp = p.with_suffix(".runner.tmp")
tmp.write_bytes(cleaned.encode("utf-8"))
tmp.replace(p)
PY
      log "normalized .runner JSON to LF-only UTF-8: ${runner_json}"
    fi
  fi
}

# 2. Render ~/.cargo/config.toml
render_cargo_config() {
  local sccache_bin=""
  if [[ -n "$M_CARGO_WRAPPER" ]]; then
    sccache_bin="$(command -v "$M_CARGO_WRAPPER" 2>/dev/null || echo "$M_CARGO_WRAPPER")"
  fi
  local out=""
  out+="# Managed by infra/github-runners/provision-linux.sh (profile: ${CANONICAL_PROFILE})"$'\n'
  out+="[build]"$'\n'
  if [[ -n "$sccache_bin" ]]; then
    out+="rustc-wrapper = \"${sccache_bin}\""$'\n'
  fi
  out+="incremental = ${M_CARGO_INCREMENTAL}"$'\n'
  if [[ -n "$M_CARGO_JOBS" ]]; then
    out+="jobs = ${M_CARGO_JOBS}"$'\n'
  fi
  if [[ -n "$M_CARGO_BUILD_DIR" ]]; then
    out+="build-dir = \"${M_CARGO_BUILD_DIR}\""$'\n'
  fi
  if [[ -n "$M_CARGO_DEV_DEBUG" ]]; then
    out+=$'\n'"[profile.dev]"$'\n'
    out+="debug = \"${M_CARGO_DEV_DEBUG}\""$'\n'
  fi
  if [[ -n "$M_CARGO_TEST_DEBUG" ]]; then
    out+=$'\n'"[profile.test]"$'\n'
    out+="debug = \"${M_CARGO_TEST_DEBUG}\""$'\n'
  fi
  if [[ -n "$M_CARGO_TARGET" && -n "$M_CARGO_LINKER" ]]; then
    if command -v "$M_CARGO_LINKER" >/dev/null 2>&1 && command -v mold >/dev/null 2>&1; then
      out+=$'\n'"[target.${M_CARGO_TARGET}]"$'\n'
      out+="linker = \"${M_CARGO_LINKER}\""$'\n'
      out+="rustflags = [\"-C\", \"link-arg=-fuse-ld=mold\"]"$'\n'
    elif [[ "$DRY_RUN" -eq 1 ]]; then
      out+=$'\n'"[target.${M_CARGO_TARGET}]"$'\n'
      out+="linker = \"${M_CARGO_LINKER}\""$'\n'
      out+="rustflags = [\"-C\", \"link-arg=-fuse-ld=mold\"]"$'\n'
    else
      warn "clang/mold not both found on PATH; omitting mold linker stanza in ~/.cargo/config.toml"
    fi
  fi
  out+=$'\n'"[net]"$'\n'
  out+="retry = ${M_CARGO_NET_RETRY}"$'\n'
  if [[ "$M_CARGO_GIT_CLI" == "true" ]]; then
    out+="git-fetch-with-cli = true"$'\n'
  fi
  out+=$'\n'"[http]"$'\n'
  out+="timeout = ${M_CARGO_HTTP_TIMEOUT}"$'\n'
  if [[ -n "$PROXY_URL" ]]; then
    out+="proxy = \"${PROXY_URL}\""$'\n'
  fi
  write_file_idempotent "${HOME_RESOLVED}/.cargo/config.toml" "$out" 0644
}

# 3. Render ~/.config/pip/pip.conf
render_pip_config() {
  local out=""
  out+="# Managed by infra/github-runners/provision-linux.sh (profile: ${CANONICAL_PROFILE})"$'\n'
  out+="[global]"$'\n'
  out+="index-url = ${PIP_INDEX_URL}"$'\n'
  out+="timeout = ${M_PIP_TIMEOUT}"$'\n'
  out+="retries = ${M_PIP_RETRIES}"$'\n'
  write_file_idempotent "${HOME_RESOLVED}/.config/pip/pip.conf" "$out" 0644
}

# 4. Configure isolated runner .gitconfig (and /etc/gitconfig proxy if requested)
configure_git() {
  local runner_gitconfig="${RUNNER_DIR}/.gitconfig"
  local out=""
  out+="# Managed by infra/github-runners/provision-linux.sh (profile: ${CANONICAL_PROFILE})"$'\n'
  out+="[http]"$'\n'
  out+=$'\t'"version = ${M_GIT_HTTP_VERSION}"$'\n'
  out+=$'\t'"postBuffer = ${M_GIT_POST_BUFFER}"$'\n'
  out+=$'\t'"lowSpeedTime = ${M_GIT_LOW_SPEED_TIME}"$'\n'
  if [[ -n "$PROXY_URL" ]]; then
    out+=$'\n'"[http \"https://github.com/\"]"$'\n'
    out+=$'\t'"proxy = ${PROXY_URL}"$'\n'
  fi
  write_file_idempotent "$runner_gitconfig" "$out" 0644

  if [[ -n "$PROXY_URL" ]]; then
    if [[ "$DRY_RUN" -eq 1 ]]; then
      log "[dry-run] would run: git config --system ${M_GIT_PROXY_KEY} ${PROXY_URL}"
    elif [[ -w /etc/gitconfig || ( ! -e /etc/gitconfig && -w /etc ) ]]; then
      git config --system "$M_GIT_PROXY_KEY" "$PROXY_URL"
      git config --system http.version "$M_GIT_HTTP_VERSION"
      git config --system http.postBuffer "$M_GIT_POST_BUFFER"
      git config --system http.lowSpeedTime "$M_GIT_LOW_SPEED_TIME"
      log "updated /etc/gitconfig with GitHub proxy and HTTP hardening"
    else
      warn "/etc/gitconfig not writable as $(id -un); proxy written to ${runner_gitconfig}. Re-run with sudo or run: sudo git config --system ${M_GIT_PROXY_KEY} ${PROXY_URL}"
    fi
  fi
}

# 5. Render runner .env
render_runner_env() {
  local runner_path="${HOME_RESOLVED}/.cargo/bin:${HOME_RESOLVED}/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
  local uid
  uid="$(id -u)"
  local out=""
  out+="PATH=${runner_path}"$'\n'
  out+="XDG_RUNTIME_DIR=/run/user/${uid}"$'\n'
  out+="DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/${uid}/bus"$'\n'
  out+="SCCACHE_CACHE_SIZE=${M_ENV_SCCACHE_CACHE_SIZE}"$'\n'
  out+="NEXTEST_TEST_THREADS=${M_ENV_NEXTEST_THREADS}"$'\n'
  out+="AWAKEN_SCCACHE_ENDPOINT=${SCCACHE_ENDPOINT}"$'\n'
  if [[ -n "$SCCACHE_ENDPOINT" ]]; then
    out+="SCCACHE_ENDPOINT=${SCCACHE_ENDPOINT}"$'\n'
  fi
  write_file_idempotent "${RUNNER_DIR}/.env" "$out" 0644
}

# 6. WSL2 (and Linux) _tool/Python/3.12.3/x64 system symlink guard
setup_python_toolcache_guard() {
  if [[ "$CANONICAL_PROFILE" != "linux-wsl2" ]]; then
    return 0
  fi
  local tool_base="${WORK_FOLDER}/_tool/Python/${M_WSL_PY_VERSION}"
  local bin_dir="${tool_base}/${M_WSL_PY_ARCH}/bin"
  local marker="${tool_base}/${M_WSL_PY_ARCH}.complete"
  local sys_py="$M_WSL_PY_SYS_BIN"

  if [[ "$DRY_RUN" -eq 1 ]]; then
    log "[dry-run] would symlink ${bin_dir}/{python,python3,python3.12} -> ${sys_py} and touch ${marker}"
    return 0
  fi
  [[ -x "$sys_py" ]] || die "System Python not found at ${sys_py}"
  mkdir -p "$bin_dir"
  ln -sfn "$sys_py" "${bin_dir}/python"
  ln -sfn "$sys_py" "${bin_dir}/python3"
  ln -sfn "$sys_py" "${bin_dir}/python3.12"
  : > "$marker"
  "${bin_dir}/python3" -c 'import ctypes; assert ctypes.__name__ == "ctypes"' \
    || die "Python ctypes verification failed via ${bin_dir}/python3"
  log "verified WSL2 _tool/Python symlink guard + ctypes import at ${bin_dir}"
}

# 6b. Pin sccache daemon TMPDIR=/tmp so ephemeral per-job .awaken.gate-tmp dirs
# never break subsequent compiles with `os error 2` after the starting job exits.
install_sccache_tmpdir_wrapper() {
  local sccache_bin="${HOME_RESOLVED}/.local/bin/sccache"
  local sccache_real="${HOME_RESOLVED}/.local/bin/sccache.real"
  if [[ "$DRY_RUN" -eq 1 ]]; then
    log "[dry-run] would ensure sccache TMPDIR=/tmp wrapper at ${sccache_bin}"
    return 0
  fi
  if [[ -L "$sccache_bin" ]]; then
    log "sccache at ${sccache_bin} is a managed symlink ($(readlink -f "$sccache_bin")); leaving wrapper unchanged"
    return 0
  fi
  if [[ -f "$sccache_bin" ]] && grep -q 'TMPDIR=/tmp' "$sccache_bin" 2>/dev/null; then
    log "unchanged: sccache TMPDIR wrapper at ${sccache_bin}"
    return 0
  fi
  if [[ -x "$sccache_bin" ]] && [[ ! -x "$sccache_real" ]]; then
    "$sccache_bin" --stop-server >/dev/null 2>&1 || true
    mv "$sccache_bin" "$sccache_real"
    if [[ "$CANONICAL_PROFILE" == "linux-wsl2" ]]; then
      cat > "$sccache_bin" <<EOF
#!/usr/bin/env bash
# Pin TMPDIR=/tmp (survives ephemeral job cleanup) and port 4228 so WSL2 mirrored
# networking never collides with native Windows sccache on default port 4226.
exec env TMPDIR=/tmp SCCACHE_SERVER_PORT=4228 "${sccache_real}" "\$@"
EOF
    else
      cat > "$sccache_bin" <<EOF
#!/usr/bin/env bash
exec env TMPDIR=/tmp "${sccache_real}" "\$@"
EOF
    fi
    chmod 0755 "$sccache_bin"
    log "installed sccache TMPDIR=/tmp wrapper at ${sccache_bin}"
  fi
}

# 6c. Rootless podman wrapper (D-Bus env for systemd runner services + optional WSL2 proxy)
install_podman_wrapper() {
  if [[ "$CANONICAL_PROFILE" == "linux-base" ]]; then
    log "profile linux-base does not require Podman; skipping rootless podman wrapper"
    return 0
  fi
  local podman_wrap="${HOME_RESOLVED}/.local/bin/podman"
  if [[ "$DRY_RUN" -eq 1 ]]; then
    log "[dry-run] would ensure rootless podman D-Bus/proxy wrapper at ${podman_wrap}"
    return 0
  fi
  if [[ ! -x /usr/bin/podman ]]; then
    warn "/usr/bin/podman not installed yet; skipping podman wrapper"
    return 0
  fi
  local content
  content="$(cat <<'WRAP'
#!/usr/bin/env bash
extra_env=()
uid="$(id -u)"
if [[ -z "${XDG_RUNTIME_DIR:-}" && -d "/run/user/${uid}" ]]; then
  extra_env+=("XDG_RUNTIME_DIR=/run/user/${uid}")
fi
if [[ -z "${DBUS_SESSION_BUS_ADDRESS:-}" && -S "/run/user/${uid}/bus" ]]; then
  extra_env+=("DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/${uid}/bus")
fi
loopback_proxy=0
proxy_port="${AWAKEN_PODMAN_PROXY_PORT:-10808}"
if [[ -z "${HTTPS_PROXY:-}${https_proxy:-}" ]] && (exec 3<>/dev/tcp/127.0.0.1/"${proxy_port}") 2>/dev/null; then
  extra_env+=(
    "HTTP_PROXY=http://127.0.0.1:${proxy_port}"
    "HTTPS_PROXY=http://127.0.0.1:${proxy_port}"
    "NO_PROXY=localhost,127.0.0.1,::1,192.168.0.0/16,10.0.0.0/8"
  )
  loopback_proxy=1
else
  for p in "${HTTP_PROXY:-}" "${http_proxy:-}" "${HTTPS_PROXY:-}" "${https_proxy:-}"; do
    if [[ "$p" =~ ^https?://(127\.0\.0\.1|localhost|\[::1\])(:|/|$) ]]; then
      loopback_proxy=1
      break
    fi
  done
fi

args=("$@")
if (( loopback_proxy == 1 )) && [[ "${1:-}" == "build" ]]; then
  has_http_proxy_flag=0
  for arg in "${@:2}"; do
    if [[ "$arg" == "--http-proxy" || "$arg" == --http-proxy=* ]]; then
      has_http_proxy_flag=1
      break
    fi
  done
  if (( has_http_proxy_flag == 0 )); then
    args=("$1" "--http-proxy=false" "${@:2}")
  fi
fi

real_podman="${AWAKEN_PODMAN_REAL_BIN:-/usr/bin/podman}"
if (( ${#extra_env[@]} > 0 )); then
  exec env "${extra_env[@]}" "$real_podman" "${args[@]}"
fi
exec "$real_podman" "${args[@]}"
WRAP
)"
  write_file_idempotent "$podman_wrap" "${content}"$'\n' 0755
}

# 6d. Verify system /usr/bin/node (bwrap sandbox requirement) and systemd user linger (Podman profiles)
ensure_linux_linger_and_system_node() {
  if [[ "$DRY_RUN" -eq 1 ]]; then
    if [[ "$CANONICAL_PROFILE" == "linux-base" ]]; then
      log "[dry-run] would verify /usr/bin/node and bwrap (linux-base does not require Podman linger)"
    else
      log "[dry-run] would verify /usr/bin/node and loginctl enable-linger $(whoami)"
    fi
    return 0
  fi
  if [[ ! -x /usr/bin/node ]]; then
    warn "/usr/bin/node missing (required by bwrap Namespace MCP stdio E2E). Install nodejs or copy standalone node binary to /usr/bin/node."
  fi
  if [[ "$CANONICAL_PROFILE" == "linux-base" ]]; then
    if ! command -v bwrap >/dev/null 2>&1; then
      warn "bwrap (bubblewrap) missing (required for linux-base / cap-base Namespace sandboxes)."
    fi
    return 0
  fi
  if command -v loginctl >/dev/null 2>&1; then
    local linger
    linger="$(loginctl show-user "$(whoami)" -p Linger --value 2>/dev/null || true)"
    if [[ "${linger,,}" != "yes" ]]; then
      warn "systemd linger is '${linger:-no}' for $(whoami); run: sudo loginctl enable-linger $(whoami)"
    fi
  fi
}

# 6e. WSL2 root mount propagation (`shared`) required by rootless podman containers
ensure_wsl2_shared_mount() {
  if [[ "$CANONICAL_PROFILE" != "linux-wsl2" ]]; then
    return 0
  fi
  if [[ "$DRY_RUN" -eq 1 ]]; then
    log '[dry-run] would ensure root mount is shared (`mount --make-rshared /` and `[boot] command=...` in /etc/wsl.conf)'
    return 0
  fi
  if command -v findmnt >/dev/null 2>&1; then
    local prop
    prop="$(findmnt -n -o PROPAGATION / 2>/dev/null || true)"
    if [[ "$prop" != *shared* ]]; then
      warn "WSL2 root mount propagation is '${prop:-unknown}'. Run as root: mount --make-rshared / && add 'command=\"mount --make-rshared /\"' under [boot] in /etc/wsl.conf"
    fi
  fi
}

# 7. Render systemd runner service & disk-guard timer
render_template() {
  local tmpl="$1"
  shift
  python3 - "$tmpl" "$@" <<'PY'
import sys
from pathlib import Path

text = Path(sys.argv[1]).read_text(encoding="utf-8")
for pair in sys.argv[2:]:
    key, val = pair.split("=", 1)
    text = text.replace("{{" + key + "}}", val)
print(text, end="")
PY
}

install_systemd_units() {
  local unit_dir wanted_by
  if [[ "$SYSTEM_SERVICE" -eq 1 ]]; then
    unit_dir="/etc/systemd/system"
    wanted_by="multi-user.target"
  else
    unit_dir="${HOME_RESOLVED}/.config/systemd/user"
    wanted_by="default.target"
  fi
  local runner_path="${HOME_RESOLVED}/.cargo/bin:${HOME_RESOLVED}/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
  local py_bin
  py_bin="$(command -v python3)"

  local runner_svc
  runner_svc="$(render_template "${SCRIPT_DIR}/templates/awaken-github-runner.service.tmpl" \
    "REPOSITORY=${M_REPO}" \
    "RUNNER_NAME=${RUNNER_NAME}" \
    "RUNNER_DIR=${RUNNER_DIR}" \
    "RUNNER_HOME=${HOME_RESOLVED}" \
    "RUNNER_GIT_CONFIG=${RUNNER_DIR}/.gitconfig" \
    "RUNNER_PATH=${runner_path}" \
    "WANTED_BY=${wanted_by}")"

  local guard_svc
  guard_svc="$(render_template "${SCRIPT_DIR}/templates/awaken-runner-disk-guard.service.tmpl" \
    "PROFILE=${CANONICAL_PROFILE}" \
    "RUNNER_HOME=${HOME_RESOLVED}" \
    "RUNNER_PATH=${runner_path}" \
    "PYTHON_BIN=${py_bin}" \
    "DOCTOR_SCRIPT=${DOCTOR}" \
    "RUNNER_DIR=${RUNNER_DIR}" \
    "WORK_FOLDER=${WORK_FOLDER}")"

  local guard_timer
  guard_timer="$(render_template "${SCRIPT_DIR}/templates/awaken-runner-disk-guard.timer.tmpl" \
    "PROFILE=${CANONICAL_PROFILE}")"

  write_file_idempotent "${unit_dir}/awaken-github-runner.service" "$runner_svc" 0644
  write_file_idempotent "${unit_dir}/awaken-runner-disk-guard.service" "$guard_svc" 0644
  write_file_idempotent "${unit_dir}/awaken-runner-disk-guard.timer" "$guard_timer" 0644

  if [[ "$DRY_RUN" -eq 1 ]]; then
    log "[dry-run] would reload systemd and enable awaken-runner-disk-guard.timer (and awaken-github-runner.service if configured)"
  elif command -v systemctl >/dev/null 2>&1; then
    local sc_args=()
    [[ "$SYSTEM_SERVICE" -eq 0 ]] && sc_args=(--user)
    if systemctl "${sc_args[@]}" daemon-reload 2>/dev/null; then
      systemctl "${sc_args[@]}" enable --now awaken-runner-disk-guard.timer 2>/dev/null || \
        warn "could not enable awaken-runner-disk-guard.timer automatically"
    else
      warn "systemd bus unavailable in current shell; run systemctl daemon-reload and enable units manually"
    fi
  fi
}

# 8. Optional non-interactive runner registration using runtime env token
register_runner() {
  if [[ "$RUN_REGISTER" -eq 0 ]]; then
    return 0
  fi
  if [[ "$DRY_RUN" -eq 1 ]]; then
    log "[dry-run] would run ${RUNNER_DIR}/config.sh --unattended --url ${M_REPO_URL} --name ${RUNNER_NAME} --labels ${M_LABELS_CSV} --work ${WORK_FOLDER} using GITHUB_RUNNER_TOKEN env var"
    return 0
  fi
  [[ -n "${GITHUB_RUNNER_TOKEN:-}" ]] || die "--register requires GITHUB_RUNNER_TOKEN in the environment (never saved to disk)"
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
  check_runner_json_lf
  log "runner registered with labels: ${M_LABELS_CSV}"
}

main() {
  log "profile=${CANONICAL_PROFILE} runner_dir=${RUNNER_DIR} work_folder=${WORK_FOLDER} dry_run=${DRY_RUN}"
  ensure_dir "$RUNNER_DIR"
  ensure_dir "$WORK_FOLDER"
  check_runner_json_lf
  render_cargo_config
  render_pip_config
  configure_git
  render_runner_env
  setup_python_toolcache_guard
  install_sccache_tmpdir_wrapper
  install_podman_wrapper
  ensure_linux_linger_and_system_node
  ensure_wsl2_shared_mount
  install_systemd_units
  register_runner

  if [[ "$RUN_CHECK" -eq 1 ]]; then
    log "running runner_doctor.py verification..."
    python3 "$DOCTOR" \
      --profile "$CANONICAL_PROFILE" \
      --runner-dir "$RUNNER_DIR" \
      --work-folder "$WORK_FOLDER" \
      --git-config "${RUNNER_DIR}/.gitconfig"
  fi
}

main
