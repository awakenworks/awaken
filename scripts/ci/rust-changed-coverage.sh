#!/usr/bin/env bash
# Early shift-left changed Rust production line coverage (L1).
#
# Runs instrumented Rust unit/integration tests ONLY for the Cargo workspace
# packages that own changed production `.rs` lines compared to the merge-base,
# surfacing uncovered code in minutes (in PR Fast / Quality Core) instead of
# waiting for the full E2E suite at the end of CI.
#
# Usage: scripts/ci/rust-changed-coverage.sh [--quick|--full|--self-test]
set -euo pipefail
cd "$(dirname "$0")/../.."

mode="${1:---quick}"
case "$mode" in
  --quick|--full|--self-test) ;;
  *)
    echo "usage: scripts/ci/rust-changed-coverage.sh [--quick|--full|--self-test]" >&2
    exit 2
    ;;
esac
if [ "$#" -gt 1 ]; then
  echo "usage: scripts/ci/rust-changed-coverage.sh [--quick|--full|--self-test]" >&2
  echo "       (unexpected extra arguments: ${*:2})" >&2
  exit 2
fi

if [ "$mode" = "--self-test" ]; then
  exec python3 scripts/ci/test_rust_changed_coverage.py
fi

source scripts/ci/_provider_environment.sh
awaken_unset_ambient_api_keys
awaken_append_repo_tools

if command -v python3 >/dev/null 2>&1 && python3 -c 'import sys' >/dev/null 2>&1; then
  coverage_python=python3
elif command -v python >/dev/null 2>&1 && python -c 'import sys' >/dev/null 2>&1; then
  coverage_python=python
else
  echo "ERROR: a working Python 3 interpreter is required" >&2
  exit 1
fi

base="${AWAKEN_COVERAGE_BASE:-origin/main}"
rust_ignore="$("$coverage_python" scripts/ci/check_changed_e2e_line_coverage.py --print-rust-ignore-filename-regex)"

changed_packages_output="$(
  "$coverage_python" scripts/ci/check_changed_e2e_line_coverage.py \
    --base "$base" \
    --ignore-filename-regex "$rust_ignore" \
    --list-changed-packages
)"
mapfile -t changed_packages <<< "$changed_packages_output"
packages=()
for pkg in "${changed_packages[@]}"; do
  [ -n "$pkg" ] && packages+=("$pkg")
done

if [ "${#packages[@]}" -eq 0 ]; then
  test_packages_output="$(
    "$coverage_python" scripts/ci/check_changed_e2e_line_coverage.py \
      --base "$base" \
      --list-changed-test-packages
  )"
  mapfile -t raw_test_packages <<< "$test_packages_output"
  test_packages=()
  for pkg in "${raw_test_packages[@]}"; do
    [ -n "$pkg" ] && test_packages+=("$pkg")
  done
  if [ "${#test_packages[@]}" -eq 0 ]; then
    echo "changed Rust unit/integration line coverage: no changed production Rust lines to measure"
    exit 0
  fi
  if [ "$mode" = "--quick" ]; then
    max_quick_packages="${AWAKEN_RUST_CHANGED_MAX_PACKAGES:-20}"
    if [ "${#test_packages[@]}" -gt "$max_quick_packages" ]; then
      echo "changed Rust test-only packages: ${#test_packages[@]} crates exceed --quick cap ($max_quick_packages); deferring to --full gate"
      exit 0
    fi
  fi
  test_pkg_args=()
  test_feature_args=()
  test_needs_sandbox_companion=0
  for pkg in "${test_packages[@]}"; do
    test_pkg_args+=(-p "$pkg")
    case "$pkg" in
      awaken-cli)
        test_feature_args+=(--features awaken-cli/container-k8s)
        test_needs_sandbox_companion=1
        ;;
      awaken-sandbox)
        test_feature_args+=(--features awaken-sandbox/hand)
        ;;
      awaken-coordinator|awaken-process-startup|awaken-sandbox-local|awaken-execution-composition|awaken-worker)
        test_needs_sandbox_companion=1
        ;;
    esac
  done
  echo "Running changed Rust test-only crate(s) without coverage instrumentation: ${test_packages[*]}"
  if [ "$test_needs_sandbox_companion" -eq 1 ]; then
    cargo build --locked --quiet --features awaken-sandbox/hand -p awaken-sandbox --bin awaken-sandbox
  fi
  cargo nextest run --locked "${test_feature_args[@]}" "${test_pkg_args[@]}"
  exit 0
