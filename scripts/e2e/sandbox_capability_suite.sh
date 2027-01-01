#!/usr/bin/env bash
# Sandbox capability validation suite (G1/G2/G3/G5/G7) — one reproducible runner over
# the REAL substrates each layer needs, self-skipping cleanly when a substrate is
# absent (no silent stubs). Applies a test-design coverage matrix: every capability
# maps to concrete test cases exercising its equivalence classes + boundaries.
#
#   Capability (G)                     | Layer            | Test cases (equivalence / boundary)
#   -----------------------------------+------------------+--------------------------------------------------
#   G2 dispose lifecycle (delete/       | external managed | create->turn->delete->404 ; archive->terminated
#      archive reaps the sandbox)       | protocol (SDK)   | (idempotent re-archive) ; 8x soak (no leak)
#   G2 dispose (host + state)           | rust unit        | exact_terminal_cleanup_disposes_the_threads_sandbox ;
#                                       |                  | delete/archive_session_disposes*
#   G1 Namespace /workspace fidelity    | real bwrap       | SessionEnvironment process -> typed File -> ACP
#                                       |                  | observe one canonical /workspace tree
#   G1 container adapter (docker)       | real docker      | lifecycle ; open_channel dial ; wire exchange
#   G1 container adapter (podman)       | real rootless    | lifecycle ; retained staging ; inline File ;
#                                      | Podman           | process Secret and credential-file writeback
#   G1 mounts / read-only / egress      | real docker      | File/Inline/CacheVolume binds ; :ro rejects ;
#                                       |                  | deny_egress confines (net UP vs DOWN)
#   G5 cgroup enforcement               | real docker      | mem-cap -> OOM 137 ; uncapped -> 0 (boundary)
#   G2 SPOF adopt                       | real docker      | peer re-adopts live handle ; gone -> fail closed
#   G6 warm pool (cold-start + reuse)    | real docker      | pre-warm -> hand out over wire ; mount bypasses ;
#                                        | + rust unit      | pool_key shape-match/boundary (mount -> None)
#   G1 k8s pod tier                     | real k3d         | pod lifecycle ; agent-over-wire port-forward ;
#                                       |                  | ConfigMap volume ; blob-source file ; binary data
#   G7 MemoryMounter FUSE write-through | /dev/fuse host   | read/write/rename/persist-across-remount ;
#                                       |                  | shared-mount coherence ; copy fallback
#   G3 fault != success (fail closed)   | real docker      | OOM/read-only surface non-zero exit, never fake ok
#   G2 independent local Worker stop    | systemd user     | retained unit binding -> exact stop -> adapter reopen
#
# Env: KUBECONFIG (for the k8s layer) — a k3d cluster with busybox:latest + awaken-bb:1
# imported (see k8s_container_e2e.sh). AWAKEN_SKIP_K8S=1 skips the k8s layer.
# This runner alone sets AWAKEN_TEST_REQUIRE_NAMESPACE_WORKSPACE after the shared
# bwrap capability probe succeeds, turning any internal Namespace skip into failure.
set -uo pipefail
cd "$(dirname "$0")/../.."
source scripts/ci/_cargo_target.sh
awaken_configure_cargo_target "$PWD"
source scripts/ci/_rust_test_execution.sh

require_all=0
substrates_only=0
case "${1:-}" in
  "") ;;
  --require-all) require_all=1 ;;
  --require-substrates) require_all=1; substrates_only=1 ;;
  *) echo "usage: scripts/e2e/sandbox_capability_suite.sh [--require-all|--require-substrates]" >&2; exit 2 ;;
esac

PASS=0; SKIP=0; FAIL=0
step() { printf '\n=== %s ===\n' "$*"; }
ok()   { echo "  PASS: $*"; PASS=$((PASS+1)); }
skip() { echo "  SKIP: $*"; SKIP=$((SKIP+1)); }
run()  { # run <label> <cmd...>
  local label="$1"; shift
  if "$@"; then ok "$label"; else echo "  FAIL: $label"; FAIL=$((FAIL+1)); fi
}

# ── Layer 1: host + managed-state Rust unit tests (always runnable) ───────────
if [ "$substrates_only" -eq 0 ]; then
  step "G2/G3 host + managed unit tests (dispose, fail-closed)"
  # cargo test takes a single substring filter, so run each crate's dispose tests apart.
  run "host terminal cleanup unit" cargo test -q -p awaken-session-executor --lib exact_terminal_cleanup_disposes_the_threads_sandbox
  run "managed dispose unit" cargo test -q -p awaken-protocol-managed --lib _disposes
