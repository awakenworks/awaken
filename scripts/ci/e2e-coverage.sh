#!/usr/bin/env bash
# Changed production line coverage driven only through TypeScript/JavaScript API
# scenarios against served Rust processes.
#
# Instruments the workspace with cargo-llvm-cov (continuous mode, so profiles
# survive SIGINT/SIGKILL of spawned servers), drives every DETERMINISTIC e2e
# chain against the instrumented binary and reports line coverage. The
# real-model chain (`test:real`) is additionally run when ANTHROPIC_API_KEY /
# KIMI_API_KEY is set.
#
# Scope: coverage is measured over the code REACHABLE from the served binary.
# Files excluded below are unreachable BY DESIGN from a hermetic API E2E run — each
# with the reason; revisit an exclusion when its wiring changes. The MCP server,
# file store, local/namespace providers, and container providers are intentionally
# included: all are linked into and selected by the production composition.
#   - awaken-dispatch/src/memory{.rs,/}  in-memory reference implementation and
#     zero-IO `SessionDispatchState` kernel reused by external object-backed
#     dispatch stores; the hermetic API E2E runs the SQLite and PostgreSQL
#     dispatch stores, while in-memory paths are covered by `awaken-dispatch`
#     Rust suites.
#   - Both HTTP and sandbox stdio MCP (`ext-mcp/{stdio,plugin}.rs`,
#     `run_assembly/stdio_mcp.rs`, `mcp-wire/jsonrpc.rs`) are wired in production
#     and exercised by deterministic E2E (`mcp_configuration_e2e.mjs`), so they
#     stay inside the denominator.
#
# Usage: scripts/ci/e2e-coverage.sh [--open]   (from the repo root)
set -euo pipefail
cd "$(dirname "$0")/../.."

# `--open` was read once, at the very end of an instrumented coverage run, and
# every other argument was discarded in silence. A caller who asked for
# something this runner does not implement got a full run and no answer, which
# is the same shape as a misspelled `--open`. Admit the one flag up front.
case "${1:-}" in
  ""|--open) ;;
  *) echo "usage: scripts/ci/e2e-coverage.sh [--open]" >&2; exit 2 ;;
esac
if [ "$#" -gt 1 ]; then
  echo "usage: scripts/ci/e2e-coverage.sh [--open]" >&2
  echo "       (unexpected extra arguments: ${*:2})" >&2
  exit 2
fi

# Preserve only the two explicit live-suite inputs before the canonical
# sanitizer removes every ambient provider API key from builds and hermetic
# deterministic children. The opt-in real phase restores these values in its
# own subprocess below.
coverage_anthropic_key="${ANTHROPIC_API_KEY:-}"
coverage_kimi_key="${KIMI_API_KEY:-}"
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

