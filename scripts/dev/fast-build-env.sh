#!/usr/bin/env bash
# Opt-in local developer fast-build environment helper for Awaken.
#
# Configures fast linkers (clang + mold/lld), compact debug info (line-tables-only),
# and 3-tier sccache fallback (LAN MinIO -> read-only Alibaba Cloud OSS -> local disk)
# purely via shell environment variables — NEVER creates or mutates .cargo/config.toml
# inside the repository (preserving check_dependency_fetch.py's ancestor-config invariant).
#
# Usage:
#   eval "$(scripts/dev/fast-build-env.sh --print-exports)"
#   source scripts/dev/fast-build-env.sh
#   scripts/dev/fast-build-env.sh --check

if [[ "${BASH_SOURCE[0]}" != "$0" ]]; then
  _awaken_fast_env_out="$("${BASH_SOURCE[0]}" --print-exports "$@")" || return $?
  eval "$_awaken_fast_env_out"
  unset _awaken_fast_env_out
  return 0
fi

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
SCCACHE_SELECTOR="${REPO_ROOT}/infra/github-runners/select_sccache_backend.py"

MODE=""
READ_ONLY=1
LAN_ENDPOINT="${AWAKEN_SCCACHE_LAN_ENDPOINT:-http://192.168.96.16:9000}"
NO_SCCACHE=0

usage() {
  printf '%s\n' \
    'Usage: fast-build-env.sh <--print-exports|--check|--self-test> [options]' \
    '' \
    'Modes:' \
    '  --print-exports            Print POSIX shell export/unset statements (for eval "$(...)")' \
    '  --check                    Inspect detected linker, sccache tier, and repo .cargo/config.toml hygiene' \
    '  --self-test                Run built-in offline verification suite' \
    '' \
    'Options:' \
    '  --readonly                 Use read-only OSS credentials only (default; protects shared CI cache)' \
    '  --read-write               Allow read-write OSS credentials if configured in env' \
    '  --lan-endpoint <url>       Override LAN MinIO endpoint (default: http://192.168.96.16:9000)' \
    '  --no-sccache               Skip sccache configuration even if sccache is installed' \
    '  -h, --help                 Show this help message'
}

die() {
  printf 'fast-build-env.sh: %s\n' "$*" >&2
  usage >&2
  exit 2
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --print-exports)
      [[ -z "$MODE" || "$MODE" == "print" ]] || die "multiple modes specified"
      MODE="print"
      shift
      ;;
    --check)
      [[ -z "$MODE" || "$MODE" == "check" ]] || die "multiple modes specified"
      MODE="check"
      shift
      ;;
    --self-test)
      [[ -z "$MODE" || "$MODE" == "self-test" ]] || die "multiple modes specified"
      MODE="self-test"
      shift
      ;;
    --readonly)
      READ_ONLY=1
      shift
      ;;
    --read-write)
      READ_ONLY=0
      shift
      ;;
    --lan-endpoint)
      [[ $# -ge 2 ]] || die "--lan-endpoint requires a value"
      LAN_ENDPOINT="$2"
      shift 2
      ;;
    --no-sccache)
      NO_SCCACHE=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "unknown option: $1"
      ;;
  esac
done

[[ -n "$MODE" ]] || MODE="print"

detect_linker() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  LINKER_DESC="default"
  LINKER_ENV_NAME=""
  LINKER_ENV_VAL=""
  RUSTFLAGS_ENV_NAME=""
  RUSTFLAGS_ENV_VAL=""

  if [[ "$os" == "Linux" ]]; then
    local target_env=""
    case "$arch" in
      x86_64) target_env="X86_64_UNKNOWN_LINUX_GNU" ;;
      aarch64|arm64) target_env="AARCH64_UNKNOWN_LINUX_GNU" ;;
    esac
    if [[ -n "$target_env" ]] && command -v clang >/dev/null 2>&1; then
      if command -v mold >/dev/null 2>&1; then
        LINKER_DESC="clang + mold (${arch})"
        LINKER_ENV_NAME="CARGO_TARGET_${target_env}_LINKER"
        LINKER_ENV_VAL="clang"
        RUSTFLAGS_ENV_NAME="CARGO_TARGET_${target_env}_RUSTFLAGS"
        RUSTFLAGS_ENV_VAL="-C link-arg=-fuse-ld=mold"
      elif command -v ld.lld >/dev/null 2>&1; then
        LINKER_DESC="clang + lld (${arch})"
        LINKER_ENV_NAME="CARGO_TARGET_${target_env}_LINKER"
        LINKER_ENV_VAL="clang"
        RUSTFLAGS_ENV_NAME="CARGO_TARGET_${target_env}_RUSTFLAGS"
        RUSTFLAGS_ENV_VAL="-C link-arg=-fuse-ld=lld"
      fi
    fi
  elif [[ "$os" == "Darwin" ]]; then
    local target_env=""
    case "$arch" in
      arm64) target_env="AARCH64_APPLE_DARWIN" ;;
      x86_64) target_env="X86_64_APPLE_DARWIN" ;;
    esac
    if [[ -n "$target_env" ]] && command -v ld64.lld >/dev/null 2>&1; then
      LINKER_DESC="ld64.lld (${arch})"
      RUSTFLAGS_ENV_NAME="CARGO_TARGET_${target_env}_RUSTFLAGS"
      RUSTFLAGS_ENV_VAL="-C link-arg=-fuse-ld=lld"
    else
      LINKER_DESC="Apple ld_prime (default, ${arch})"
    fi
  fi
}

