#!/usr/bin/env bash
# Fast offline Managed SDK & official toolset smoke gate.
#
# Usage: scripts/ci/check-sdk-toolset-smoke.sh [--self-test]
#
# Exercises the official TypeScript SDK agent_toolset_20260401 semantics and
# fast offline Managed SDK Oracle checks and unit self-tests for both
# TypeScript and Python without network access or Rust compilation.
set -euo pipefail

script_path="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
repo_root="${SDK_SMOKE_ROOT:-$(cd "$(dirname "$0")/../.." && pwd)}"

usage() {
  echo "usage: scripts/ci/check-sdk-toolset-smoke.sh [--self-test]" >&2
  exit 2
}

mode="run"
if [ "$#" -gt 1 ]; then
  usage
fi
if [ "$#" -eq 1 ]; then
  case "$1" in
    --self-test) mode="self-test" ;;
    *) usage ;;
  esac
fi

run_self_test() {
  local tmp rc out
  tmp="$(mktemp -d "${TMPDIR:-/tmp}/awaken-sdk-smoke-selftest.XXXXXX")"
  trap 'rm -rf "$tmp"' RETURN

  # 1. Strict argument refusal (A1/A2/A4: exit 2 + usage naming self, no trace).
  for bad_flag in --awaken-gate-argument-probe --self-tes --unknown; do
    set +e
    out="$(bash "$script_path" "$bad_flag" 2>&1)"
    rc=$?
    set -e
    if [ "$rc" -ne 2 ] || [[ "$out" != *"usage: scripts/ci/check-sdk-toolset-smoke.sh"* ]]; then
      echo "self-test FAIL: expected exit 2 + usage for $bad_flag (got rc=$rc: $out)" >&2
      return 1
    fi
  done
  set +e
  out="$(bash "$script_path" --self-test extra 2>&1)"
  rc=$?
  set -e
  if [ "$rc" -ne 2 ] || [[ "$out" != *"usage: scripts/ci/check-sdk-toolset-smoke.sh"* ]]; then
    echo "self-test FAIL: expected exit 2 + usage for extra arg (got rc=$rc: $out)" >&2
    return 1
  fi

  # 2. Fail closed when e2e/node_modules/@anthropic-ai/sdk is absent.
  mkdir -p "$tmp/missing-e2e"
  set +e
  out="$(SDK_SMOKE_ROOT="$tmp/missing-e2e" bash "$script_path" 2>&1)"
  rc=$?
  set -e
  if [ "$rc" -ne 1 ] || [[ "$out" != *"npm ci --prefix e2e"* ]]; then
    echo "self-test FAIL: expected fail-closed rc=1 + npm ci hint when e2e SDK missing (got rc=$rc: $out)" >&2
    return 1
  fi

  # 3. Fail closed when packages/managed-sdk-oracle/node_modules is absent.
  mkdir -p "$tmp/missing-oracle/e2e/node_modules/@anthropic-ai/sdk"
  cat > "$tmp/missing-oracle/e2e/managed_agent_toolset_semantics_e2e.mjs" <<'EOF'
console.log("stub toolset ok");
EOF
  set +e
  out="$(SDK_SMOKE_ROOT="$tmp/missing-oracle" bash "$script_path" 2>&1)"
  rc=$?
  set -e
  if [ "$rc" -ne 1 ] || [[ "$out" != *"pnpm install --frozen-lockfile"* ]]; then
    echo "self-test FAIL: expected fail-closed rc=1 + pnpm install hint when oracle deps missing (got rc=$rc: $out)" >&2
    return 1
  fi

  echo "OK - check-sdk-toolset-smoke self-test passed."
}

if [ "$mode" = "self-test" ]; then
  run_self_test
  exit 0
fi

cd "$repo_root"

if ! command -v node >/dev/null 2>&1; then
  echo "ERROR: node is required for SDK toolset smoke checks." >&2
  exit 1
fi
if ! command -v python3 >/dev/null 2>&1; then
  echo "ERROR: python3 is required for Managed SDK Oracle smoke checks." >&2
  exit 1
fi

if [ ! -d e2e/node_modules/@anthropic-ai/sdk ]; then
  echo "ERROR: missing e2e/node_modules/@anthropic-ai/sdk." >&2
  echo "Install E2E SDK dependencies first: npm ci --prefix e2e (or scripts/ci/doctor.sh --fix)" >&2
  exit 1
fi

echo "-> official TS SDK agent_toolset_20260401 semantics"
node e2e/managed_agent_toolset_semantics_e2e.mjs

if [ ! -d packages/managed-sdk-oracle/node_modules/@anthropic-ai/sdk-current ]; then
  echo "ERROR: missing packages/managed-sdk-oracle/node_modules/@anthropic-ai/sdk-current." >&2
  echo "Install workspace Node dependencies first: pnpm install --frozen-lockfile (or scripts/ci/doctor.sh --fix)" >&2
  exit 1
fi

echo "-> Managed SDK Oracle check (TypeScript)"
node packages/managed-sdk-oracle/src/cli.mjs check

echo "-> Managed SDK Oracle check (Python)"
python3 packages/managed-sdk-oracle/python/oracle.py check

echo "-> Managed SDK Oracle unit tests (Python)"
python3 -m unittest discover -s packages/managed-sdk-oracle/python -p "test_*.py"

echo "-> Managed SDK Oracle fast contract tests (TypeScript + Python parity)"
node --test \
  packages/managed-sdk-oracle/test/managed-bash-contract.test.mjs \
  packages/managed-sdk-oracle/test/managed-helper-contract.test.mjs \
  packages/managed-sdk-oracle/test/python-oracle.test.mjs

echo "-> Managed SDK Oracle wire lifecycle contract (TypeScript)"
node --experimental-strip-types --test \
  packages/managed-sdk-oracle/test/sdk-wire-lifecycle.test.ts

echo "✓ SDK toolset and Managed SDK Oracle offline smoke checks passed"