# Denominator = code the SERVED binary (awaken-coordinator) can actually reach
# from an e2e run. Two exclusion classes, each principled:
#
# (1) Workspace crates NOT linked into the binary — no e2e can execute them
#     (verified with `cargo tree -p awaken-coordinator -i <crate>`):
#       store-conformance — the trait test harness, not production code.
#       runtime-examples — examples, not production composition.
#       awaken-eval — the offline benchmark/replay CLI; it is intentionally not
#                     linked into either served production composition.
#       awaken-scenario-host — the deterministic E2E fixture server. Its code is
#                     test orchestration, while the production crates it composes
#                     remain inside the denominator.
#       awaken-protocol-managed-testkit — protocol test-double crate, not linked
#                     into `awaken-cli` or `awaken-worker`.
# (2) Alternate-backend / reference / real-provider modules inside LINKED crates,
#     unreachable from a deterministic e2e by design:
#       run-ingress/memory.rs   in-memory reference impl (the server uses SQLite).
#       config-resolver/reference_stores.rs,
#                     awaken-session-contract/src/repository/reference_eval.rs,
#                     credential-vault/repo/in_memory.rs &
#                     awaken-work-store/src/inmem.rs —
#                     process-local reference adapters and conformance oracles
#                     used by tests and local fixtures; production composition
#                     injects durable SQLite/PostgreSQL repositories.
#       Object file-blob persistence and NATS wake adapters
#                     (`awaken-file-store/src/object.rs`,
#                     `awaken-coordinator/src/coordinator_persistence.rs`,
#                     `awaken-coordinator/src/runtime_authority/nats_wake.rs`,
#                     `awaken-dispatch-erasure/src/runtime_persistence.rs`) —
#                     object file-blob fallback persistence and NATS wake
#                     transports not instantiated by the hermetic API E2E run;
#                     covered by store, dispatch, and coordinator Rust tests.
#       Kubernetes container metadata (`awaken-container-contract/src/create_metadata.rs`) —
#                     pod/container creation metadata only instantiated by the K8s
#                     launcher; covered by container-contract and kubernetes gates.
#       Fixture-only unavailable worker double (`awaken-session-executor/src/unavailable_worker.rs`) —
#                     unconfigured-host test fixture fallback.
#       Library-embedding `PgTransactionResource` claimed persistence/participation
#                     adapters (`postgres_participation.rs`, `participation.rs`,
#                     `recovery.rs`, `claimed_resource.rs`, `claimed_read.rs`,
#                     `claimed_activity.rs`, `independent_scope.rs`,
#                     `reference_scope.rs`, `postgres_claimed.rs`,
#                     `claimed_persistence.rs`, `claimed_repository.rs`) —
#                     consumed by downstream in-process embedders (`awaken-flow` /
#                     `awaken-cloud`); bypassed in served binaries which select
#                     `WorkerClaimPersistence::Postgres`.
#       In-process `ReadSource::Local` / `ExecutionAuthority::Local` operator-input
#                     and prepared-command adapters (`worker/local_authority.rs`,
#                     `worker/operator_input/local.rs`,
#                     `reservation_recovery/local_prepared.rs`,
#                     `commit_epoch/local_operator.rs`, `worker_lease/local_claimed.rs`) —
#                     library/unit-test entry points with no production binary caller.
#       Library-only PostgreSQL release migration profile exporters
#                     (`migration_profiles.rs`, `release_profile.rs`) — exported for
#                     downstream release verification, never called by HTTP routes.
#       Library-only downstream-embedder OAuth credential artifact import codec
#                     (`awaken-credential-materializer/src/oauth_artifact_import.rs`) —
#                     exported for downstream Vault ingestion facades, never called
#                     by served HTTP routes; covered by crate unit tests.
#       protocol-acp/error.rs   the provider-error taxonomy (auth/rate-limit/…)
#                      only fires on a REAL CLI's output; the fake CLI cannot
#                      inject provider text, so it is unit-tested, not e2e.
#       protocol-managed/test_support.rs, session-realization/test_support.rs,
#                     credential-vault/test_support.rs, file-store/test_support.rs —
#                     feature-gated fixture composition linked only by
#                     scenario/test-support builds, never by a shipped
#                     served-process composition.
# The stage gate provisions a disposable PostgreSQL and drives the Postgres
# dispatch, history, wake, and resource-plane paths. The extended gate drives
# ACP JSON-RPC, so neither surface is excluded from changed-line evidence.
# Revisit an exclusion when its wiring changes.
# Additional exclusions (same "unreachable from a deterministic e2e by design"
# rationale as the block above; added when the extended chain landed):
#   - protocol-acp/real_acp.rs — the real external ACP CLI transport; the API E2E
#     drives the same neutral bridge through the deterministic JSON-RPC fixture.
#   - server-local/models.rs — the deterministic scenario MODEL ZOO: e2e test
#     fixtures compiled into the served binary (only the active scenario's model
#     runs per e2e). Test scaffolding, not shipped product logic.
# Reachable production modules are deliberately not excluded merely because they
# need PostgreSQL, a local OAuth/HTTP fixture, or uncommon validation input.
# Individual zero-hit lines that cannot be selected through any served API are
# reviewed in e2e_unreachable.toml. The checker validates every range/reason,
# rejects stale entries, still counts hits inside those ranges, warns above 12%,
# and caps the audited share at 15% so the manifest cannot become an unbounded
# escape hatch. Pure API E2E line coverage blocks below 90% and warns below 95%
# (while combined Rust + E2E coverage in combined-coverage.sh stays at hard 95%).
IGNORE="$(python3 scripts/ci/check_changed_e2e_line_coverage.py --print-ignore-filename-regex)"

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/tmp/awaken-e2e-coverage}"
export CARGO_LLVM_COV_TARGET_DIR="${CARGO_LLVM_COV_TARGET_DIR:-$CARGO_TARGET_DIR}"
eval "$(cargo llvm-cov show-env --sh)"
case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*)
    # MSVC cannot link instrumented proc-macro/build-script binaries with runtime
    # counter relocation (LNK1105/code 1224). Use ordinary per-process profiles;
    # the E2E harness closes server stdin so Windows performs a real graceful
    # shutdown and LLVM flushes counters instead of Node force-terminating it.
    export LLVM_PROFILE_FILE="$CARGO_LLVM_COV_TARGET_DIR/awaken-%p-%12m.profraw"
    ;;
  Darwin)
    # Relocated counters must be page-aligned. Mach-O links this workspace's
    # instrumented binaries at offsets that violate LLVM's 16 KiB requirement,
    # producing profiles that look runnable but cannot be trusted. Every harness
    # child is terminated gracefully, so ordinary per-process profiles are safe.
    export LLVM_PROFILE_FILE="$CARGO_LLVM_COV_TARGET_DIR/awaken-%p-%12m.profraw"
    ;;
  *)
    # Exporting RUSTFLAGS overrides [target.*.rustflags] from ~/.cargo/config.toml,
    # which would otherwise drop mold/lld and fall back to slow GNU ld when
    # linking the ~700 MB instrumented E2E binaries. Preserve fast linking when
    # clang and mold/lld are available on Linux x86_64.
    extra_linker_flags=""
    if [ "$(uname -s)" = Linux ] && [ "$(uname -m)" = x86_64 ]; then
      case " ${RUSTFLAGS:-} " in
        *"-fuse-ld="*) ;;
        *)
          if command -v clang >/dev/null 2>&1 && command -v mold >/dev/null 2>&1; then
            export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="${CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER:-clang}"
            extra_linker_flags=" -C link-arg=-fuse-ld=mold"
          elif command -v clang >/dev/null 2>&1 && command -v ld.lld >/dev/null 2>&1; then
            export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="${CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER:-clang}"
            extra_linker_flags=" -C link-arg=-fuse-ld=lld"
          fi
          ;;
      esac
    fi
    export RUSTFLAGS="${RUSTFLAGS:-}${extra_linker_flags} -C llvm-args=-runtime-counter-relocation"
    export LLVM_PROFILE_FILE="$CARGO_LLVM_COV_TARGET_DIR/awaken-%p-%12m%c.profraw"
    ;;
