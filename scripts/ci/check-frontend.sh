#!/usr/bin/env bash
# Run frontend checks when a Node package exists.
set -euo pipefail
cd "$(dirname "$0")/../.."

# Admit the mode before doing anything. The `case` at the bottom refuses an
# unknown mode too, but only after package-manager detection and an install
# check have already run and printed; and neither guard saw a second argument
# at all, so `--quick --watch` silently ran `--quick`.
mode="${1:---full}"
case "$mode" in
  --quick|--full) ;;
  *) echo "usage: scripts/ci/check-frontend.sh [--quick|--full]" >&2; exit 2 ;;
esac
if [ "$#" -gt 1 ]; then
  echo "usage: scripts/ci/check-frontend.sh [--quick|--full]" >&2
  echo "       (this gate takes exactly one mode; '${*:2}' is not part of it)" >&2
  exit 2
fi

if [ ! -f package.json ]; then
  echo "OK - no package.json; skipping frontend checks."
  exit 0
fi

if ! command -v node >/dev/null 2>&1; then
  echo "ERROR: Node.js is required for frontend checks." >&2
  exit 1
fi

detect_pm() {
  local declared
  declared="$(node -e "const p=require('./package.json').packageManager||''; process.stdout.write(p.split('@')[0]||'')" 2>/dev/null || true)"
  case "$declared" in
    pnpm|npm|yarn|bun) printf '%s\n' "$declared"; return ;;
  esac
  if [ -f pnpm-lock.yaml ]; then printf '%s\n' pnpm; return; fi
  if [ -f package-lock.json ]; then printf '%s\n' npm; return; fi
  if [ -f yarn.lock ]; then printf '%s\n' yarn; return; fi
  if [ -f bun.lockb ]; then printf '%s\n' bun; return; fi
  printf '%s\n' npm
}

pm="$(detect_pm)"
if ! command -v "$pm" >/dev/null 2>&1; then
  echo "ERROR: package manager '$pm' is required for frontend checks." >&2
  exit 1
fi

if [ ! -d node_modules ]; then
  echo "ERROR: frontend dependencies are not installed." >&2
  case "$pm" in
    pnpm) echo "Run: pnpm install --frozen-lockfile" >&2 ;;
    npm) echo "Run: npm ci" >&2 ;;
    yarn) echo "Run: yarn install --immutable" >&2 ;;
    bun) echo "Run: bun install --frozen-lockfile" >&2 ;;
  esac
  exit 1
fi

script_exists() {
  node -e "const s=require('./package.json').scripts||{}; process.exit(s[process.argv[1]]?0:1)" "$1"
}

run_script() {
  local script="$1"
  echo "-> $pm run $script"
  "$pm" run "$script"
}

run_required() {
  local script="$1"
  if ! script_exists "$script"; then
    echo "ERROR: package.json must define a '$script' script." >&2
    exit 1
  fi
  run_script "$script"
}

run_optional() {
  local script="$1"
  if script_exists "$script"; then
    run_script "$script"
  else
    echo "SKIP - package.json has no '$script' script."
  fi
}

run_first_optional() {
  local label="$1"
  shift
  local script
  for script in "$@"; do
    if script_exists "$script"; then
      run_script "$script"
      return
    fi
  done
  echo "SKIP - package.json has no $label script."
}

run_parallel_scripts() {
  local -a scripts=("$@") pids=() logs=() names=()
  local tmpdir script idx code failed=0
  tmpdir="$(mktemp -d "${TMPDIR:-/tmp}/awaken-frontend-checks.XXXXXX")"
  trap 'rm -rf "$tmpdir"' RETURN
  for script in "${scripts[@]}"; do
    local kind="${script%%:*}" name="${script#*:}"
    if [ "$kind" = optional ] && ! script_exists "$name"; then
      echo "SKIP - package.json has no '$name' script."
      continue
    fi
    if [ "$kind" = required ] && ! script_exists "$name"; then
      echo "ERROR: package.json must define a '$name' script." >&2
      return 1
    fi
    local log="$tmpdir/${#names[@]}.log"
    names+=("$name")
    logs+=("$log")
    (
      set +e
      "$pm" run "$name" > "$log" 2>&1
      exit "$?"
    ) &
    pids+=("$!")
  done
  for idx in "${!pids[@]}"; do
    code=0
    wait "${pids[$idx]}" || code=$?
    echo "-> $pm run ${names[$idx]}"
    cat "${logs[$idx]}" 2>/dev/null || true
    if [ "$code" -ne 0 ] && [ "$failed" -eq 0 ]; then
      failed="$code"
    fi
  done
  return "$failed"
}

case "$mode" in
  --quick)
    run_first_optional "format check" format:check fmt:check check:format
    run_parallel_scripts required:lint required:typecheck optional:test
    ;;
  --full)
    run_first_optional "format check" format:check fmt:check check:format
    run_parallel_scripts required:lint required:typecheck optional:test
    run_required build
    ;;
  *)
    echo "ERROR: unknown mode: $mode (expected --quick or --full)" >&2
    exit 1
    ;;
esac