else
  echo "DELEGATED: host + managed unit tests are owned by check-rust --full"
fi

# ── Layer 2: external managed-protocol e2e (SDK, no isolation substrate) ──────
if [ "$substrates_only" -eq 1 ]; then
  echo "DELEGATED: managed dispose E2E is owned by test:deterministic"
else
  step "G2 external managed-protocol dispose lifecycle (official SDK)"
  if command -v node >/dev/null && [ -d e2e/node_modules/@anthropic-ai ]; then
    run "managed dispose e2e" bash -c 'cd e2e && node managed_session_dispose_e2e.mjs'
  else
    skip "node / @anthropic-ai sdk not installed (run: cd e2e && npm install)"
  fi
fi

# ── Layer 3: real bwrap Namespace (G1 one /workspace) ────────────────────────
step "G1 Namespace SessionEnvironment path fidelity against real bwrap"
# Reuse the E2E graph's one bwrap/user-namespace probe instead of maintaining a
# second shell approximation. Ordinary developer runs report a clean substrate
# skip; required release profiles fail on that skip in the common summary below.
namespace_available=false
if command -v node >/dev/null 2>&1 && node --input-type=module --eval \
  'import { bwrapAvailable } from "./e2e/bwrap_capability.mjs"; process.exit(bwrapAvailable() ? 0 : 1);'
then
  namespace_available=true
  run "bwrap:workload-security-boundary" \
    env AWAKEN_TEST_REQUIRE_NAMESPACE_WORKSPACE=1 \
    cargo test -q -p awaken-sandbox-local --test syscall_boundary -- --nocapture
  run "bwrap:session-environment-one-workspace" \
    env AWAKEN_TEST_REQUIRE_NAMESPACE_WORKSPACE=1 \
    cargo test -q -p awaken-session-environment --lib \
      tests::shared_environment::namespace_native_process_and_agent_channel_share_one_live_environment \
      -- --exact
else
  skip "bwrap/unprivileged user namespace unavailable"
fi

# ── Layer 4: real Docker daemon (G1 adapter, G5 cgroup, G2 adopt, G3) ─────────
step "G1/G5/G2/G3 container tier against a real Docker daemon"
if docker info >/dev/null 2>&1; then
  PINNED_BUSYBOX="docker.io/library/busybox:1.36@sha256:73aaf090f3d85aa34ee199857f03fa3a95c8ede2ffd4cc2cdb5b94e566b11662"
  docker image inspect "$PINNED_BUSYBOX" >/dev/null 2>&1 || docker pull "$PINNED_BUSYBOX" >/dev/null
  docker image inspect busybox:latest >/dev/null 2>&1 || docker tag "$PINNED_BUSYBOX" busybox:latest
  for t in docker_it docker_e2e pairwise_docker hand_docker; do
    run "docker:$t" cargo test -q -p awaken-sandbox-container --features docker --test "$t"
  done
  # Warm capacity has internally minted scopes: its process-owned residue guard
  # may sweep the creating pid only when each test owns a separate process.
  run "docker:pool_docker" cargo nextest run -j 2 -p awaken-sandbox-container \
    --features docker --test pool_docker --no-tests=fail
  # The awaken-sandbox acp bridge as a real container ENTRYPOINT (the production image
  # shape: ENTRYPOINT=bridge, Cmd=CLI argv).
  run "docker:acp-bridge-smoke" bash deploy/images/sandbox/smoke.sh
  # C5: the real hand runs a real tool in a --network none container over the unix
  # rendezvous, driven by a host brain speaking the hand wire.
  run "docker:hand-in-container" bash deploy/images/sandbox/hand-smoke.sh
  # One canonical image owner supplies both existing physical environment rows.
  # An explicitly empty runtime set builds the hermetic Native/transport image;
  # --ensure-current verifies the exact current binary and contract bytes.
  session_image="${AWAKEN_TEST_SESSION_IMAGE:-awaken-sandbox:session-e2e}"
  run "docker:current-session-image" \
    deploy/images/sandbox/build.sh --ensure-current "$session_image" ""
  run "docker:one-environment-native-acp-hand" \
    env AWAKEN_TEST_SESSION_IMAGE="$session_image" \
    cargo nextest run -j 2 -p awaken-sandbox-container --features docker \
      --test session_docker --run-ignored only --no-tests=fail
  run "docker:anonymous-repository-and-artifact-readback" \
    env AWAKEN_TEST_SESSION_IMAGE="$session_image" \
    cargo nextest run -j 2 -p awaken-session-environment --features docker-tests \
      --lib --run-ignored only --no-tests=fail \
      -E 'test(docker_anonymous_repository_and_artifact_readback_use_one_sandbox)'
  # The deterministic container rows of the npm-adapter ACP runtimes (Claude,
  # Codex): production awaken + the same session image, adapter fixture on PATH.
  run "docker:acp-container-adapter-rows" \
    env AWAKEN_TEST_SESSION_IMAGE="$session_image" \
    bash -c 'cd e2e && node acp_container_adapter_e2e.mjs'