fi

# In advisory --quick mode (GitHub-hosted PR Fast), avoid exceeding runner time
# limits on giant release-merge diffs touching dozens of crates; Quality / Core
# runs --full on the persistent self-hosted runner without this cap.
if [ "$mode" = "--quick" ]; then
  max_quick_packages="${AWAKEN_RUST_CHANGED_MAX_PACKAGES:-20}"
  if [ "${#packages[@]}" -gt "$max_quick_packages" ]; then
    echo "changed Rust unit/integration line coverage: ${#packages[@]} changed crates exceed --quick cap ($max_quick_packages); deferring to --full gate"
    exit 0
  fi
fi

export CARGO_TARGET_DIR="${AWAKEN_RUST_COVERAGE_TARGET_DIR:-/tmp/awaken-rust-changed-coverage}"
export CARGO_LLVM_COV_TARGET_DIR="$CARGO_TARGET_DIR"
export CARGO_BUILD_BUILD_DIR="$CARGO_TARGET_DIR"

if [ "$(uname -s)" = Linux ] && [ "$(uname -m)" = x86_64 ]; then
  case " ${RUSTFLAGS:-} " in
    *"-fuse-ld="*) ;;
    *)
      if command -v clang >/dev/null 2>&1 && command -v mold >/dev/null 2>&1; then
        export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="${CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER:-clang}"
        export RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-fuse-ld=mold"
      elif command -v clang >/dev/null 2>&1 && command -v ld.lld >/dev/null 2>&1; then
        export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="${CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER:-clang}"
        export RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-fuse-ld=lld"
      fi
      ;;
  esac
fi

mkdir -p "$CARGO_TARGET_DIR"
lcov_path="$CARGO_TARGET_DIR/rust-changed.lcov"
rm -f "$lcov_path"

pkg_args=()
feature_args=()
needs_sandbox_companion=0
for pkg in "${packages[@]}"; do
  pkg_args+=(-p "$pkg")
  case "$pkg" in
    awaken-cli)
      feature_args+=(--features awaken-cli/container-k8s)
      needs_sandbox_companion=1
      ;;
    awaken-sandbox)
      feature_args+=(--features awaken-sandbox/hand)
      ;;
    awaken-coordinator|awaken-process-startup|awaken-sandbox-local|awaken-execution-composition|awaken-worker)
      needs_sandbox_companion=1
      ;;
  esac
done

echo "Measuring changed Rust unit/integration line coverage across ${#packages[@]} crate(s): ${packages[*]}"
if [ "$needs_sandbox_companion" -eq 1 ]; then
  if [ "${GITHUB_ACTIONS:-}" = "true" ]; then echo "::group::build awaken-sandbox companion"; fi
  cargo build --locked --quiet --features awaken-sandbox/hand -p awaken-sandbox --bin awaken-sandbox
  if [ "${GITHUB_ACTIONS:-}" = "true" ]; then echo "::endgroup::"; fi
fi

if [ "${GITHUB_ACTIONS:-}" = "true" ]; then echo "::group::cargo llvm-cov nextest (${#packages[@]} crates)"; fi
cargo llvm-cov nextest \
  --locked \
  --lcov \
  --output-path "$lcov_path" \
  --ignore-filename-regex "$rust_ignore" \
  "${feature_args[@]}" \
  "${pkg_args[@]}"
if [ "${GITHUB_ACTIONS:-}" = "true" ]; then echo "::endgroup::"; fi

"$coverage_python" scripts/ci/check_changed_e2e_line_coverage.py \
  --base "$base" \
  --minimum "${AWAKEN_RUST_CHANGED_MINIMUM:-0.70}" \
  --warn-below "${AWAKEN_RUST_CHANGED_WARN_BELOW:-0.90}" \
  --min-changed-lines "${AWAKEN_RUST_CHANGED_MIN_LINES:-30}" \
  --label "changed Rust unit/integration line coverage" \
  --ignore-filename-regex "$rust_ignore" \
  --lcov-path "$lcov_path"