shell_quote() {
  local val="$1"
  if [[ "$val" =~ ^[A-Za-z0-9_./:@%+=,-]+$ ]]; then
    printf '%s' "$val"
  else
    local esc="${val//\'/\'\\\'\'}"
    printf "'%s'" "$esc"
  fi
}

emit_sccache_exports() {
  if [[ "$NO_SCCACHE" -eq 1 ]]; then
    return 0
  fi
  if ! command -v sccache >/dev/null 2>&1; then
    return 0
  fi
  if [[ ! -f "$SCCACHE_SELECTOR" ]] || ! command -v python3 >/dev/null 2>&1; then
    printf 'export RUSTC_WRAPPER=%s\n' "$(shell_quote "$(command -v sccache)")"
    printf 'export CARGO_INCREMENTAL=0\n'
    return 0
  fi

  local sel_args=(--format shell --enable-rustc-wrapper)
  if [[ "$READ_ONLY" -eq 1 ]]; then
    sel_args+=(--read-only)
  fi
  AWAKEN_SCCACHE_LAN_ENDPOINT="$LAN_ENDPOINT" \
    python3 "$SCCACHE_SELECTOR" "${sel_args[@]}"
}

run_print_exports() {
  detect_linker
  printf '# Awaken opt-in local fast-build environment (no .cargo/config.toml touched)\n'
  printf 'export CARGO_PROFILE_DEV_DEBUG=line-tables-only\n'
  printf 'export CARGO_PROFILE_TEST_DEBUG=line-tables-only\n'
  if [[ -n "$LINKER_ENV_NAME" ]]; then
    printf 'export %s=%s\n' "$LINKER_ENV_NAME" "$(shell_quote "$LINKER_ENV_VAL")"
  fi
  if [[ -n "$RUSTFLAGS_ENV_NAME" ]]; then
    printf 'export %s=%s\n' "$RUSTFLAGS_ENV_NAME" "$(shell_quote "$RUSTFLAGS_ENV_VAL")"
  fi
  emit_sccache_exports
}

run_check() {
  detect_linker
  printf 'Awaken Local Fast-Build Check\n'
  printf '  os / arch       : %s / %s\n' "$(uname -s)" "$(uname -m)"
  printf '  fast linker     : %s\n' "$LINKER_DESC"
  printf '  debug info      : line-tables-only (CARGO_PROFILE_{DEV,TEST}_DEBUG)\n'
  printf '  oss mode        : %s\n' "$([[ "$READ_ONLY" -eq 1 ]] && echo 'read-only (default)' || echo 'read-write')"

  if [[ "$NO_SCCACHE" -eq 1 ]]; then
    printf '  sccache         : disabled (--no-sccache)\n'
  elif command -v sccache >/dev/null 2>&1; then
    local sel_args=(--format summary)
    [[ "$READ_ONLY" -eq 1 ]] && sel_args+=(--read-only)
    local sc_summary
    sc_summary="$(AWAKEN_SCCACHE_LAN_ENDPOINT="$LAN_ENDPOINT" python3 "$SCCACHE_SELECTOR" "${sel_args[@]}")"
    printf '  sccache binary  : %s\n' "$(command -v sccache)"
    printf '  sccache backend : %s\n' "$sc_summary"
  else
    printf '  sccache         : not installed (builds still benefit from fast linker + line-tables-only)\n'
  fi

  if [[ -e "${REPO_ROOT}/.cargo/config.toml" || -e "${REPO_ROOT}/.cargo/config" ]]; then
    printf '  repo .cargo     : WARN — %s/.cargo/config(.toml) exists (may affect cold dependency fetch checks)\n' "$REPO_ROOT"
  else
    printf '  repo .cargo     : PASS — no repo-local .cargo/config.toml present\n'
  fi
}