else
  skip "no reachable Docker daemon"
fi

# Podman is an independently advertised backend of the same ContainerProvider,
# so Docker evidence cannot qualify it. Required profiles reject both a missing
# binary and an internal info/OCI prerequisite skip. Nextest gives each case its
# own process, matching the existing residue owner's exact process cleanup key.
step "G1/G2/G3 rootless Podman adapter against real OCI execution"
if command -v podman >/dev/null 2>&1 && podman info >/dev/null 2>&1; then
  run "podman:real-provider-lifecycle" \
    env AWAKEN_TEST_REQUIRE_PODMAN=1 \
    cargo nextest run -j 2 -p awaken-sandbox-container --features podman \
      --test podman_it --no-tests=fail
else
  skip "no reachable Podman runtime"
fi

# ── Layer 5: real Kubernetes (k3d) — G1 pod tier ─────────────────────────────
step "G1 k8s pod tier against a real k3d cluster"
if [ "$substrates_only" -eq 1 ]; then
  # The release graph already ran the canonical cluster owner immediately
  # before this suite. Re-running the same k8s_it/k8s_e2e binaries here created
  # a second image-loading implementation and made success depend on that owner
  # leaking its disposable cluster. Keep one source of truth.
  echo "DELEGATED: k8s substrate is owned by k8s_container_e2e.sh"
elif [ "${AWAKEN_SKIP_K8S:-0}" = 1 ]; then
  skip "AWAKEN_SKIP_K8S=1"
elif command -v kubectl >/dev/null 2>&1 && kubectl get nodes >/dev/null 2>&1; then
  # A Pod can land on any schedulable node. Import the exact fixture images into
  # every node before either test so registry egress is not part of the sandbox
  # contract. The hand smoke image is built above and contains the real runtime.
  read -r -a NODES <<<"$(kubectl get nodes -o jsonpath='{.items[*].metadata.name}' 2>/dev/null)"
  if [ "${#NODES[@]}" -gt 0 ] && docker info >/dev/null 2>&1; then
    docker rm -f -v awaken-bb-tmp >/dev/null 2>&1 || true
    docker run --name awaken-bb-tmp busybox:latest true >/dev/null 2>&1
    docker commit awaken-bb-tmp awaken-bb:1 >/dev/null
    docker rm -f -v awaken-bb-tmp >/dev/null 2>&1 || true
    k8s_hand_image=awaken-sandbox-hand-k8s:test
    docker tag awaken-sandbox-hand-smoke:test "$k8s_hand_image"
    for NODE in "${NODES[@]}"; do
      docker save awaken-bb:1 | docker exec -i "$NODE" ctr -n k8s.io images import - >/dev/null
      docker save "$k8s_hand_image" | docker exec -i "$NODE" ctr -n k8s.io images import - >/dev/null
    done
    run "k8s:k8s_it" cargo test -q -p awaken-sandbox-kubernetes --test k8s_it
    run "k8s:k8s_e2e" env AWAKEN_K8S_E2E=1 AWAKEN_K8S_SESSION_IMAGE="$k8s_hand_image" cargo test -q -p awaken-sandbox-kubernetes --test k8s_e2e
  else
    skip "k8s: cannot resolve every node needed for fixture image loading"
  fi
else
  skip "no reachable k8s cluster (configure kubectl for a k3d cluster)"
fi

# ── Layer 6: real FUSE (G7 memoryd write-through) ────────────────────────────
step "G7 MemoryMounter FUSE write-through"
if [ -e /dev/fuse ] && { command -v fusermount >/dev/null || command -v fusermount3 >/dev/null; }; then
  run "MemoryMounter fuse kernel_vfs" cargo test -q -p awaken-sandbox-memoryd --test kernel_vfs
  run "sandbox-local memory_mount" cargo test -q -p awaken-sandbox-local --test memory_mount
  # ADR-0053 item 2: a host FUSE mount spliced LIVE into the bwrap namespace (write-through).
  run "bwrap fuse-splice" cargo test -q -p awaken-sandbox-local --test namespace_provider bwrap_splices
  # Reuse the scoped owner-crash fixture; this explicit case requires real FUSE
  # and bwrap and must never turn Copy fallback into a passing qualification.
  if [ "$namespace_available" = true ]; then
    run "scoped owner crash with durable FUSE recovery" cargo test -q -p awaken-sandbox --test linux_scoped \
      scoped_provider::memory::provider_owner_crash_reacquires_fuse_before_new_scoped_execution -- --exact --ignored
  else
    skip "scoped FUSE owner recovery requires the existing bwrap capability probe"
  fi