esac
if [ "${AWAKEN_COVERAGE_RESUME:-0}" = "1" ]; then
  echo "RESUME coverage profiles and instrumented build cache"
else
  if [ "${GITHUB_ACTIONS:-}" = "true" ]; then echo "::group::cargo llvm-cov clean --workspace"; fi
  cargo llvm-cov clean --workspace
  if [ "${GITHUB_ACTIONS:-}" = "true" ]; then echo "::endgroup::"; fi
  # Clear any prebuilt E2E snapshot cache so deterministic_runner rebuilds
  # matching instrumented executables inside CARGO_LLVM_COV_TARGET_DIR/debug.
  rm -rf target/e2e-prebuilt
fi

python3 scripts/ci/check_node_dependencies.py
# e2e/application_auth_e2e.mjs imports the built workspace TS packages directly;
# ensure their dist/ outputs exist when the e2e group runs standalone without
# the frontend group preceding it in the same checkout.
if [ "${GITHUB_ACTIONS:-}" = "true" ]; then echo "::group::build @awaken/server and @awaken/client-auth"; fi
pnpm --filter @awaken/server --filter @awaken/client-auth build
if [ "${GITHUB_ACTIONS:-}" = "true" ]; then echo "::endgroup::"; fi
pushd e2e >/dev/null

run_coverage_suites() {
  # package.json is the sole executable suite authority. Coverage, the release
  # gate, and the optional combined report all invoke this same graph so adding a
  # scenario cannot silently update only one runner.
  # Under coverage collection, require the MinIO object-store fixture images
  # fail-closed so a missing host image cannot silently skip PostgresObject E2E
  # and depress changed-line coverage.
  AWAKEN_E2E_REQUIRE_MINIO=1 npm run test:deterministic
  if [ "${AWAKEN_COVERAGE_REAL:-0}" = "1" ] && [ -n "${coverage_anthropic_key}${coverage_kimi_key}" ]; then
    (
      export ANTHROPIC_API_KEY="$coverage_anthropic_key" # awaken-allow(secret):
      export KIMI_API_KEY="$coverage_kimi_key" # awaken-allow(secret):
      npm run test:real
    )
  else
    echo "SKIP test:real (hermetic by default; set AWAKEN_COVERAGE_REAL=1 with a provider key to opt in)"
  fi
}

run_coverage_suites
popd >/dev/null

lcov_directory="$CARGO_LLVM_COV_TARGET_DIR/awaken-homogeneous-lcov"
# Capture the export status before parsing paths: process substitution would
# discard it and an empty array would select the checker's ungrouped fallback.
lcov_report_paths="$(
  "$coverage_python" scripts/ci/export_homogeneous_lcov.py \
    --profile-directory "$CARGO_LLVM_COV_TARGET_DIR" \
    --output-directory "$lcov_directory" \
    --ignore-filename-regex "$IGNORE"
)" || exit "$?"
if [ -z "$lcov_report_paths" ]; then
  echo "homogeneous LCOV export returned no report paths" >&2
  exit 1
fi
mapfile -t lcov_reports <<< "$lcov_report_paths"
lcov_arguments=()
for report in "${lcov_reports[@]}"; do
  lcov_arguments+=(--lcov-path "$report")
done
"$coverage_python" scripts/ci/check_changed_e2e_line_coverage.py \
  --base "${AWAKEN_COVERAGE_BASE:-origin/main}" \
  --minimum "${AWAKEN_CHANGED_E2E_MINIMUM:-0.90}" \
  --warn-below "${AWAKEN_CHANGED_E2E_WARN_BELOW:-0.95}" \
  --ignore-filename-regex "$IGNORE" \
  "${lcov_arguments[@]}" \
  --unreachable-manifest scripts/ci/e2e_unreachable.toml \
  --warn-unreachable-fraction "${AWAKEN_CHANGED_E2E_WARN_UNREACHABLE_FRACTION:-0.12}" \
  --maximum-unreachable-fraction 0.15
if [ "${1:-}" = "--open" ]; then
  echo "HTML export is unavailable for heterogeneous process profiles; use the LCOV reports in $lcov_directory"
fi