run_self_test() {
  python3 - "$0" "$REPO_ROOT" <<'PY'
import http.server
import os
import shutil
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

script = Path(sys.argv[1]).resolve()
repo_root = Path(sys.argv[2]).resolve()

def make_stub(bin_dir: Path, name: str) -> None:
    p = bin_dir / name
    p.write_text("#!/usr/bin/env sh\nexit 0\n", encoding="utf-8")
    p.chmod(0o755)

def make_isolated_bin(root: Path, name: str, stubs: tuple[str, ...] = ()) -> Path:
    bin_dir = root / name
    bin_dir.mkdir()
    for tool in ("bash", "sh", "uname", "dirname", "env", "python3", "cat"):
        found = shutil.which(tool)
        if found:
            target = bin_dir / tool
            if not target.exists():
                os.symlink(found, target)
    for stub in stubs:
        make_stub(bin_dir, stub)
    return bin_dir

def base_env(bin_dir: Path, extra: dict[str, str] | None = None) -> dict[str, str]:
    env = {
        "HOME": str(bin_dir.parent / "home"),
        "PATH": str(bin_dir),
    }
    if extra:
        env.update(extra)
    return env

with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    (root / "home").mkdir()

    # 1. Verify bash syntax
    syn = subprocess.run(["bash", "-n", str(script)], capture_output=True, text=True)
    assert syn.returncode == 0, syn.stderr

    # 2. With clang + mold + no sccache: selects mold, no RUSTC_WRAPPER, valid eval
    b1 = make_isolated_bin(root, "b1", ("clang", "mold"))
    res1 = subprocess.run(
        ["bash", str(script), "--print-exports"],
        env=base_env(b1),
        capture_output=True,
        text=True,
    )
    assert res1.returncode == 0, res1.stderr
    assert "export CARGO_PROFILE_DEV_DEBUG=line-tables-only" in res1.stdout
    assert "export CARGO_PROFILE_TEST_DEBUG=line-tables-only" in res1.stdout
    if os.uname().sysname == "Linux" and os.uname().machine == "x86_64":
        assert "export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=clang" in res1.stdout
        assert "export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS='-C link-arg=-fuse-ld=mold'" in res1.stdout
    assert "RUSTC_WRAPPER" not in res1.stdout

    # Eval exports in a fresh bash subshell to verify quoting
    eval_check = subprocess.run(
        ["bash", "-c", 'eval "$1" && printf "%s|%s" "$CARGO_PROFILE_DEV_DEBUG" "${CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS:-}"', "_", res1.stdout],
        capture_output=True,
        text=True,
    )
    assert eval_check.returncode == 0, eval_check.stderr
    assert eval_check.stdout.startswith("line-tables-only|")

    # 3. With clang + ld.lld (no mold): falls back to lld
    b2 = make_isolated_bin(root, "b2", ("clang", "ld.lld"))
    res2 = subprocess.run(
        ["bash", str(script), "--print-exports"],
        env=base_env(b2),
        capture_output=True,
        text=True,
    )
    assert res2.returncode == 0, res2.stderr
    if os.uname().sysname == "Linux" and os.uname().machine == "x86_64":
        assert "fuse-ld=lld" in res2.stdout

    # 4. With neither mold nor lld nor sccache: graceful fallback (only debug profile exported)
    b_none = make_isolated_bin(root, "b_none")
    res_none = subprocess.run(
        ["bash", str(script), "--print-exports"],
        env=base_env(b_none),
        capture_output=True,
        text=True,
    )
    assert res_none.returncode == 0, res_none.stderr
    assert "CARGO_PROFILE_DEV_DEBUG=line-tables-only" in res_none.stdout
    assert "RUSTC_WRAPPER" not in res_none.stdout
    assert "fuse-ld=" not in res_none.stdout

    # 5. With sccache present and unreachable LAN endpoint: falls back to local-disk & exports RUSTC_WRAPPER=sccache
    b3 = make_isolated_bin(root, "b3", ("sccache",))
    res3 = subprocess.run(
        ["bash", str(script), "--print-exports", "--lan-endpoint", "http://127.0.0.1:1"],
        env=base_env(b3, {"AWAKEN_SCCACHE_OSS_ENDPOINT": "", "AWAKEN_SCCACHE_OSS_BUCKET": ""}),
        capture_output=True,
        text=True,
    )
    assert res3.returncode == 0, res3.stderr
    assert "export RUSTC_WRAPPER=sccache" in res3.stdout
    assert "export AWAKEN_SCCACHE_TIER=local-disk" in res3.stdout

    # 6. Default read-only OSS safety: even when both RW and RO creds exist, RO is selected by default
    class _OkHandler(http.server.BaseHTTPRequestHandler):
        def do_HEAD(self) -> None:
            self.send_response(200)
            self.end_headers()
        def log_message(self, *_args: object) -> None:
            pass

    srv = http.server.HTTPServer(("127.0.0.1", 0), _OkHandler)
    port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    try:
        res_ro = subprocess.run(
            ["bash", str(script), "--print-exports", "--lan-endpoint", "http://127.0.0.1:1"],
            env=base_env(b3, {
                "AWAKEN_SCCACHE_OSS_ENDPOINT": f"http://127.0.0.1:{port}",
                "AWAKEN_SCCACHE_OSS_BUCKET": "demo-bucket",
                "AWAKEN_SCCACHE_OSS_ACCESS_KEY_ID": "rw-key-id",
                "AWAKEN_SCCACHE_OSS_SECRET_ACCESS_KEY": "rw-val",
                "AWAKEN_SCCACHE_OSS_RO_ACCESS_KEY_ID": "ro-key-id",
                "AWAKEN_SCCACHE_OSS_RO_SECRET_ACCESS_KEY": "ro-val",
            }),
            capture_output=True,
            text=True,
        )
        assert res_ro.returncode == 0, res_ro.stderr
        assert "export AWAKEN_SCCACHE_TIER=aliyun-oss-ro" in res_ro.stdout, res_ro.stdout
        assert "export AWS_ACCESS_KEY_ID=ro-key-id" in res_ro.stdout, res_ro.stdout
        assert "rw-key-id" not in res_ro.stdout
    finally:
        srv.shutdown()
        srv.server_close()

    # 7. --check reports read-only mode and never creates .cargo/config.toml
    res_chk = subprocess.run(
        ["bash", str(script), "--check", "--lan-endpoint", "http://127.0.0.1:1"],
        env=base_env(b3),
        capture_output=True,
        text=True,
    )
    assert res_chk.returncode == 0, res_chk.stderr
    assert "read-only (default)" in res_chk.stdout
    assert not (root / ".cargo" / "config.toml").exists()
    assert not (root / "home" / ".cargo" / "config.toml").exists()
    assert not (repo_root / ".cargo" / "config.toml").exists()

    # 8. Sourcing directly exports vars without exiting caller shell
    res_src = subprocess.run(
        ["bash", "-c", f'source "{script}" --no-sccache && printf "%s" "$CARGO_PROFILE_DEV_DEBUG"'],
        env=base_env(b1),
        capture_output=True,
        text=True,
    )
    assert res_src.returncode == 0, res_src.stderr
    assert res_src.stdout == "line-tables-only"

    # 9. Unknown flag refused with usage: line
    res_bad = subprocess.run(
        ["bash", str(script), "--awaken-unknown-probe"],
        env=base_env(b1),
        capture_output=True,
        text=True,
    )
    assert res_bad.returncode != 0
    assert "Usage: fast-build-env.sh" in res_bad.stderr

print("fast-build-env.sh self-test passed (quoting, mold/lld/none fallback, sccache RO safety, source mode, zero .cargo mutation)")
PY
}

case "$MODE" in
  print)
    run_print_exports
    ;;
  check)
    run_check
    ;;
  self-test)
    run_self_test
    ;;
esac