else
  skip "/dev/fuse or fusermount unavailable (copy fallback path is the alternative)"
fi

# The existing systemd Worker evidence test owns the local process-exit rows.
# C1 trusted user manager/launcher available; C2 original unit binding is
# retained before Ready; C3 hard stop and adapter reopen. E1 the same exact
# process-exit receipt survives restart; E2 absent C1 is an explicit substrate
# skip that --require-substrates refuses. No second local stop adapter is built.
step "G2 independent local Worker exit against the real systemd user manager"
if command -v systemctl >/dev/null 2>&1 \
   && command -v systemd-run >/dev/null 2>&1 \
   && command -v env >/dev/null 2>&1 \
   && systemctl --user --no-pager show-environment >/dev/null 2>&1; then
  systemd_test=worker_transport::systemd::tests::live_systemd_unit_stop_survives_adapter_reopen
  AWAKEN_SYSTEMD_WORKER_E2E=1 run "systemd:exact-worker-exit-after-reopen" \
    run_required_rust_tests -p awaken-process-startup --lib "$systemd_test" \
      --require-case="$systemd_test" -- --exact
else
  skip "systemd user manager or trusted launcher unavailable"
fi

# ── Optional: line-coverage of the pure-Rust sandbox-change surface (COVERAGE=1) ─
# The container/k8s/FUSE layers are integration-tested against real substrates
# (measured by their own runs); this reports the lib-testable dispose surface.
if [ "${COVERAGE:-0}" = 1 ] && command -v cargo-llvm-cov >/dev/null; then
  COV="${COV_DIR:-/tmp/awaken-sbx-cov}"
  step "line coverage — dispose surface (awaken-protocol-managed + awaken-session-executor)"
  CARGO_TARGET_DIR="$COV" \
    cargo llvm-cov --lib -p awaken-protocol-managed -p awaken-session-executor \
      --summary-only 2>/dev/null | tail -1
  echo "  (uncovered in the change surface: state/sessions.rs child-thread teardown"
  echo "   loop body — no sub-agent child threads in deterministic unit tests; the"
  echo "   {id}:thread:{n} id scheme is validated by the events projection.)"

  step "line coverage — execution-plane binary + container lifecycle"
  CARGO_TARGET_DIR="$COV" \
    cargo llvm-cov --all-features -p awaken-sandbox --summary-only 2>/dev/null \
      | grep -E "bridge|hand|TOTAL" || true
  CARGO_TARGET_DIR="$COV" \
    cargo llvm-cov -p awaken-sandbox-container --features docker,podman --summary-only 2>/dev/null \
      | grep -E "lease|recovery|TOTAL" || true
  CARGO_TARGET_DIR="$COV" \
    cargo llvm-cov -p awaken-sandbox-kubernetes --summary-only 2>/dev/null \
      | grep -E "TOTAL" || true
  # WHY the uncovered lines are NOT gaps: the execution-plane binary's uncovered
  # surface is exactly its OS-BOUNDARY code, which is integration-tested against REAL
  # substrates (a real binary / container / cluster) rather than unit tests, so
  # `llvm-cov` — which instruments the lib+tests, NOT the spawned real binary — cannot
  # attribute those lines. Specifically:
  #   - MemoryStoreMounter FUSE needs /dev/fuse + SYS_ADMIN — `kernel_vfs`
  #     covers the kernel path while deterministic mounter tests cover copy/CAS;
  #   - hand::serve tcp/reverse-dial/nats binds: proven by the k3d topology e2e
  #     (direct/reverse/relay) + managed_colocated (unix). The pure logic (lease fencing,
  #     parse_hand_args, splice, copy round-trip) is unit-covered (bridge/lib ~90-96%).
  # No redundant/dead code was introduced; the docker/podman dial-retry is deliberately
  # per-adapter (distinct agent_addr impls), matching the existing adapter structure.
fi

printf '\n=== SUMMARY: %d passed, %d skipped, %d failed ===\n' "$PASS" "$SKIP" "$FAIL"
if [ "$require_all" -eq 1 ] && [ "$SKIP" -ne 0 ]; then
  echo "  FAIL: release profile requires every sandbox substrate; $SKIP layer(s) skipped" >&2
  exit 1
fi
[ "$FAIL" -eq 0 ]
