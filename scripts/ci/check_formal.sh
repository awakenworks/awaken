#!/usr/bin/env bash
set -euo pipefail

readonly tlc_version="TLC2 Version 2.19 of 08 August 2024 (rev: 5a47802)"
readonly tlapm_version="763bf3c"
readonly z3_version="Z3 version 4.8.9 - 64 bit"

cd "$(dirname "$0")/../.."
source scripts/ci/_cargo_target.sh
awaken_configure_cargo_target "$PWD"
source scripts/ci/_rust_test_execution.sh
# TLAPS bundles the pinned Z3 outside a non-login PATH. Without this the Z3
# profiles below ran only when the caller's shell happened to carry it.
source scripts/ci/_provider_environment.sh
awaken_append_repo_tools

# Decide this stage's environment before it does anything long, so a missing
# tool is reported as a missing tool. Without this the same facts arrive hours
# later wearing the wrong name: an absent solver as "0 of N failed ...
# VERIFICATION FAILED", and a full filesystem as a CBMC SIGABRT on a GOTO binary
# that a short write truncated. scripts/ci/gate_tools.json declares both, and
# owns the pinned versions this file also states as shell constants above.
# A misspelling here is the worst silent fall-through in this repository:
# `--require-tool` left require_tools=0, so hours of proofs ran in permissive
# mode and the release gate reported a green formal group it had never demanded
# tools for. Admit exactly one spelling; refuse everything else before any
# receipt is written.
#
# The Kani tier: `pr` (the default, the daily gate) runs the critical harnesses
# -- every one not tagged `tier=nightly` -- and `--affected <base>` narrows it to
# the packages a change since <base> can alter (formal_plan.py). `full` (the
# nightly run, and the only receipt a release accepts) runs every harness and
# is never narrowed; a release must ask for it by name.
formal_usage="usage: scripts/ci/check_formal.sh [--require-tools] [--tier pr|full] [--affected <base>] [--scope all|kani|kani-1|kani-2|tla|tla-1|tla-2]"
require_tools=0
formal_tier=pr
formal_tier_seen=0
formal_affected=""
formal_scope=all
formal_scope_seen=0
kani_shard_index=1
kani_shard_total=1
tla_shard_index=1
tla_shard_total=1
while [ "$#" -gt 0 ]; do
  case "$1" in
    --require-tools)
      [ "$require_tools" -eq 0 ] || { echo "$formal_usage" >&2; exit 2; }
      require_tools=1
      shift
      ;;
    --tier)
      if [ "$formal_tier_seen" -ne 0 ] || [ "$#" -lt 2 ] || { [ "$2" != pr ] && [ "$2" != full ]; }; then
        echo "$formal_usage" >&2
        exit 2
      fi
      formal_tier="$2"
      formal_tier_seen=1
      shift 2
      ;;
    --affected)
      if [ -n "$formal_affected" ] || [ "$#" -lt 2 ] || [ -z "$2" ]; then
        echo "$formal_usage" >&2
        exit 2
      fi
      formal_affected="$2"
      shift 2
      ;;
    --scope)
      if [ "$formal_scope_seen" -ne 0 ] || [ "$#" -lt 2 ]; then
        echo "$formal_usage" >&2
        exit 2
      fi
      case "$2" in
        all|kani|tla)
          kani_shard_index=1
          kani_shard_total=1
          tla_shard_index=1
          tla_shard_total=1
          ;;
        kani-1)
          kani_shard_index=1
          kani_shard_total=2
          tla_shard_index=1
          tla_shard_total=1
          ;;
        kani-2)
          kani_shard_index=2
          kani_shard_total=2
          tla_shard_index=1
          tla_shard_total=1
          ;;
        tla-1)
          kani_shard_index=1
          kani_shard_total=1
          tla_shard_index=1
          tla_shard_total=2
          ;;
        tla-2)
          kani_shard_index=1
          kani_shard_total=1
          tla_shard_index=2
          tla_shard_total=2
          ;;
        *)
          echo "$formal_usage" >&2
          exit 2
          ;;
      esac
      formal_scope="$2"
      formal_scope_seen=1
      shift 2
      ;;
    *)
      echo "$formal_usage" >&2
      echo "       (unexpected argument: $1)" >&2
      exit 2
      ;;
  esac
done
if [ -n "$formal_affected" ] && [ "$formal_tier" != pr ]; then
  echo "$formal_usage" >&2
  echo "       (--affected narrows a pr run only; a full run is never narrowed)" >&2
  exit 2
fi
formal_selection=(--tier "$formal_tier")
if [ -n "$formal_affected" ]; then
  formal_selection+=(--affected "$formal_affected")
fi
formal_scope_record_args=()
if [ "$formal_scope" != all ]; then
  formal_scope_record_args=(--scope "$formal_scope")
fi

if [ "${AWAKEN_BUILD_WORKLOAD_KIND:-}" != qualification ]; then
  export AWAKEN_BUILD_WORKLOAD_KIND=formal
fi
export AWAKEN_BUILD_OBSERVATION_KIND="${AWAKEN_BUILD_OBSERVATION_KIND:-project}"

# One invocation replaces any previous receipt with Running before executing.
# Only successful artifact finalization may publish Passed. The quality workflow
# retains this file beside its existing exact-SHA timing evidence.
formal_run_record="${AWAKEN_FORMAL_RUN_EVIDENCE:-target/test-timings/formal-run.json}"
python3 scripts/ci/formal_run_evidence.py begin \
  --record "$formal_run_record" --strict "$require_tools" "${formal_selection[@]}" "${formal_scope_record_args[@]}"

missing=0
formal_tmp_root="$(mktemp -d)"
formal_artifact_dir="$(python3 scripts/ci/formal_run_evidence.py artifacts-begin --kind formal)"
formal_failure_kind=""
formal_failure_stage=""
formal_failure_subject=""
formal_failure_deadline_seconds=""
formal_body_complete=0
finish_formal_artifacts() {
  first_result=$?
  # EXIT can inherit zero when TERM arrives between successful commands. A
  # strict receipt is eligible only after the final gate command was reached.
  if [ "$formal_body_complete" -ne 1 ] && [ "$first_result" -eq 0 ]; then
    first_result=1
    formal_failure_kind="execution-failed"
    formal_failure_stage="formal-gate"
    formal_failure_subject="incomplete"
  fi
  result=$first_result
  artifact_result=0
  trap - EXIT
  python3 scripts/ci/formal_run_evidence.py artifacts-finish \
    --directory "$formal_artifact_dir" --exit-code "$first_result" || artifact_result=$?
  # A successful body cannot publish Passed when its diagnostics did not seal.
  # When the body already failed, its first cause remains authoritative.
  if [ "$first_result" -eq 0 ] && [ "$artifact_result" -ne 0 ]; then
    result=$artifact_result
    formal_failure_kind="execution-failed"
    formal_failure_stage="artifact-finalization"
    formal_failure_subject="formal"
    formal_failure_deadline_seconds=""
  fi
  if [ "$result" -ne 0 ]; then
    finish_args=(
      finish --record "$formal_run_record" --missing-tools "$missing"
      --exit-code "$result"
      --failure-kind "${formal_failure_kind:-execution-failed}"
      --failure-stage "${formal_failure_stage:-formal-gate}"
    )
    if [ -n "$formal_failure_subject" ]; then
      finish_args+=(--failure-subject "$formal_failure_subject")
    fi
    if [ -n "$formal_failure_deadline_seconds" ]; then
      finish_args+=(--deadline-seconds "$formal_failure_deadline_seconds")
    fi
    # Not-passed is diagnostic and can never qualify a release. A receipt-write
    # failure must not hide or replace the first gate failure.
    python3 scripts/ci/formal_run_evidence.py "${finish_args[@]}" || \
      echo "failed to finalize non-passing formal receipt" >&2
  elif [ "$result" -eq 0 ] && [ "$require_tools" -eq 1 ]; then
    python3 scripts/ci/formal_run_evidence.py finish \
      --record "$formal_run_record" --missing-tools "$missing" || result=$?
  fi
  if ! rm -rf "$formal_tmp_root"; then
    echo "failed to clean formal temporary directory: $formal_tmp_root" >&2
  fi
  exit "$result"
}
trap finish_formal_artifacts EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
# The canonical budget owner rejects invalid overrides. Resolve it only after
# the Running receipt and EXIT owner exist, but before any verification command.
# Causes: C1 valid budget; C2 invalid or over-ceiling override. Effects:
# E1 C1 continues with the resolved deadline; E2 C2 seals Not-passed with the
# exact configuration subject and never invokes a proof checker.
# Decision table: C1=>E1; C2=>E2. No second shell-side budget policy exists.
if ! kani_batch_timeout_seconds="$(python3 scripts/ci/formal_budget.py kani-batch-timeout-seconds)"; then
  formal_failure_kind="execution-failed"
  formal_failure_stage="cargo-kani-configuration"
  formal_failure_subject="AWAKEN_KANI_BATCH_TIMEOUT_SECONDS"
  exit 2
fi
# The bootstrap is the sole owner of compiler/backend defaults and pins.
# Freeze both physical selections before another bootstrap moves current.
kani_selection="$(scripts/ci/bootstrap_kani.sh --paths)"
mapfile -t kani_paths <<< "$kani_selection"
kani_source_dir="${kani_paths[0]}"
kani_backend_dir="${kani_paths[1]}"
export AWAKEN_KANI_BACKEND_DIR="$kani_backend_dir"
if [ -x "$kani_source_dir/scripts/cargo-kani" ]; then
  export PATH="$kani_source_dir/scripts:$kani_backend_dir:$PATH"
fi
# The driver execs external solvers (kissat) by name; they ship in the released
# bundle, which a non-login PATH does not carry. Appended, never prepended.
kani_solver_tools="$(scripts/ci/bootstrap_kani.sh --solver-tools)"
if [ -d "$kani_solver_tools" ] && [[ ":$PATH:" != *":$kani_solver_tools:"* ]]; then
  export PATH="$PATH:$kani_solver_tools"
fi

# Declared-environment preflight. It runs here, not at the top of the file:
# argument validation above must fail without side effects, and tool selection
# must stay the first physical step inside the receipt/EXIT lifecycle, so a
# preflight failure retires a stale Passed like any other gate failure.
python3 scripts/ci/gate_tools.py require --gate formal
formal_disk_stage="formal"
case "$formal_scope" in
  tla|tla-1|tla-2) formal_disk_stage="formal-tla" ;;
esac
python3 scripts/ci/gate_tools.py disk --stage "$formal_disk_stage"

# Resolve the existing TLC owner before expensive work. The real observation
# mutation check below depends on this tool, not on Kani/TLAPS completion.
tlc_available=0
tla_jar="${TLA2TOOLS_JAR:-}"
if [ -z "$tla_jar" ]; then
  user_data_root="${XDG_DATA_HOME:-${HOME}/.local/share}"
  installed_tla_jar="$user_data_root/tlaplus/tla2tools.jar"
  if [ -f "$installed_tla_jar" ]; then
    tla_jar="$installed_tla_jar"
  fi
fi
if [ "$formal_scope" != kani ] && [ "$formal_scope" != kani-1 ] && [ "$formal_scope" != kani-2 ]; then
if command -v java >/dev/null 2>&1 && [ -n "$tla_jar" ] && [ -f "$tla_jar" ]; then
  tlc_version_output="$(java -cp "$tla_jar" tlc2.TLC -version 2>&1 || true)"
  actual_tlc_version="${tlc_version_output%%$'\n'*}"
  if [ "$actual_tlc_version" != "$tlc_version" ]; then
    echo "unexpected TLC version: $actual_tlc_version" >&2
    exit 1
  fi
  tlc_available=1
  tlc_state_root="$formal_tmp_root/tlc-states"
elif [ "$require_tools" -eq 1 ]; then
  missing=1
  echo "required TLC environment unavailable before formal execution" >&2
  exit 1
fi
fi

formal_phase_budget="${AWAKEN_FORMAL_TIMEOUT_SECONDS:-86400}"

rust_trace_dir="$formal_artifact_dir/rust-traces"
rendered_trace_dir="$formal_artifact_dir/rendered-traces"
observation_trace_dir="$formal_artifact_dir/session-observations/raw"
observation_rendered_dir="$formal_artifact_dir/session-observations/rendered"

python3 scripts/ci/check_feature_coverage.py --require-complete
python3 scripts/ci/check_formal_coverage.py --require-complete \
  --require-guardrail G42 \
  --require-guardrail G43
python3 scripts/ci/formal_budget.py --self-test
python3 scripts/ci/tla_shards.py --self-test
python3 scripts/ci/formal_ledger.py --self-test
python3 scripts/ci/formal_plan.py --self-test
python3 scripts/ci/formal_vacuity.py --self-test
python3 scripts/ci/formal_inventory.py --self-test
python3 scripts/ci/test_formal_profile.py
python3 scripts/ci/test_formal_run_evidence.py
python3 scripts/ci/test_bootstrap_kani.py
python3 scripts/release/verification_manifest.py self-test
python3 scripts/ci/test_formal_surface.py
python3 scripts/ci/check_formal_surface.py --require-complete
python3 scripts/ci/check_formal_web_surface.py
python3 scripts/ci/check_proof_boundaries.py
python3 scripts/ci/check_formal_mutations.py
# Mutation adequacy is a full-tier (nightly/release) check. The validators'
# own self-tests above hold their rejection classes every run (the Kani batch
# loop is test_formal_profile row P4); these three mutants hold the remaining
# strict-CI wiring rules check_formal_coverage reads from this file.
if [ "$formal_tier" = full ]; then
  python3 scripts/ci/check_formal_mutations.py --gate-mutants
fi

# Framework fixtures execute the original initialization and inherit PATH.
# Install this one heavy-Java adapter only after those metadata/receipt checks;
# actual trace/model Java below must still cross the original phase admission.
if [ "${AWAKEN_ADMISSION_PHASE_MODE:-}" = 1 ]; then
  [[ "$formal_phase_budget" =~ ^[1-9][0-9]*$ ]] || { echo 'invalid formal phase budget' >&2; exit 2; }
  # Python mutation drivers also launch Java. This scoped argv adapter enters
  # the SAME host/deadline owners; it is removed with the existing temp root.
  if [ "$tlc_available" -eq 1 ]; then
    original_java="$(command -v java)"
    phase_tools="$formal_tmp_root/admitted-tools"
    mkdir -p "$phase_tools"
    {
      printf '#!/usr/bin/env bash\nset -euo pipefail\nsource %q\n' "$PWD/scripts/ci/_deadline.sh"
      printf 'if [ "${AWAKEN_CARGO_ADMITTED:-}" = 1 ]; then exec %q "$@"; fi\n' "$original_java"
      printf 'java_budget="${AWAKEN_JAVA_POST_ADMIT_TIMEOUT_SECONDS:-%s}"\n' "$formal_phase_budget"
      printf 'if ! [[ "$java_budget" =~ ^[1-9][0-9]*$ ]] || [ "$java_budget" -gt %s ]; then java_budget=%s; fi\n' "$formal_phase_budget" "$formal_phase_budget"
      printf 'run_with_deadline --admit "$java_budget" %q "$@"\n' "$original_java"
    } > "$phase_tools/java"
    chmod 700 "$phase_tools/java"
    export PATH="$phase_tools:$PATH"
    export AWAKEN_JAVA_ADMISSION_WRAPPER=1
  fi
fi

if [ "$formal_scope" != kani ] && [ "$formal_scope" != kani-1 ] && [ "$formal_scope" != kani-2 ] && [ "$formal_scope" != tla-2 ]; then
# Every Rust witness below uses the existing required executor: the SAME
# authored Cargo argv is listed and run, an empty whole-call selection fails,
# and all named outcomes must pass without a skipped/ignored selected case.
# Empty individual targets do not fail a nonempty complete Cargo invocation.
# Critical moved-owner calls declare their existing cases here: a matching
# neighbor must not hide a missing semantic witness in a broad filter.
# Bind the abstract one-owner/waiting-follower theorem to the production
# TaskRegistry phase across timeout, cooperative, and caller-cancellation rows.
# The successful row requires two independent followers; the cancellation row
# proves dropping the initiating Future cannot drop the unique drain owner.
run_required_rust_tests -p awaken-service-lifecycle --test service_lifecycle \
  concurrent_shutdown_cannot_return_before_the_active_drain_finishes -- --exact
run_required_rust_tests -p awaken-service-lifecycle --test service_lifecycle \
  concurrent_shutdown_followers_wait_for_successful_active_drain -- --exact
run_required_rust_tests -p awaken-service-lifecycle --test service_lifecycle \
  cancelled_shutdown_caller_cannot_orphan_the_active_drain -- --exact

# The abstract network algebra is not Rust String/Vec refinement. Exercise the
# actual owner and frozen SQLite root alongside its TLAPS/TLC checks below.
run_required_rust_tests -p awaken-protocol-managed --lib projection_publish_decision_covers_cache_and_source_fences
run_required_rust_tests -p awaken-session-configuration-contract --lib network_policy::tests
run_required_rust_tests -p awaken-session-application --lib profiled_session_creation_enforces_publication_and_upfront_inputs
run_required_rust_tests -p awaken-session-application --lib realization::publication::collection_tests
# The executable-refresh theorem abstracts async trait dispatch and application
# side effects. Inject failure at independent production consumers and require
# every downstream handler, mutation and launch counter to remain untouched.
run_required_rust_tests -p awaken-coordinator --lib failed_refresh_never_enters_shared_inventory_or_warmup_handlers
run_required_rust_tests -p awaken-session-application --lib admission_surfaces_dispatch_failure_and_preserves_retryable_intent
run_required_rust_tests -p awaken-deployment-application --lib scheduler_refresh_failure_precedes_candidate_mutation_and_launch
run_required_rust_tests -p awaken-session-application-contract --lib \
  executable_projection::tests::paired_refresh_capability_covers_every_domain_outcome
# ManagementAuditIntent abstracts the repository and Axum middleware boundary.
# Require the canonical protected router to attempt durable intent persistence
# and leave its observable business handler untouched on repository failure.
run_required_rust_tests -p awaken-control --lib \
  durable_audit_failure_blocks_business_through_canonical_management_router
# Bind successful completion and its failure window to the same public router,
# canonical repository port, and real SQLite durable audit owner.
run_required_rust_tests -p awaken-control --lib management_audit_completion_
run_required_rust_tests -p awaken-durable-projection --lib install_reconciliation_covers_cursor_and_authority_outcomes
run_required_rust_tests -p awaken-durable-projection --lib refresh_domain_permit_is_exclusive
run_required_rust_tests -p awaken-executable-agent-catalog --lib active_active_peer_refreshes_the_durable_command_projection
run_required_rust_tests -p awaken-executable-environment-catalog --lib active_active_peer_refreshes_the_durable_environment_projection
run_required_rust_tests -p awaken-executable-agent-catalog --lib install_error_precedes_agent_target_publication
run_required_rust_tests -p awaken-executable-environment-catalog --lib install_error_precedes_environment_target_publication
# Bind the theorem's per-domain lock owner to both production registrar types.
# Each test blocks the first source read after two refresh tasks have attempted
# the same registrar, then requires one entered read and one exact installation.
run_required_rust_tests -p awaken-executable-agent-catalog --lib \
  concurrent_agent_refreshes_are_serialized_by_the_domain_registrar
run_required_rust_tests -p awaken-executable-environment-catalog --lib \
  concurrent_environment_refreshes_are_serialized_by_the_domain_registrar
# Cross-check the theorem's installed <= authority invariant at the stable-range
# boundary in both production registrar types. A command committed above the
# captured high-water must wait for the next refresh rather than enter this one.
run_required_rust_tests -p awaken-executable-agent-catalog --lib \
  agent_command_above_captured_high_water_waits_for_next_refresh
run_required_rust_tests -p awaken-executable-environment-catalog --lib \
  environment_command_above_captured_high_water_waits_for_next_refresh
# Cross the application reaction with the canonical SQLite transaction owner.
# C1 two real schedulers calculate one occurrence: the losing stale cache removes
# its speculative run, refreshes and never launches. C2 two independent
# application clients concurrently create at capacity one: exactly one winner is
# published and the loser receives the capacity error. The shared three-client
# store table proves the rejected capacity transactions leave no row/outbox fact,
# then reuses a rejected stale claim id from a current replica. Configured
# PostgreSQL executes that same store table in the required database gate.
run_required_rust_tests -p awaken-deployment-application --lib durable_replicas_claim_one_exact_occurrence
run_required_rust_tests -p awaken-deployment-application --lib \
  scheduled_capacity_is_linearizable_across_replicas
run_required_rust_tests -p awaken-session-store --features test-support \
  --test session_repo_conformance sqlite_backend_conforms -- --exact
# The WebhookOutbox model treats a committed fact as recoverable across crash.
# Bind that premise to a real post-commit process kill and fresh SQLite reopen;
# delivery/settlement remains covered by the separate notifier kernel below.
run_required_rust_tests -p awaken-session-store --test process_crash_outbox \
  session_commit_survives_process_kill_before_notification
# The atomic-commit claim also requires the opposite terminal outcome: a real
# outbox INSERT failure must roll back create, replace and delete root writes,
# their receipts, and the outbox itself through the production SQLite adapter.
# Live PostgreSQL executes the same table in the required database gate.
run_required_rust_tests -p awaken-session-store --features test-support \
  --test session_repo_conformance \
  sqlite_lifecycle_outbox_insert_failure_rolls_back_every_root_path -- --exact

# Explore the production in-memory worker registry's lock interleavings. This
# feature swaps only its mutex for Loom's instrumented mutex; the transition
# kernel and directory methods remain the production code.
run_required_rust_tests -p awaken-worker-registry --features loom --lib loom_tests
# Explore complete reference WorkQueue commands and its existing LeaseBook.
# Work rows, token digests and lease snapshots use the actual implementation;
# only their mutexes are substituted for the bounded Loom schedules.
run_required_rust_tests -p awaken-work-store --features loom --lib loom_tests
# The actual ACP batch constructor, admission and publication share the same
# native/Loom case table. Only its mutex is instrumented; a later accepted
# same-revision status update may replace an earlier accepted value.
run_required_rust_tests -p awaken-run-executor-acp --features loom --lib binding_batch_tests \
  --require-case=host::binding_batch_tests::complete_writers_and_reader_are_linearizable \
  --require-case=host::binding_batch_tests::malformed_batches_never_publish_a_prefix
# Source-to-host translation remains an independent CLI boundary over the
# same resolver; its original rejection/retry case is not a second batch kernel.
run_required_rust_tests -p awaken-cli --lib binding_batch_rejection_preserves_every_existing_and_absent_entry \
  --require-case=acp_local_credentials::registration_tests::binding_batch_rejection_preserves_every_existing_and_absent_entry
# Exercise the real A2A executor across both commit/send crash-window tables.
run_required_rust_tests -p awaken-run-executor-a2a --lib send_windows
# Cross the delegation model's stable identity and durable-cancellation actions
# through the one production registry, restart recovery, and the A2A adapter's
# lost-response retry against the same committed remote task.
run_required_rust_tests -p awaken-agent-contract --lib \
  agent::delegation::tests::relationship_identity_and_cancel_redelivery_share_exact_durable_binding -- --exact
run_required_rust_tests -p awaken-agent-contract --lib \
  agent::delegation::tests::child_invocation_admission_consumes_the_exact_open_relationship -- --exact
run_required_rust_tests -p awaken-runtime --test formal_refinement \
  closed_delegation_relationship_never_reenters_the_child_executor -- --exact
run_required_rust_tests -p awaken-runtime --test delegation \
  cancelling_an_awaiting_parent_atomically_persists_child_cancel_intent -- --exact
run_required_rust_tests -p awaken-run-executor-a2a --lib \
  tests::failed_remote_cancel_is_retryable_against_the_same_committed_task -- --exact
# Exercise the production BackgroundTask projection under callback/replacement
# races. Only its single mutex is instrumented; durable commits remain outside
# this bounded lock-interleaving claim.
run_required_rust_tests -p awaken-ext-background-task --features loom --lib supervisor::loom_tests
# The Kani predicate below is not sufficient evidence of the async wiring.
# Exercise its aggregate projection and real post-concurrency-admission check.
run_required_rust_tests -p awaken-ext-background-task --test state_machine execution_admission
run_required_rust_tests -p awaken-runtime --test background_task_state \
  terminal_reclaim_rejects_then_recovers_from_committed_thread_truth -- --exact
run_required_rust_tests -p awaken-session-executor --lib background_task::ownership::tests
# The model's CommittedAuthority observation source is an async query policy,
# not the process projection. Hold that projection stale while the production
# terminal observer consumes an exact scripted authoritative state command.
run_required_rust_tests -p awaken-session-executor --lib \
  committed_claim_launches_once_and_records_completion_without_a_second_store
# Async return/cleanup is not covered by the scalar physical-slot proof.
run_required_rust_tests -p awaken-dispatch --features test-support --test pool_memory
run_required_rust_tests -p awaken-dispatch-store --features test-support --test lease_semantics
# SQLite transaction transfer is justified by the opened database identity,
# not matching path text. The journal-alias test is Unix-only in its Rust owner.
sqlite_identity_cases=(--require-case=identity::tests::identity_comes_from_opened_database_without_acquiring_its_transaction)
case "$(uname -s)" in
  Linux|Darwin|FreeBSD|NetBSD|OpenBSD|DragonFly)
    sqlite_identity_cases+=(--require-case=identity::tests::hard_link_alias_and_replaced_filename_do_not_prove_transaction_provenance)
    ;;
esac
run_required_rust_tests -p awaken-sqlite-pool --lib identity::tests "${sqlite_identity_cases[@]}"
# Cross the single physical-slot law through the original Registry transaction:
# Busy/error rollback, real SDK SQL lock order, identity, handoff and cancel.
run_required_rust_tests -p awaken-dispatch-store --lib sqlite::guarded_admission_tests::tests \
  --require-case=sqlite::guarded_admission_tests::tests::shared_database_busy_dispatch_exclusion_rolls_back_without_waiting_or_effects \
  --require-case=sqlite::guarded_admission_tests::tests::shared_database_slot_failure_rolls_back_operation_and_releases_original_registry \
  --require-case=sqlite::guarded_admission_tests::tests::shared_database_commit_guard_and_registry_writer_allow_sdk_sql_after_busy_rollback \
  --require-case=sqlite::guarded_admission_tests::tests::shared_database_rejected_identity_and_stale_claim_release_without_effects \
  --require-case=sqlite::guarded_admission_tests::tests::shared_database_handoff_replaces_only_predecessor_and_preserves_retry_binding \
  --require-case=sqlite::guarded_admission_tests::tests::shared_database_unpolled_admission_cancellation_releases_original_registry
# One shared standing/binding table covers the three actual SQLite topologies;
# PostgreSQL's required service row owns its live original-transaction binding.
run_required_rust_tests -p awaken-dispatch-store --features test-support --test guarded_admission_conformance -E 'test(/^sqlite_/)' \
  --require-case=sqlite_guarded_admission_follows_incarnation_standing \
  --require-case=sqlite_shared_file_guarded_admission_follows_incarnation_standing \
  --require-case=sqlite_independent_files_guarded_admission_follows_incarnation_standing
# Settlement fencing and pending input have one shared cross-adapter table:
# stale Awaiting/Done settlements preserve dispatch, pending input, completion
# and wake eligibility, while current settlements publish every exact effect.
# Run the Memory and SQLite bindings here; the live PostgreSQL gate owns the
# same third binding, while check-reliability retains its normalized history.
run_required_rust_tests -p awaken-dispatch-store --features test-support --test dispatch_conformance \
  memory_dispatch_conforms -- --exact
run_required_rust_tests -p awaken-dispatch-store --features test-support --test dispatch_conformance \
  sqlite_dispatch_conforms -- --exact
# Cross the abstract crash action with a real child-process kill and two fresh
# opens of the production file-backed SQLite adapter.
run_required_rust_tests -p awaken-dispatch-store --features test-support --test crash_before_settle \
  sqlite_process_crash_before_settle_replays_and_consumes_exact_input_once -- --exact
run_required_rust_tests -p awaken-session-executor --lib durable_interrupt_returns_after_intent
# The epoch kernel assumes the failure CAS actually expires every recoverable
# assignment; cover Idle hot replacement as well as initial retry at that owner.
run_required_rust_tests -p awaken-session-application --lib failed_nonterminal_realization
run_required_rust_tests -p awaken-run-executor-acp --lib terminal_business_outcome
run_required_rust_tests -p awaken-protocol-acp --features real-acp --lib
run_required_rust_tests -p awaken-sandbox-kubernetes --lib remote_completion_requires_explicit_process_exit_evidence
# Exercise the production Hand control branch and real Bash cancellation.
# Neither a control reply nor cancellation acceptance is physical stop proof;
# the same Dispatch CAS still requires its exact contained-process evidence.
run_required_rust_tests -p awaken-tool-relay --features test-support
run_required_rust_tests -p awaken-session-environment --lib terminal_
run_required_rust_tests -p awaken-worker --lib relay_hand::tests::resident_request_recovery_cancels_real_bash_without_replaying_or_claiming_stop
run_required_rust_tests -p awaken-process-startup --features container-k8s --lib lost_hand_result_keeps_opaque_occupied_but_exact_contained_exit_retires_the_same_slot
run_required_rust_tests -p awaken-worker --lib lifecycle::tests
# Session credential adoption and private rollout delivery now belong to the
# Coordinator; the Managed adapter no longer contains these libtest cases.
run_required_rust_tests -p awaken-coordinator --lib rollout \
  --require-case=session_credential_rollout_tests::current_published_credential_replay_does_not_park_an_already_running_session \
  --require-case=session_credential_rollout_tests::vault_rollout_discovers_exact_actual_source_and_preserves_unrelated_roots \
  --require-case=session_credential_rollout_tests::vault_rollout_reports_busy_and_postcommit_failure_then_replays_exact_event \
  --require-case=session_credential_rollout_tests::vault_rollout_graph_releases_each_credential_return_edge \
  --require-case=session_credential_rollout_tests::preparation_tests::worker_rollout_waits_for_actual_adoption_and_keeps_draining_sources_discoverable \
  --require-case=session_credential_rollout_tests::preparation_tests::unattempted_preparation_rotates_credentials_without_losing_reserved_activity \
  --require-case=credential_rollout_delivery::tests::private_rollout_requires_service_authentication_before_delivery \
  --require-case=credential_rollout_delivery::tests::http_rollout_acknowledges_only_exact_convergence_status \
  --require-case=credential_rollout_delivery::tests::an_unresolvable_service_token_is_the_service_token_cause

# Credential cleanup depends on complete envelope/pair projections.
# Exercise SQLite and the canonical in-memory fixture without
# making this SQLite-only formal stage silently skip an optional PostgreSQL.
run_required_rust_tests -p awaken-credential-vault --lib
run_required_rust_tests -p awaken-credential-store --features test-support,sqlite --test repo_conformance
# The audit scalar proof assumes exact SQL tuple selection and record equality.
# Keep the production projection and SQLite conformance/migration tests beside it;
# live PostgreSQL parity belongs to the existing required database gate.
run_required_rust_tests -p awaken-agent-config --lib audit_admission_tests
run_required_rust_tests -p awaken-agent-config --lib effect_receipt_tests
run_required_rust_tests -p awaken-control --lib management_effect
run_required_rust_tests -p awaken-config-store --features test-support --test integration management_effect
run_required_rust_tests -p awaken-config-store --features test-support --lib audit_identity
run_required_rust_tests -p awaken-config-store --features test-support --test integration audit_identity
# The source-fenced store has no independent expected-revision input. Cross its
# typed durable receipt with the sole ConfigService effect gate and require both
# a stale conflict and a malformed commit receipt to stop before the registrar.
run_required_rust_tests -p awaken-config-service --lib \
  publish_never_installs_an_artifact_from_a_stale_source_revision
# The scalar admission proofs below rely on the actual adapters and reclaimer
# calling the shared kernels at their transaction and pre-purge boundaries.
run_required_rust_tests -p awaken-resource-store --lib reclamation_acquisition_has_one_fail_closed_decision_table
run_required_rust_tests -p awaken-resource-store --lib sqlite_acquire_rechecks_references_added_by_the_fence_transaction
run_required_rust_tests -p awaken-resource-reclaimer --lib physical_purge_admission_requires_every_safety_fact
run_required_rust_tests -p awaken-resource-reclaimer --lib a_late_guard_blocker_releases_the_physical_fence_before_deferring

AWAKEN_FORMAL_TRACE_DIR="$rust_trace_dir" \
  run_required_rust_tests -p awaken-runtime --test formal_refinement
python3 scripts/ci/render_runtime_refinement_traces.py \
  "$rust_trace_dir" "$rendered_trace_dir" \
  --require-complete-transition-coverage

# Actual application/driver/store observations refine the SAME relations used
# by the Session/Store models below. Missing scenarios fail before TLC runs.
AWAKEN_SESSION_EVIDENCE_DIR="$formal_artifact_dir/session-observations" \
  run_admitted_phase "$formal_phase_budget" scripts/ci/check-reliability.sh --session-observations
fi

if [ "$formal_scope" = tla ] || [ "$formal_scope" = tla-1 ] || [ "$formal_scope" = tla-2 ]; then
  :
elif command -v cargo-kani >/dev/null 2>&1; then
  kani_verify_result=0
  # An edited bootstrap_kani.sh names a new qualification receipt; the cached
  # packages are judged for it here instead of failing every lane that edits it.
  run_admitted_phase "$formal_phase_budget" scripts/ci/bootstrap_kani.sh --ensure-qualified "$kani_source_dir" \
    > "$formal_artifact_dir/kani-source-build.txt" || kani_verify_result=$?
  if [ "$kani_verify_result" -ne 0 ]; then
    # 75 is host state (a missing cache or an unjudged explicit selection,
    # named by bootstrap_kani.sh); any other status is a selected toolchain
    # that no longer matches, or failed, its qualification.
    formal_failure_kind="execution-failed"
    formal_failure_stage="kani-source-verification"
    formal_failure_subject="$kani_source_dir"
    echo "Kani source verification failed (exit $kani_verify_result): $kani_source_dir" >&2
    exit "$kani_verify_result"
  fi
  # A matching version string cannot establish full-width enum code generation.
  run_with_deadline --admit "$kani_batch_timeout_seconds" kani \
    scripts/ci/fixtures/kani_wide_niche.rs \
    --target-dir "$formal_tmp_root/kani-toolchain" --output-format terse
  # Kani compiles every selected package once and verifies its named harnesses
  # with a bounded worker pool. The old one-process-per-harness path rebuilt the
  # same package 54 times. Two jobs is the conservative default because CBMC is
  # memory-heavy. A single job is also the reproducible default: Kani 0.67 can
  # race while linking cached per-harness GOTO artifacts from one package.
  # CI may raise AWAKEN_KANI_JOBS only after proving its toolchain/cache layout
  # does not share those output paths.
  kani_jobs="${AWAKEN_KANI_JOBS:-1}"
  # Each package batch is one CBMC resource boundary. An explicit environment
  # override wins; otherwise strict and diagnostic runs both use the same finite
  # 30-minute budget. The shared deadline helper owns descendant termination.
  run_kani() {
    local package="$1" result
    shift
    # Kani does not report an absent solver as an absent tool: every check
    # ends in ERROR (z3) or `execvp <solver> failed` and the batch reads
    # "0 of N failed ... VERIFICATION FAILED", indistinguishable from a proof
    # regression. Decide every external solver before running, for explicit
    # selections and profile-expanded ones alike.
    local argument selecting=0
    for argument in "$@"; do
      if [ "$selecting" -eq 1 ]; then
        selecting=0
        case "$argument" in
          # Compiled into CBMC; nothing to find.
          cadical|minisat) ;;
          z3)
            if ! z3_is_pinned; then
              echo "skipped Z3 harnesses of $package: install the pinned solver ($z3_version) on PATH (TLAPS bundles it)"
              missing=1
              return 0
            fi
            ;;
          *)
            if ! command -v "$argument" >/dev/null 2>&1; then
              echo "skipped $argument harnesses of $package: the $argument solver is not on PATH (the released Kani bundle ships it: $kani_solver_tools)"
              missing=1
              return 0
            fi
            ;;
        esac
      elif [ "$argument" = "--solver" ]; then
        selecting=1
      fi
    done
    # The driver's build-directory requirement is owned by
    # `awaken_configure_kani_driver_target`; scripts/ci/kani.sh applies the same
    # one for a person invoking a harness directly.
    awaken_configure_kani_driver_target
    # Tee'd because the deadline alone cannot say *why* a batch did not finish.
    # A harness whose formula does not fit in RAM does not fail fast: CBMC
    # allocates until the machine thrashes, and the batch then dies on the
    # deadline. Reporting that as "timed out" sends the reader after more time
    # or a faster solver, and neither is the fix -- a 54.9 GiB peak on a 60 GiB
    # host needs a smaller proof or a bigger host. CBMC says so in its own
    # output; the gate has to carry the sentence rather than overwrite it.
    local kani_transcript
    kani_transcript="$(mktemp "$formal_artifact_dir/kani-${package}.XXXXXX.log")"
    if [ "${AWAKEN_FORMAL_VERBOSE:-0}" = 1 ]; then
      if run_with_deadline "$kani_batch_timeout_seconds" \
          cargo kani -p "$package" --output-format terse --verbose \
          -Z unstable-options --output-into-files -j "$kani_jobs" "$@" \
          2>&1 | tee "$kani_transcript"; then
        rm -f "$kani_transcript"
        return 0
      else
        result=${PIPESTATUS[0]}
      fi
    else
      if run_with_deadline "$kani_batch_timeout_seconds" \
          cargo kani -p "$package" --output-format terse --verbose \
          -Z unstable-options --output-into-files -j "$kani_jobs" "$@" \
          > "$kani_transcript" 2>&1; then
        local kani_summary
        kani_summary="$(grep -E '^(VERIFICATION:|VERIFICATION RESULT|Manual Harness Summary:|Summary:|Complete - )' "$kani_transcript" || true)"
        if [ -n "$kani_summary" ]; then
          printf 'Kani: %s PASS\n%s\n' "$package" "$kani_summary"
        else
          printf 'Kani: %s PASS\n' "$package"
        fi
        rm -f "$kani_transcript"
        return 0
      else
        result=$?
        tee < "$kani_transcript"
      fi
    fi
    formal_failure_kind="execution-failed"
    formal_failure_stage="cargo-kani"
    formal_failure_subject="$package"
    formal_failure_deadline_seconds=""
    if grep -qF "CBMC appears to have run out of memory" "$kani_transcript"; then
      formal_failure_kind="memory-bound"
      echo "cargo-kani batch ran out of memory: $package" >&2
      echo "  the formula did not fit, so more time and a faster solver do not help;" >&2
      echo "  shrink the harness's symbolic state or verify it on a larger host" >&2
    elif [ "$result" -eq 124 ]; then
      formal_failure_kind="resource-bound"
      formal_failure_deadline_seconds="$kani_batch_timeout_seconds"
      echo "cargo-kani batch timed out: $package (${kani_batch_timeout_seconds}s)" >&2
    fi
    # The existing artifact manifest digests this transcript on failure. A
    # signal, resource failure, or proof error must remain diagnosable after
    # the temporary build tree is removed by the EXIT trap.
    echo "cargo-kani batch transcript: $kani_transcript" >&2
    return "$result"
  }
  # Present and exactly the pinned version; a different Z3 is a hard error,
  # because its answers are not the ones the profiles were qualified against.
  z3_is_pinned() {
    local actual
    command -v z3 >/dev/null 2>&1 || return 1
    # Assigned apart from `local` and exited explicitly: this runs inside a
    # negated condition, where errexit would not stop an unreadable version.
    actual="$(z3 --version)" || exit $?
    if [ "$actual" != "$z3_version" ]; then
      echo "unexpected Z3 version: $actual" >&2
      exit 1
    fi
  }
  # The batches are derived, not listed: formal_plan.py groups every
  # `#[kani::proof]` harness by its package and by the Kani selection its own
  # `/// @kani` tag states, and selects each by its exact qualified name. The
  # assignment keeps a planning failure fatal before any batch runs. Only a
  # narrowed pr run may legitimately plan nothing.
  # `--output-into-files` (run_kani) writes each harness's regular-format
  # result here, beside the terse transcript; the vacuity check below reads
  # them. A result left by an earlier run must not be judged as this run's.
  rm -rf result_output_dir
  kani_plan="$(python3 scripts/ci/formal_plan.py kani "${formal_selection[@]}")"
  if [ -z "$kani_plan" ] && [ -z "$formal_affected" ]; then
    echo "the derived Kani plan is empty: no #[kani::proof] harness was found" >&2
    exit 1
  fi
  mapfile -t kani_batches <<< "$kani_plan"
  kani_batch_list=()
  for kani_batch in "${kani_batches[@]}"; do
      [ -n "$kani_batch" ] || continue
      kani_batch_list+=("$kani_batch")
    done;
  if [ "${kani_shard_total:-1}" -gt 1 ] && [ "${#kani_batch_list[@]}" -gt 0 ]; then
    kani_total_batches="${#kani_batch_list[@]}"
    mapfile -t kani_batch_list < <(
      printf '%s\n' "${kani_batch_list[@]}" | python3 scripts/ci/formal_plan.py select-shard \
        --shard "${kani_shard_index:-1}" --total "${kani_shard_total:-1}"
    )
    echo "Kani shard ${kani_shard_index:-1}/${kani_shard_total:-1}: selected ${#kani_batch_list[@]}/$kani_total_batches batch(es)"
  fi
  # Kani 0.67 can race when linking cached per-harness GOTO artifacts from the
  # same package, so per-batch `-j` stays 1 and concurrent workers only execute
  # package-disjoint batches. Concurrency is bounded by CPU and MemAvailable
  # (respecting the 16 GiB qualification admission floor plus safety headroom)
  # so parallel CBMC invocations stay well clear of host OOM and exit 75.
  kani_default_batch_jobs=4
  kani_max_batch_jobs=6
  kani_headroom_mib=6144
  kani_lane_mib=3584
  kani_min_avail_mib=8192
  kani_detected_cpus=16
  if [ "${AWAKEN_ADMISSION_PROFILE:-}" = qualification ]; then
    kani_max_batch_jobs=3
    kani_headroom_mib=17408
    kani_lane_mib=2560
    kani_min_avail_mib=18432
  fi
  if command -v nproc >/dev/null 2>&1; then
    kani_detected_cpus="$(nproc 2>/dev/null || echo 16)"
  fi
  kani_meminfo_path="${AWAKEN_KANI_MEMINFO_PATH:-/proc/meminfo}"
  kani_avail_mib=""
  if [ -r "$kani_meminfo_path" ]; then
    kani_avail_kib="$(awk '/^MemAvailable:/ { print $2; exit }' "$kani_meminfo_path" 2>/dev/null || true)"
    if [[ "$kani_avail_kib" =~ ^[0-9]+$ ]]; then
      kani_avail_mib=$(( kani_avail_kib / 1024 ))
    fi
  fi
  # On high-headroom bare-metal servers (>=24 CPUs and >=32 GiB available RAM),
  # allow a 4th package-disjoint Kani worker while preserving the live 18 GiB floor.
  if [ "${AWAKEN_ADMISSION_PROFILE:-}" = qualification ] \
      && [[ "$kani_detected_cpus" =~ ^[0-9]+$ ]] && [ "$kani_detected_cpus" -ge 24 ] \
      && [ -n "$kani_avail_mib" ] && [ "$kani_avail_mib" -ge 32768 ]; then
    kani_max_batch_jobs=4
  fi
  if [[ "$kani_detected_cpus" =~ ^[0-9]+$ ]] && [ "$kani_detected_cpus" -gt 0 ]; then
    kani_default_batch_jobs=$(( kani_detected_cpus / 4 ))
    [ "$kani_default_batch_jobs" -ge 1 ] || kani_default_batch_jobs=1
    [ "$kani_default_batch_jobs" -le "$kani_max_batch_jobs" ] || kani_default_batch_jobs="$kani_max_batch_jobs"
  fi
  [ "$kani_default_batch_jobs" -le "$kani_max_batch_jobs" ] || kani_default_batch_jobs="$kani_max_batch_jobs"
  if [ -n "$kani_avail_mib" ]; then
    # Reserve host headroom (17 GiB under qualification, 6 GiB otherwise)
    # plus per-lane CBMC working set so parallel workers stay above the floor.
    if [ "$kani_avail_mib" -le $(( kani_headroom_mib + kani_lane_mib )) ]; then
      kani_mem_jobs=1
    elif [ "${AWAKEN_ADMISSION_PROFILE:-}" = qualification ]; then
      kani_mem_jobs=$(( 1 + (kani_avail_mib - kani_headroom_mib) / kani_lane_mib ))
    else
      kani_mem_jobs=$(( (kani_avail_mib - kani_headroom_mib) / kani_lane_mib ))
      [ "$kani_mem_jobs" -ge 1 ] || kani_mem_jobs=1
    fi
    if [ "$kani_mem_jobs" -lt "$kani_default_batch_jobs" ]; then
      kani_default_batch_jobs="$kani_mem_jobs"
    fi
  fi
  [ "$kani_default_batch_jobs" -ge 1 ] || kani_default_batch_jobs=1
  kani_batch_jobs="${AWAKEN_KANI_BATCH_JOBS:-$kani_default_batch_jobs}"
  [[ "$kani_batch_jobs" =~ ^[1-9][0-9]*$ ]] || { echo "AWAKEN_KANI_BATCH_JOBS must be a positive integer, got $kani_batch_jobs" >&2; exit 2; }
  kani_batches_run=0
  kani_parallel_dir=""
  kani_first_failure=0
  if [ "$kani_batch_jobs" -gt 1 ] && [ "${#kani_batch_list[@]}" -gt 1 ]; then
    kani_parallel_dir="$(mktemp -d "${formal_tmp_root:-$formal_artifact_dir}/kani-batches.XXXXXX")"
    echo "Kani: running ${#kani_batch_list[@]} batch(es) across up to $kani_batch_jobs package-disjoint worker(s) (live floor ${kani_min_avail_mib} MiB)"
    declare -A kani_pkg_count=() kani_pkg_active=() kani_pid_pkg=() kani_pid_idx=() kani_retried=()
    kani_pending=()
    for kani_idx in "${!kani_batch_list[@]}"; do
        read -r kani_pkg _ <<< "${kani_batch_list[$kani_idx]}"
        kani_pkg_count["$kani_pkg"]=$(( ${kani_pkg_count["$kani_pkg"]:-0} + 1 ))
        kani_pending+=("$kani_idx")
      done;
    kani_running=()
    while [ "${#kani_pending[@]}" -gt 0 ] || [ "${#kani_running[@]}" -gt 0 ]; do
        # Pick package-disjoint batches, prioritizing packages with the most
        # remaining batches so large crates start first instead of forming a tail.
        while [ "${#kani_running[@]}" -lt "$kani_batch_jobs" ] && [ "${#kani_pending[@]}" -gt 0 ]; do
            # Gate concurrent launches against live MemAvailable so parallel
            # Kani workers never push the host below its admission floor.
            if [ "${#kani_running[@]}" -gt 0 ] && [ -r "$kani_meminfo_path" ]; then
              kani_live_kib="$(awk '/^MemAvailable:/ { print $2; exit }' "$kani_meminfo_path" 2>/dev/null || true)"
              if [[ "$kani_live_kib" =~ ^[0-9]+$ ]] && [ $(( kani_live_kib / 1024 )) -lt "$kani_min_avail_mib" ]; then
                break
              fi
            fi
            kani_pick_pos=-1
            kani_pick_weight=-1
            for kani_pos in "${!kani_pending[@]}"; do
                kani_cand_idx="${kani_pending[$kani_pos]}"
                read -r kani_cand_pkg _ <<< "${kani_batch_list[$kani_cand_idx]}"
                if [ "${kani_pkg_active[$kani_cand_pkg]:-0}" -eq 0 ]; then
                  kani_cand_weight="${kani_pkg_count[$kani_cand_pkg]:-0}"
                  if [ "$kani_cand_weight" -gt "$kani_pick_weight" ]; then
                    kani_pick_pos="$kani_pos"
                    kani_pick_weight="$kani_cand_weight"
                  fi
                fi
              done;
            [ "$kani_pick_pos" -ge 0 ] || break
            kani_launch_idx="${kani_pending[$kani_pick_pos]}"
            unset 'kani_pending[$kani_pick_pos]'
            kani_pending=("${kani_pending[@]}")
            read -r -a kani_argv <<< "${kani_batch_list[$kani_launch_idx]}"
            kani_launch_pkg="${kani_argv[0]}"
            kani_pkg_active["$kani_launch_pkg"]=1
            kani_pkg_count["$kani_launch_pkg"]=$(( ${kani_pkg_count["$kani_launch_pkg"]:-1} - 1 ))
            rm -f "$kani_parallel_dir/$kani_launch_idx.status" "$kani_parallel_dir/$kani_launch_idx.missing" "$kani_parallel_dir/$kani_launch_idx.failure"
            (
              set +e
              run_kani "${kani_argv[@]}" > "$kani_parallel_dir/$kani_launch_idx.log" 2>&1
              kani_rc=$?
              printf '%s\n' "$kani_rc" > "$kani_parallel_dir/$kani_launch_idx.status"
              if [ "${missing:-0}" -ne 0 ]; then
                : > "$kani_parallel_dir/$kani_launch_idx.missing"
              fi
              if [ "$kani_rc" -ne 0 ]; then
                printf '%s\n%s\n%s\n%s\n' \
                  "${formal_failure_kind:-}" "${formal_failure_stage:-}" \
                  "${formal_failure_subject:-}" "${formal_failure_deadline_seconds:-}" \
                  > "$kani_parallel_dir/$kani_launch_idx.failure"
              fi
              exit 0
            ) &
            kani_pid="$!"
            kani_running+=("$kani_pid")
            kani_pid_pkg["$kani_pid"]="$kani_launch_pkg"
            kani_pid_idx["$kani_pid"]="$kani_launch_idx"
          done;
        if [ "${#kani_running[@]}" -gt 0 ]; then
          wait -n "${kani_running[@]}" || true
          kani_alive=()
          for kani_pid in "${kani_running[@]}"; do
              if kill -0 "$kani_pid" 2>/dev/null; then
                kani_alive+=("$kani_pid")
              else
                wait "$kani_pid" 2>/dev/null || true
                kani_done_pkg="${kani_pid_pkg[$kani_pid]}"
                kani_done_idx="${kani_pid_idx[$kani_pid]}"
                kani_pkg_active["$kani_done_pkg"]=0
                kani_done_rc="$(cat "$kani_parallel_dir/$kani_done_idx.status" 2>/dev/null || echo 1)"
                # If a concurrent sibling briefly dipped MemAvailable below the
                # admission floor (exit 75), requeue once after memory settles;
                # a solo exit 75 still fails immediately so real shortages surface.
                if [ "$kani_done_rc" -eq 75 ] && [ "${kani_retried[$kani_done_idx]:-0}" -eq 0 ] && [ "${#kani_running[@]}" -gt 1 ]; then
                  kani_retried["$kani_done_idx"]=1
                  kani_pkg_count["$kani_done_pkg"]=$(( ${kani_pkg_count["$kani_done_pkg"]:-0} + 1 ))
                  kani_pending+=("$kani_done_idx")
                fi
              fi
            done;
          kani_running=("${kani_alive[@]}")
        fi
      done;
  fi
  for kani_idx in "${!kani_batch_list[@]}"; do
    if [ -n "$kani_parallel_dir" ]; then
      cat "$kani_parallel_dir/$kani_idx.log"
      [ ! -e "$kani_parallel_dir/$kani_idx.missing" ] || missing=1
      kani_rc="$(cat "$kani_parallel_dir/$kani_idx.status" 2>/dev/null || echo 1)"
      if [ "$kani_rc" -ne 0 ] && [ "$kani_first_failure" -eq 0 ]; then
        kani_first_failure="$kani_rc"
        if [ -r "$kani_parallel_dir/$kani_idx.failure" ]; then
          {
            IFS= read -r formal_failure_kind || true
            IFS= read -r formal_failure_stage || true
            IFS= read -r formal_failure_subject || true
            IFS= read -r formal_failure_deadline_seconds || true
          } < "$kani_parallel_dir/$kani_idx.failure"
        fi
      fi
    else
      read -r -a kani_argv <<< "${kani_batch_list[$kani_idx]}"
      run_kani "${kani_argv[@]}"
    fi
    kani_batches_run=$((kani_batches_run + 1))
    if [ "$kani_idx" -eq "$(( ${#kani_batch_list[@]} - 1 ))" ] && [ -n "$kani_parallel_dir" ]; then
      rm -rf "$kani_parallel_dir"
      [ "$kani_first_failure" -eq 0 ] || exit "$kani_first_failure"
    fi
  done
  # A passing proof can still be vacuous: Kani counts an assertion no input
  # reaches as a pass, and an unsatisfied `kani::cover!` does not change the
  # verdict. formal_vacuity.py refuses both. When every batch ran (missing=0)
  # the results must exist; a run whose batches were all skipped has none.
  # A narrowed pr run whose change reaches no harness ran no batch and has no
  # results to judge: that is "nothing to verify", not a vacuous proof.
  if [ "$kani_batches_run" -eq 0 ]; then
    echo "Kani: the narrowed plan selects no harness for this change; nothing to verify"
  elif [ -d result_output_dir ] || [ "$missing" -eq 0 ]; then
    kani_vacuity=0
    python3 scripts/ci/formal_vacuity.py check result_output_dir \
      --keep "$formal_artifact_dir/kani-vacuity" || kani_vacuity=$?
    rm -rf result_output_dir
    if [ "$kani_vacuity" -ne 0 ]; then
      formal_failure_kind="execution-failed"
      formal_failure_stage="kani-vacuity"
      formal_failure_subject="kani"
      exit "$kani_vacuity"
    fi
  fi
else
  echo "skipped Kani: run scripts/ci/bootstrap_kani.sh"
  missing=1
fi

tlapm_bin="${TLAPM_BIN:-}"
if [ -z "$tlapm_bin" ] && command -v tlapm >/dev/null 2>&1; then
  tlapm_bin="$(command -v tlapm)"
fi
if [ "$formal_scope" = kani ] || [ "$formal_scope" = kani-1 ] || [ "$formal_scope" = kani-2 ] || [ "$formal_scope" = tla-2 ]; then
  :
elif [ -n "$tlapm_bin" ] && [ -x "$tlapm_bin" ]; then
  actual_tlapm_version="$("$tlapm_bin" --version)"
  if [ "$actual_tlapm_version" != "$tlapm_version" ]; then
    echo "unexpected TLAPM version: $actual_tlapm_version" >&2
    exit 1
  fi
  tlaps_modules=(
    formal/tla/RuntimeSystemProof.tla
    formal/tla/RuntimeImplementationProof.tla
    formal/tla/ThreadCommitProjectionProof.tla
    formal/tla/WorkQueueProof.tla
    formal/tla/SessionActivityProof.tla
    formal/tla/SessionRootProof.tla
    formal/tla/SessionStartRootProof.tla
    formal/tla/SessionOwnershipProof.tla
    formal/tla/SessionNetworkPolicyProof.tla
    formal/tla/LiveInboxProof.tla
    formal/tla/ServiceLifecycleProof.tla
    formal/tla/ObservationReconcileProof.tla
    formal/tla/ExecutableProjectionRefreshProof.tla
  )
  tlaps_jobs="${AWAKEN_TLAPS_JOBS:-4}"
  [[ "$tlaps_jobs" =~ ^[1-9][0-9]*$ ]] || { echo "AWAKEN_TLAPS_JOBS must be a positive integer, got $tlaps_jobs" >&2; exit 2; }
  if [ "$tlaps_jobs" -eq 1 ]; then
    for tlaps_module in "${tlaps_modules[@]}"; do
      run_admitted_phase "$formal_phase_budget" "$tlapm_bin" -I formal/tla "$tlaps_module"
    done
  else
    tlaps_dir="$formal_tmp_root/tlaps-proofs"
    mkdir -p "$tlaps_dir"
    tlaps_pids=()
    tlaps_first=0
    for tlaps_idx in "${!tlaps_modules[@]}"; do
      while [ "${#tlaps_pids[@]}" -ge "$tlaps_jobs" ]; do
        tlaps_alive=()
        for tlaps_pid in "${tlaps_pids[@]}"; do
          if kill -0 "$tlaps_pid" 2>/dev/null; then
            tlaps_alive+=("$tlaps_pid")
          fi
        done
        tlaps_pids=("${tlaps_alive[@]}")
        [ "${#tlaps_pids[@]}" -lt "$tlaps_jobs" ] || sleep 0.1
      done
      tlaps_module="${tlaps_modules[$tlaps_idx]}"
      (
        set +e
        run_admitted_phase "$formal_phase_budget" "$tlapm_bin" -I formal/tla "$tlaps_module" \
          > "$tlaps_dir/$tlaps_idx.log" 2>&1
        printf '%s\n' "$?" > "$tlaps_dir/$tlaps_idx.status"
      ) &
      tlaps_pids+=("$!")
    done
    for tlaps_pid in "${tlaps_pids[@]}"; do
      wait "$tlaps_pid" || true
    done
    for tlaps_idx in "${!tlaps_modules[@]}"; do
      tlaps_module="${tlaps_modules[$tlaps_idx]}"
      tlaps_code="$(cat "$tlaps_dir/$tlaps_idx.status" 2>/dev/null || echo 1)"
      if [ "$tlaps_code" -ne 0 ] || [ "${AWAKEN_FORMAL_VERBOSE:-0}" = 1 ]; then
        echo "-> TLAPS $tlaps_module (exit $tlaps_code)"
        cat "$tlaps_dir/$tlaps_idx.log" 2>/dev/null || true
      else
        echo "-> TLAPS $tlaps_module PASS"
      fi
      if [ "$tlaps_code" -ne 0 ] && [ "$tlaps_first" -eq 0 ]; then
        tlaps_first="$tlaps_code"
      fi
    done
    if [ "$tlaps_first" -ne 0 ]; then
      exit "$tlaps_first"
    fi
  fi
else
  echo "skipped TLAPS: set TLAPM_BIN or install tlapm"
  missing=1
fi

# TLC models are independent: each owns its -metadir and reads only its own
# module and configuration. Run serially they took 6177 s of a 9527 s formal
# group (2026-11-19), most of it 153 one-worker JVMs waiting on each other.
# tlc_model queues one model's exact command; tlc_run_queue runs the queue.
# A model under run_with_deadline was qualified against its budget running
# alone, so those run first, one at a time, exactly as before. Then two lanes
# run together: the models authored with -workers -- the long, multi-threaded,
# large-heap ones -- one at a time, so at most one big JVM heap exists at any
# moment as before; and every other model on AWAKEN_TLC_JOBS-1 concurrent JVMs
# (most finish in under 10 s). Each JVM still enters host admission through the
# phase java adapter. Every model's output is replayed in authored order and
# the first failing model's own status fails the gate. Coverage is unchanged;
# AWAKEN_TLC_JOBS=1 reproduces the serial run.
# A pr-tier run also skips a model whose every input -- its .tla/.cfg and the
# modules they reach, the jar, the JVM, its arguments -- matches a recorded
# pass (scripts/ci/tlc_verdicts.py): that is the same proof, so the batch pays
# only for the models it changed. A model that runs and passes records its key.
# The full tier and AWAKEN_TLC_VERDICTS=0 never read the store, and a plan that
# cannot be made runs every model.
tlc_queue=()
tlc_is_wsl2() {
  local version_path="${AWAKEN_TLC_PROC_VERSION_PATH:-/proc/version}"
  [ -r "$version_path" ] && grep -qiE 'microsoft|wsl' "$version_path"
}
tlc_auto_workers() {
  local detected_cpus workers=1 max_workers=8
  if command -v nproc >/dev/null 2>&1; then
    detected_cpus="$(nproc 2>/dev/null || echo 4)"
    if [[ "$detected_cpus" =~ ^[0-9]+$ ]] && [ "$detected_cpus" -gt 0 ]; then
      workers=$(( detected_cpus / 4 ))
      [ "$workers" -ge 1 ] || workers=1
      if tlc_is_wsl2; then
        max_workers=$(( detected_cpus - 2 ))
        [ "$max_workers" -ge 2 ] || max_workers=2
        [ "$max_workers" -le 8 ] || max_workers=8
      fi
      [ "$workers" -le "$max_workers" ] || workers="$max_workers"
    fi
  fi
  printf '%s\n' "$workers"
}
tlc_clamp_explicit_workers() {
  local requested="$1" detected_cpus cap
  if ! [[ "$requested" =~ ^[1-9][0-9]*$ ]] || ! tlc_is_wsl2; then
    printf '%s\n' "$requested"
    return 0
  fi
  detected_cpus="$(nproc 2>/dev/null || echo 8)"
  if [[ "$detected_cpus" =~ ^[0-9]+$ ]] && [ "$detected_cpus" -gt 0 ]; then
    cap=$(( detected_cpus - 2 ))
    [ "$cap" -ge 2 ] || cap=2
    if [ "$requested" -gt "$cap" ]; then
      printf '%s\n' "$cap"
      return 0
    fi
  fi
  printf '%s\n' "$requested"
}
tlc_model() {
  local command arg model_tmp="${tlc_state_root:-$formal_tmp_root/tlc-states}/java-tmp/${#tlc_queue[@]}"
  local has_xmx=0 has_workers=0 prev_is_workers=0 xmx_flag auto_workers
  local -a args=()
  for arg in "$@"; do
    case "$arg" in
      -Xmx*|-XX:MaxRAMPercentage=*) has_xmx=1 ;;
      -workers) has_workers=1 ;;
    esac
  done
  for arg in "$@"; do
    if [ "$prev_is_workers" -eq 1 ]; then
      prev_is_workers=0
      if [ "$arg" = auto ]; then
        auto_workers="$(tlc_auto_workers)"
        args+=("$auto_workers")
        continue
      fi
      args+=("$(tlc_clamp_explicit_workers "$arg")")
      continue
    elif [ "$arg" = -workers ]; then
      prev_is_workers=1
    elif [ "$arg" = -jar ]; then
      # Bound every queued JVM heap explicitly: without -Xmx, HotSpot defaults
      # to 25% of host RAM (15+ GiB on a 60 GiB host) and TLC eagerly allocates
      # 25% of maxMemory for its fingerprint set even on small models.
      if [ "$has_xmx" -eq 0 ]; then
        if [ "$has_workers" -eq 1 ]; then
          xmx_flag="${AWAKEN_TLC_HEAVY_XMX:--Xmx4096m}"
        else
          xmx_flag="${AWAKEN_TLC_DEFAULT_XMX:--Xmx1024m}"
        fi
        args+=("$xmx_flag")
      fi
      # TLC extracts standard modules into java.io.tmpdir while parsing. The
      # queued JVMs need separate scratch even with distinct -metadir roots;
      # insert this last so it also overrides an older shared -D setting.
      mkdir -p "$model_tmp"
      args+=("-Djava.io.tmpdir=$model_tmp")
    fi
    args+=("$arg")
  done
  printf -v command '%q ' "${args[@]}"
  tlc_queue+=("$command")
}
tlc_run_queue() {
  local default_tlc_jobs=4 detected_cpus=16 meminfo_path="${AWAKEN_TLC_MEMINFO_PATH:-/proc/meminfo}"
  local avail_kib avail_mib budget_mib mem_jobs isolate_heavy=0
  if command -v nproc >/dev/null 2>&1; then
    detected_cpus="$(nproc 2>/dev/null || echo 16)"
    if [[ "$detected_cpus" =~ ^[0-9]+$ ]] && [ "$detected_cpus" -gt 0 ]; then
      default_tlc_jobs=$(( detected_cpus / 4 ))
      [ "$default_tlc_jobs" -ge 1 ] || default_tlc_jobs=1
      [ "$default_tlc_jobs" -le 4 ] || default_tlc_jobs=4
    fi
  fi
  if [ -r "$meminfo_path" ]; then
    avail_kib="$(awk '/^MemAvailable:/ { print $2; exit }' "$meminfo_path" 2>/dev/null || true)"
    if [[ "$avail_kib" =~ ^[0-9]+$ ]]; then
      avail_mib=$(( avail_kib / 1024 ))
      # Reserve 4 GiB host headroom, 4 GiB for the single heavy-model lane,
      # and 1.5 GiB per concurrent ordinary JVM lane (heap + native/metaspace).
      budget_mib=$(( avail_mib - 4096 ))
      if [ "$budget_mib" -le 4096 ]; then
        mem_jobs=1
      else
        mem_jobs=$(( 1 + (budget_mib - 4096) / 1536 ))
      fi
      if [ "$mem_jobs" -lt "$default_tlc_jobs" ]; then
        default_tlc_jobs="$mem_jobs"
      fi
    fi
  fi
  [ "$default_tlc_jobs" -ge 1 ] || default_tlc_jobs=1
  if tlc_is_wsl2 || { [[ "$detected_cpus" =~ ^[0-9]+$ ]] && [ "$detected_cpus" -le 12 ]; }; then
    isolate_heavy=1
  fi
  local jobs="${AWAKEN_TLC_JOBS:-$default_tlc_jobs}" directory="$formal_tmp_root/tlc-models" index status first=0 failed="" key config
  local -a heavy=() order=() running=() alive=() verdict=() passed=()
  local -A reused=()
  [[ "$jobs" =~ ^[1-9][0-9]*$ ]] || { echo "AWAKEN_TLC_JOBS must be a positive integer, got $jobs" >&2; exit 2; }
  if [ "${tla_shard_total:-1}" -gt 1 ]; then
    local -a shard_indices=() filtered_queue=()
    local total_models="${#tlc_queue[@]}"
    mapfile -t shard_indices < <(
      printf '%s\n' "${tlc_queue[@]}" | python3 scripts/ci/tla_shards.py select \
        --shard "${tla_shard_index:-1}" --total "${tla_shard_total:-1}" \
        --weights formal/tla/tlc_weights.json
    )
    for index in "${shard_indices[@]}"; do
      filtered_queue+=("${tlc_queue[$index]}")
    done
    echo "TLC shard ${tla_shard_index:-1}/${tla_shard_total:-1}: selected ${#filtered_queue[@]}/$total_models models"
    tlc_queue=("${filtered_queue[@]}")
  fi
  mkdir -p "$directory"
  if [ "$formal_tier" = pr ] && [ "${AWAKEN_TLC_VERDICTS:-1}" != 0 ]; then
    mapfile -t verdict < <(printf '%s\n' "${tlc_queue[@]}" | python3 scripts/ci/tlc_verdicts.py plan \
      --state-root "$tlc_state_root" --java "${original_java:-$(command -v java)}" || true)
    [ "${#verdict[@]}" -eq "${#tlc_queue[@]}" ] || verdict=()
  fi
  for index in "${!verdict[@]}"; do
    read -r key status config <<< "${verdict[$index]}"
    if [ "$status" = hit ]; then
      reused[$index]=1
      echo "TLC verdict reused: $config passed before with identical inputs (key ${key:0:16})" > "$directory/$index.log"
      echo 0 > "$directory/$index.status"
    fi
  done
  for index in "${!tlc_queue[@]}"; do
    if [ -n "${reused[$index]:-}" ]; then
      continue
    elif [[ "${tlc_queue[$index]}" == "run_with_deadline "* ]]; then
      (
        set +e
        model_started=$SECONDS
        eval "${tlc_queue[$index]}" > "$directory/$index.log" 2>&1
        printf '%s\n' "$?" > "$directory/$index.status"
        printf '%s\n' "$((SECONDS - model_started))" > "$directory/$index.secs"
      )
    elif [[ "${tlc_queue[$index]}" == *" -workers "* ]]; then
      heavy+=("$index")
    fi
  done
  for index in "${!tlc_queue[@]}"; do
    [[ -n "${reused[$index]:-}" || "${tlc_queue[$index]}" == "run_with_deadline "* \
      || "${tlc_queue[$index]}" == *" -workers "* ]] || order+=("$index")
  done
  # One lane for the large-heap models; with one job they simply run first.
  # On WSL2 or smaller hosts (<=12 vCPU), finish heavy multi-worker JVMs before
  # starting ordinary JVMs to avoid CPU/swap resonance between -workers and GC.
  if [ "$jobs" -eq 1 ]; then
    order=("${heavy[@]}" "${order[@]}")
  elif [ "${#heavy[@]}" -gt 0 ] && [ "$isolate_heavy" -eq 1 ]; then
    for index in "${heavy[@]}"; do
      (
        set +e
        model_started=$SECONDS
        eval "${tlc_queue[$index]}" > "$directory/$index.log" 2>&1
        printf '%s\n' "$?" > "$directory/$index.status"
        printf '%s\n' "$((SECONDS - model_started))" > "$directory/$index.secs"
      )
    done
  elif [ "${#heavy[@]}" -gt 0 ]; then
    (
      set +e
      for index in "${heavy[@]}"; do
        model_started=$SECONDS
        eval "${tlc_queue[$index]}" > "$directory/$index.log" 2>&1
        printf '%s\n' "$?" > "$directory/$index.status"
        printf '%s\n' "$((SECONDS - model_started))" > "$directory/$index.secs"
      done
    ) &
    jobs=$((jobs - 1))
  fi
  for index in "${order[@]}"; do
    while [ "${#running[@]}" -ge "$jobs" ]; do
      wait -n "${running[@]}" || true
      alive=()
      for status in "${running[@]}"; do kill -0 "$status" 2>/dev/null && alive+=("$status"); done
      running=("${alive[@]}")
    done
    (
      set +e
      model_started=$SECONDS
      eval "${tlc_queue[$index]}" > "$directory/$index.log" 2>&1
      printf '%s\n' "$?" > "$directory/$index.status"
      printf '%s\n' "$((SECONDS - model_started))" > "$directory/$index.secs"
    ) &
    running+=("$!")
  done
  wait
  local timing_report="target/test-timings/formal-tlc-timings-${formal_scope:-all}.json"
  local timing_tsv="$directory/timings.tsv"
  : > "$timing_tsv"
  for index in "${!tlc_queue[@]}"; do
    cat "$directory/$index.log"
    status="$(cat "$directory/$index.status" 2>/dev/null || echo 1)"
    if [ -r "$directory/$index.secs" ]; then
      local model_cfg model_secs
      model_cfg="$(printf '%s' "${tlc_queue[$index]}" | grep -oE 'formal/tla/[A-Za-z0-9_.-]+\.cfg' | head -1 || true)"
      model_secs="$(cat "$directory/$index.secs" 2>/dev/null || echo 0)"
      [ -z "$model_cfg" ] || printf '%s\t%s\t%s\n' "$model_cfg" "$model_secs" "$status" >> "$timing_tsv"
    fi
    if [ "$status" != 0 ] && [ "$first" = 0 ]; then
      first="$status"; failed="${tlc_queue[$index]}"
    elif [ "$status" = 0 ] && [ -z "${reused[$index]:-}" ] && [ -n "${verdict[$index]:-}" ]; then
      read -r key status config <<< "${verdict[$index]}"
      [ "$key" = - ] || passed+=("$key $config")
    fi
  done
  if [ -s "$timing_tsv" ]; then
    python3 scripts/ci/tla_shards.py write-timings \
      --tsv "$timing_tsv" \
      --output "$timing_report" \
      --scope "${formal_scope:-all}" \
      --shard "${tla_shard_index:-1}" \
      --total "${tla_shard_total:-1}" || true
  fi
  if [ "${#verdict[@]}" -gt 0 ]; then
    echo "TLC: ${#tlc_queue[@]} models, ${#reused[@]} reused from recorded passes, $((${#tlc_queue[@]} - ${#reused[@]})) checked"
    [ "${#passed[@]}" -eq 0 ] || printf '%s\n' "${passed[@]}" | python3 scripts/ci/tlc_verdicts.py record || true
  fi
  tlc_queue=()
  if [ "$first" != 0 ]; then
    formal_failure_kind="execution-failed"
    formal_failure_stage="tlc"
    formal_failure_subject="$(printf '%s' "$failed" | grep -oE 'formal/tla/[A-Za-z0-9]+\.cfg' | head -1 || true)"
    echo "TLC model failed (exit $first): $failed" >&2
    exit "$first"
  fi
}
if [ "$formal_scope" = kani ] || [ "$formal_scope" = kani-1 ] || [ "$formal_scope" = kani-2 ]; then
  :
elif [ "$tlc_available" -eq 1 ]; then
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-run-budget-admission" \
    -config formal/tla/SessionRunBudgetAdmission.cfg formal/tla/SessionRunBudgetAdmission.tla
  # The standalone instance loads the canonical transition owner from
  # formal/tla/RunIngressKernel.tla; TLC checks that composition through this
  # one configuration rather than maintaining a second kernel configuration.
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/run-ingress" \
    -config formal/tla/RunIngress.cfg formal/tla/RunIngress.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/commit-epoch-guard" \
    -config formal/tla/CommitEpochGuard.cfg formal/tla/CommitEpochGuard.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/dream-cleanup-boundary" \
    -config formal/tla/DreamCleanupBoundary.cfg \
    formal/tla/DreamCleanupBoundary.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/thread-state" \
    -config formal/tla/ThreadState.cfg formal/tla/ThreadState.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" -workers 8 \
    -metadir "$tlc_state_root/store-history" \
    -config formal/tla/StoreHistory.cfg formal/tla/StoreHistory.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/S3Publication" \
    -config formal/tla/S3Publication.cfg formal/tla/S3Publication.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/S3Reachability" \
    -config formal/tla/S3Reachability.cfg formal/tla/S3Reachability.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/S3DispatchDiscovery" \
    -config formal/tla/S3DispatchDiscovery.cfg formal/tla/S3DispatchDiscovery.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/S3ClaimRouteRetention" \
    -config formal/tla/S3ClaimRouteRetention.cfg formal/tla/S3ClaimRouteRetention.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/work-queue" \
    -config formal/tla/WorkQueue.cfg formal/tla/WorkQueue.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-activity" \
    -config formal/tla/SessionActivity.cfg formal/tla/SessionActivity.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-history-storage" \
    -config formal/tla/SessionHistoryStorage.cfg formal/tla/SessionHistoryStorage.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-root" \
    -config formal/tla/SessionRoot.cfg formal/tla/SessionRoot.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-event-protocol" \
    -config formal/tla/SessionEventProtocol.cfg \
    formal/tla/SessionEventProtocol.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/delegation" \
    -config formal/tla/Delegation.cfg formal/tla/Delegation.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/tool-batch" \
    -config formal/tla/ToolBatch.cfg formal/tla/ToolBatch.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/tool-schedule" \
    -config formal/tla/ToolSchedule.cfg formal/tla/ToolSchedule.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/runtime-system" \
    -config formal/tla/RuntimeSystem.cfg formal/tla/RuntimeSystem.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/runtime-implementation" \
    -config formal/tla/RuntimeImplementation.cfg formal/tla/RuntimeImplementation.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/thread-commit-projection" \
    -config formal/tla/ThreadCommitProjection.cfg formal/tla/ThreadCommitProjection.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/remote-tool" \
    -config formal/tla/RemoteTool.cfg formal/tla/RemoteTool.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/remote-attempt" \
    -config formal/tla/RemoteAttempt.cfg formal/tla/RemoteAttempt.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/authz-kernel" \
    -config formal/tla/AuthzKernel.cfg formal/tla/AuthzKernel.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-ownership" \
    -config formal/tla/SessionOwnership.cfg formal/tla/SessionOwnership.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-deletion" \
    -config formal/tla/SessionDeletion.cfg formal/tla/SessionDeletion.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-deletion-unconfirmed" \
    -config formal/tla/SessionDeletionUnconfirmed.cfg formal/tla/SessionDeletion.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/workspace-path-projection" \
    -config formal/tla/WorkspacePathProjection.cfg \
    formal/tla/WorkspacePathProjection.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-runtime-projection" \
    -config formal/tla/SessionRuntimeProjection.cfg \
    formal/tla/SessionRuntimeProjection.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-runtime-projection-opening" \
    -config formal/tla/SessionRuntimeProjectionOpening.cfg \
    formal/tla/SessionRuntimeProjection.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-environment-projection" \
    -config formal/tla/SessionEnvironmentProjection.cfg \
    formal/tla/SessionEnvironmentProjection.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-environment-convergence" \
    -config formal/tla/SessionEnvironmentConvergence.cfg \
    formal/tla/SessionEnvironmentProjection.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-environment-terminal-owner" \
    -config formal/tla/SessionEnvironmentTerminalOwner.cfg \
    formal/tla/SessionEnvironmentProjection.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-environment-terminal-progress" \
    -config formal/tla/SessionEnvironmentTerminalProgress.cfg \
    formal/tla/SessionEnvironmentProjection.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" -workers 8 \
    -metadir "$tlc_state_root/managed-projection-publish" \
    -config formal/tla/ManagedProjectionPublish.cfg \
    formal/tla/ManagedProjectionPublish.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/managed-projection-inputs" \
    -config formal/tla/ManagedProjectionPublishInputs.cfg \
    formal/tla/ManagedProjectionPublish.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/managed-projection-topology" \
    -config formal/tla/ManagedProjectionPublishTopology.cfg \
    formal/tla/ManagedProjectionPublish.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/agent-message-protocol" \
    -config formal/tla/AgentMessageProtocol.cfg \
    formal/tla/AgentMessageProtocol.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/agent-message-protocol-early-receipt" \
    -config formal/tla/AgentMessageProtocolEarlyReceipt.cfg \
    formal/tla/AgentMessageProtocol.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/agent-message-protocol-late-receipt-recovery" \
    -config formal/tla/AgentMessageProtocolLateReceiptRecovery.cfg \
    formal/tla/AgentMessageProtocol.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/tool-permission-policy" \
    -config formal/tla/ToolPermissionPolicy.cfg \
    formal/tla/ToolPermissionPolicy.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-network-policy" \
    -config formal/tla/SessionNetworkPolicy.cfg formal/tla/SessionNetworkPolicy.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/circuit-breaker" \
    -config formal/tla/CircuitBreaker.cfg formal/tla/CircuitBreaker.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/config-cas" \
    -config formal/tla/AggregateCAS.cfg formal/tla/AggregateCAS.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/deployment-cas" \
    -config formal/tla/DeploymentCAS.cfg formal/tla/DeploymentCAS.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/live-inbox" \
    -config formal/tla/LiveInbox.cfg formal/tla/LiveInbox.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/service-lifecycle" \
    -config formal/tla/ServiceLifecycle.cfg formal/tla/ServiceLifecycle.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/observation-reconcile" \
    -config formal/tla/ObservationReconcile.cfg formal/tla/ObservationReconcile.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/executable-projection-refresh" \
    -config formal/tla/ExecutableProjectionRefresh.cfg \
    formal/tla/ExecutableProjectionRefresh.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/checkpoint-recovery" \
    -config formal/tla/CheckpointRecovery.cfg formal/tla/CheckpointRecovery.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/background-task" \
    -config formal/tla/BackgroundTask.cfg formal/tla/BackgroundTask.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/sandbox-control-publication" \
    -config formal/tla/SandboxControlPublication.cfg \
    formal/tla/SandboxControlPublication.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/memory-invalidation-lifecycle" \
    -config formal/tla/MemoryInvalidationLifecycle.cfg \
    formal/tla/MemoryInvalidationLifecycle.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/memory-participant-ownership" \
    -config formal/tla/MemoryParticipantOwnership.cfg \
    formal/tla/MemoryParticipantOwnership.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/memory-extraction" \
    -config formal/tla/MemoryExtraction.cfg \
    formal/tla/MemoryExtraction.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/eval-evidence" \
    -config formal/tla/EvalEvidence.cfg formal/tla/EvalEvidence.tla
  if [ "$formal_scope" != tla-2 ]; then
    run_required_rust_tests -p awaken-eval --lib \
      outcome_judge::tests::eval_evidence_decision_table_cross_checks_frozen_complete_model --locked -- --exact
  fi
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/webhook-outbox" \
    -config formal/tla/WebhookOutbox.cfg formal/tla/WebhookOutbox.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/webhook-subscription" \
    -config formal/tla/WebhookSubscription.cfg formal/tla/WebhookSubscription.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/registration-intent" \
    -config formal/tla/RegistrationIntent.cfg formal/tla/RegistrationIntent.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/erasure-saga" \
    -config formal/tla/ErasureSaga.cfg formal/tla/ErasureSaga.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/credential-creation" \
    -config formal/tla/CredentialCreation.cfg formal/tla/CredentialCreation.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/memory-cas" \
    -config formal/tla/MemoryCAS.cfg formal/tla/MemoryCAS.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/memory-cas-copy" \
    -config formal/tla/MemoryCASCopy.cfg formal/tla/MemoryCAS.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/memory-retention" \
    -config formal/tla/MemoryCASRetention.cfg formal/tla/MemoryCAS.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/local-process-lifecycle" \
    -config formal/tla/LocalProcessLifecycle.cfg formal/tla/LocalProcessLifecycle.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/local-process-scope" \
    -config formal/tla/LocalProcessScope.cfg formal/tla/LocalProcessLifecycle.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/local-process-boundary" \
    -config formal/tla/LocalProcessBoundary.cfg formal/tla/LocalProcessLifecycle.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/local-process-renewal" \
    -config formal/tla/LocalProcessRenewal.cfg formal/tla/LocalProcessLifecycle.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/local-process-recovery" \
    -config formal/tla/LocalProcessRecovery.cfg formal/tla/LocalProcessRecovery.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/local-process-refresh" \
    -config formal/tla/LocalProcessRefresh.cfg formal/tla/LocalProcessRefresh.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/local-repository-effect" \
    -config formal/tla/LocalRepositoryEffect.cfg formal/tla/LocalRepositoryEffect.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/local-process-deadline" \
    -config formal/tla/LocalProcessDeadline.cfg formal/tla/LocalProcessDeadline.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" -workers 8 \
    -metadir "$tlc_state_root/session-execution-binding" \
    -config formal/tla/SessionExecutionBinding.cfg formal/tla/SessionExecutionBinding.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-execution-replacement" \
    -config formal/tla/SessionExecutionReplacement.cfg formal/tla/SessionExecutionReplacement.tla
  # The same complete four-generation baseline is first qualified by the
  # mutation runner at this budget. A deadline exit is a failed formal gate,
  # never evidence that the model was fully explored.
  tlc_model run_with_deadline 1800 java -Xmx4096m -XX:+UseParallelGC \
    -jar "$tla_jar" -workers 8 \
    -metadir "$tlc_state_root/session-execution-replacement-chain" \
    -config formal/tla/SessionExecutionReplacementChain.cfg formal/tla/SessionExecutionReplacement.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/skill-version-pin" \
    -config formal/tla/SkillVersionPin.cfg formal/tla/SkillVersionPin.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/tool-result-protocol" \
    -config formal/tla/ToolResultProtocol.cfg formal/tla/ToolResultProtocol.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/worker-drain" \
    -config formal/tla/WorkerDrain.cfg formal/tla/WorkerDrain.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/worker-authority-evidence" \
    -config formal/tla/WorkerAuthorityEvidence.cfg formal/tla/WorkerAuthorityEvidence.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/worker-credential-liveness" \
    -config formal/tla/WorkerCredentialLiveness.cfg \
    formal/tla/WorkerCredentialLiveness.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/acp-local-binding-batch" \
    -config formal/tla/AcpLocalBindingBatch.cfg formal/tla/AcpLocalBindingBatch.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/acp-observation-refresh" \
    -config formal/tla/AcpObservationRefresh.cfg formal/tla/AcpObservationRefresh.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/acp-projected-binding-use" \
    -config formal/tla/AcpProjectedBindingUse.cfg formal/tla/AcpProjectedBindingUse.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/audit-commit" \
    -config formal/tla/AuditCommit.cfg formal/tla/AuditCommit.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/config-activation" \
    -config formal/tla/ConfigActivation.cfg formal/tla/ConfigActivation.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/inference-access-publication" \
    -config formal/tla/InferenceAccessPublication.cfg \
    formal/tla/InferenceAccessPublication.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/resource-binding-effect" \
    -config formal/tla/ResourceBindingEffect.cfg formal/tla/ResourceBindingEffect.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/agent-input-revision" \
    -config formal/tla/AgentInputRevision.cfg formal/tla/AgentInputRevision.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/outcome-lifecycle" \
    -config formal/tla/OutcomeLifecycle.cfg formal/tla/OutcomeLifecycle.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-resource-activation" \
    -config formal/tla/SessionResourceActivation.cfg \
    formal/tla/SessionResourceActivation.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-unmaterialized-cleanup" \
    -config formal/tla/SessionUnmaterializedCleanup.cfg formal/tla/SessionUnmaterializedCleanup.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-unmaterialized-cleanup-target" \
    -config formal/tla/SessionUnmaterializedCleanupTarget.cfg formal/tla/SessionUnmaterializedCleanup.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/resource-dispatch" \
    -config formal/tla/ResourceDispatch.cfg formal/tla/ResourceDispatch.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/resource-reclamation" \
    -config formal/tla/ResourceReclamation.cfg \
    formal/tla/ResourceReclamation.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/management-audit-intent" \
    -config formal/tla/ManagementAuditIntent.cfg formal/tla/ManagementAuditIntent.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/credential-inventory" \
    -config formal/tla/CredentialInventory.cfg formal/tla/CredentialInventory.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/managed-credential-creation" \
    -config formal/tla/ManagedCredentialCreation.cfg \
    formal/tla/ManagedCredentialCreation.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/verified-profile-admission" \
    -config formal/tla/VerifiedProfileAdmission.cfg formal/tla/VerifiedProfileAdmission.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" -workers 8 \
    -metadir "$tlc_state_root/managed-credential-rollout" \
    -config formal/tla/ManagedCredentialRollout.cfg \
    formal/tla/ManagedCredentialRollout.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" -workers 8 \
    -metadir "$tlc_state_root/managed-credential-rollout-progress" \
    -config formal/tla/ManagedCredentialRolloutProgress.cfg \
    formal/tla/ManagedCredentialRollout.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/rollout-event-identity" \
    -config formal/tla/RolloutEventIdentity.cfg \
    formal/tla/RolloutEventIdentity.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/managed-vault-deletion" \
    -config formal/tla/ManagedVaultDeletion.cfg \
    formal/tla/ManagedVaultDeletion.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/mcp-server" \
    -config formal/tla/McpServer.cfg formal/tla/McpServer.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/mcp-credential-delivery" \
    -config formal/tla/McpCredentialDelivery.cfg \
    formal/tla/McpCredentialDelivery.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/worker-replacement" \
    -config formal/tla/WorkerReplacement.cfg formal/tla/WorkerReplacement.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/acp-boundary" \
    -config formal/tla/AcpBoundary.cfg formal/tla/AcpBoundary.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/credential-effect-boundary" \
    -config formal/tla/CredentialEffectBoundary.cfg \
    formal/tla/CredentialEffectBoundary.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" -workers 8 \
    -metadir "$tlc_state_root/session-realization-mutex" \
    -config formal/tla/SessionRealizationMutex.cfg \
    formal/tla/SessionRealizationMutex.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-realization-publication" \
    -config formal/tla/SessionRealizationPublication.cfg formal/tla/SessionRealizationMutex.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-realization-renewal" \
    -config formal/tla/SessionRealizationRenewal.cfg formal/tla/SessionRealizationMutex.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-realization-authority" \
    -config formal/tla/SessionRealizationAuthority.cfg formal/tla/SessionRealizationAuthority.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-realization-continuation" \
    -config formal/tla/SessionRealizationContinuation.cfg formal/tla/SessionRealizationContinuation.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/worker-authority-exit" \
    -config formal/tla/WorkerAuthorityExit.cfg formal/tla/WorkerAuthorityExit.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/worker-execution-authority" \
    -config formal/tla/WorkerExecutionAuthority.cfg formal/tla/WorkerExecutionAuthority.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/credential-rotation-workflow" \
    -config formal/tla/CredentialRotationWorkflow.cfg \
    formal/tla/CredentialRotationWorkflow.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/credential-rotation-workflow-reachability" \
    -config formal/tla/CredentialRotationWorkflowReachability.cfg \
    formal/tla/CredentialRotationWorkflow.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/deployment-execution-workflow" \
    -config formal/tla/DeploymentExecutionWorkflow.cfg \
    formal/tla/DeploymentExecutionWorkflow.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/deployment-execution-workflow-reachability" \
    -config formal/tla/DeploymentExecutionWorkflowReachability.cfg \
    formal/tla/DeploymentExecutionWorkflow.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/resource-lifecycle-workflow" \
    -config formal/tla/ResourceLifecycleWorkflow.cfg \
    formal/tla/ResourceLifecycleWorkflow.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/resource-lifecycle-workflow-reachability" \
    -config formal/tla/ResourceLifecycleWorkflowReachability.cfg \
    formal/tla/ResourceLifecycleWorkflow.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -workers auto \
    -metadir "$tlc_state_root/session-run-protocol" \
    -config formal/tla/SessionRunProtocol.cfg formal/tla/SessionRunProtocol.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-run-retirement" \
    -config formal/tla/SessionRunProtocolRetirement.cfg formal/tla/SessionRunProtocol.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-run-resolution" \
    -config formal/tla/SessionRunProtocolResolution.cfg formal/tla/SessionRunProtocol.tla
  tlc_model run_with_deadline 600 java -Xmx4096m -XX:+UseParallelGC \
    -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-run-commit-observation" \
    -config formal/tla/SessionRunCommitObservation.cfg formal/tla/SessionRunProtocol.tla
  tlc_model run_with_deadline 300 java -Xmx2048m -XX:+UseParallelGC \
    -jar "$tla_jar" -workers 4 \
    -metadir "$tlc_state_root/session-run-stop-evidence" \
    -config formal/tla/SessionRunStopEvidence.cfg formal/tla/SessionRunStopEvidence.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/terminal-reconciliation-scan" \
    -config formal/tla/TerminalReconciliationScan.cfg formal/tla/TerminalReconciliationScan.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/dispatch-maintenance-scheduling" \
    -config formal/tla/DispatchMaintenanceScheduling.cfg formal/tla/DispatchMaintenanceScheduling.tla
  # The complete three-generation/two-container configuration exceeded 300s
  # at 1024MiB/one worker; it completes in under a minute at this budget.
  tlc_model run_with_deadline 300 java -Xmx4096m -XX:+UseParallelGC \
    -jar "$tla_jar" -workers 8 \
    -metadir "$tlc_state_root/k8s-process-observation" \
    -config formal/tla/K8sProcessObservation.cfg formal/tla/K8sProcessObservation.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -workers auto \
    -metadir "$tlc_state_root/local-instance-recovery" \
    -config formal/tla/LocalInstanceRecovery.cfg formal/tla/LocalInstanceRecovery.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -metadir "$tlc_state_root/session-run-cancellation" \
    -config formal/tla/SessionRunProtocolCancellation.cfg formal/tla/SessionRunProtocol.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -workers auto \
    -metadir "$tlc_state_root/session-thread-tool-composition" \
    -config formal/tla/SessionThreadToolComposition.cfg \
    formal/tla/SessionThreadToolComposition.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -workers auto \
    -metadir "$tlc_state_root/session-start-protocol" \
    -config formal/tla/SessionStartProtocol.cfg \
    formal/tla/SessionStartProtocol.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -workers auto \
    -metadir "$tlc_state_root/session-start-protocol-reachability" \
    -config formal/tla/SessionStartProtocolReachability.cfg \
    formal/tla/SessionStartProtocol.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -workers auto \
    -metadir "$tlc_state_root/remote-worker-protocol" \
    -config formal/tla/RemoteWorkerProtocol.cfg formal/tla/RemoteWorkerProtocol.tla
  tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
    -workers auto \
    -metadir "$tlc_state_root/remote-worker-registration" \
    -config formal/tla/RemoteWorkerProtocolRegistration.cfg formal/tla/RemoteWorkerProtocol.tla
  for retirement_config in RetainedWorkerRetirement RetainedWorkerRetirementPrepared \
      RetainedWorkerRetirementUnknown RetainedWorkerRetirementLive; do
    tlc_model java -XX:+UseParallelGC -jar "$tla_jar" \
      -metadir "$tlc_state_root/$retirement_config" \
      -config "formal/tla/$retirement_config.cfg" formal/tla/RetainedWorkerRetirement.tla
  done
  tlc_run_queue
  # Model mutation adequacy for the critical authority models (leases,
  # fences, budgets, credentials, erasure) runs in the full tier only: each
  # family re-checks its green baseline, then requires every guard-removing
  # mutant to fail its exact named invariant. Every model above is checked
  # on every run; these mutants show its invariants are not vacuous.
  # Each family runs TLC in its own temporary workspace, so executing them
  # through a memory-bounded parallel queue preserves exact outputs and verdicts.
  tlc_auxiliary_jobs() {
    local default_jobs=4 detected_cpus meminfo_path="${AWAKEN_TLC_MEMINFO_PATH:-/proc/meminfo}"
    local avail_kib avail_mib mem_jobs jobs
    if command -v nproc >/dev/null 2>&1; then
      detected_cpus="$(nproc 2>/dev/null || echo 16)"
      if [[ "$detected_cpus" =~ ^[0-9]+$ ]] && [ "$detected_cpus" -gt 0 ]; then
        default_jobs=$(( detected_cpus / 4 ))
        [ "$default_jobs" -ge 1 ] || default_jobs=1
        [ "$default_jobs" -le 4 ] || default_jobs=4
      fi
    fi
    if [ -r "$meminfo_path" ]; then
      avail_kib="$(awk '/^MemAvailable:/ { print $2; exit }' "$meminfo_path" 2>/dev/null || true)"
      if [[ "$avail_kib" =~ ^[0-9]+$ ]]; then
        avail_mib=$(( avail_kib / 1024 ))
        if [ "$avail_mib" -le 6144 ]; then
          mem_jobs=1
        else
          mem_jobs=$(( (avail_mib - 4096) / 2048 ))
          [ "$mem_jobs" -ge 1 ] || mem_jobs=1
        fi
        [ "$mem_jobs" -ge "$default_jobs" ] || default_jobs="$mem_jobs"
      fi
    fi
    jobs="${AWAKEN_TLC_JOBS:-$default_jobs}"
    [[ "$jobs" =~ ^[1-9][0-9]*$ ]] || { echo "AWAKEN_TLC_JOBS must be a positive integer, got $jobs" >&2; exit 2; }
    printf '%s\n' "$jobs"
  }
  if [ "$formal_scope" != tla-2 ]; then
  tlc_aux_jobs="$(tlc_auxiliary_jobs)"
  if [ "$formal_tier" = full ]; then
    tlc_mutation_queue=()
    tlc_mutation_add() {
      local command
      printf -v command '%q ' "$@"
      tlc_mutation_queue+=("$command")
    }
    tlc_mutation_add python3 scripts/ci/check_formal_mutations.py --session-budget-admission-model-mutants "$tla_jar"
    tlc_mutation_add python3 scripts/ci/check_formal_mutations.py --work-queue-stop-model-mutants "$tla_jar"
    tlc_mutation_add python3 scripts/ci/check_formal_mutations.py --session-ownership-model-mutants "$tla_jar"
    tlc_mutation_add python3 scripts/ci/check_formal_mutations.py --config-cas-model-mutant "$tla_jar"
    tlc_mutation_add python3 scripts/ci/check_formal_mutations.py --background-completion-model-mutant "$tla_jar"
    tlc_mutation_add python3 scripts/ci/check_formal_mutations.py --file-reclamation-model-mutants "$tla_jar"
    tlc_mutation_add python3 scripts/ci/check_formal_mutations.py --s3-storage-model-mutants "$tla_jar"
    tlc_mutation_add python3 scripts/ci/check_formal_mutations.py --resource-preparation-model-mutant "$tla_jar"
    tlc_mutation_add python3 scripts/ci/check_formal_mutations.py --realization-renewal-model-mutant "$tla_jar"
    tlc_mutation_add python3 scripts/ci/check_formal_mutations.py --erasure-checkpoint-model-mutants "$tla_jar"
    tlc_mutation_add python3 scripts/ci/check_formal_mutations.py --credential-creation-model-mutants "$tla_jar"
    tlc_mutation_add python3 scripts/ci/check_formal_mutations.py --mcp-credential-model-mutants "$tla_jar"
    tlc_mutation_add python3 scripts/ci/check_formal_mutations.py --credential-effect-model-mutants "$tla_jar"
    tlc_mutation_add python3 scripts/ci/check_formal_mutations.py --acp-binding-model-mutants "$tla_jar"
    tlc_mutation_add python3 scripts/ci/check_formal_mutations.py --acp-boundary-model-mutants "$tla_jar"
    tlc_mutation_add python3 scripts/ci/check_formal_mutations.py --acp-observation-model-mutants "$tla_jar"
    tlc_mutation_add python3 scripts/ci/check_formal_mutations.py --acp-projection-model-mutants "$tla_jar"
    tlc_mutation_dir="$formal_tmp_root/tlc-mutations"
    mkdir -p "$tlc_mutation_dir"
    tlc_mutation_running=()
    for tlc_mut_idx in "${!tlc_mutation_queue[@]}"; do
      while [ "${#tlc_mutation_running[@]}" -ge "$tlc_aux_jobs" ]; do
        wait -n "${tlc_mutation_running[@]}" || true
        tlc_mut_alive=()
        for tlc_mut_pid in "${tlc_mutation_running[@]}"; do
          kill -0 "$tlc_mut_pid" 2>/dev/null && tlc_mut_alive+=("$tlc_mut_pid")
        done
        tlc_mutation_running=("${tlc_mut_alive[@]}")
      done
      (
        set +e
        eval "${tlc_mutation_queue[$tlc_mut_idx]}" > "$tlc_mutation_dir/$tlc_mut_idx.log" 2>&1
        printf '%s\n' "$?" > "$tlc_mutation_dir/$tlc_mut_idx.status"
      ) &
      tlc_mutation_running+=("$!")
    done
    wait
    tlc_mut_first=0
    tlc_mut_failed=""
    for tlc_mut_idx in "${!tlc_mutation_queue[@]}"; do
      tlc_mut_rc="$(cat "$tlc_mutation_dir/$tlc_mut_idx.status" 2>/dev/null || echo 1)"
      if [ "$tlc_mut_rc" -ne 0 ] || [ "${AWAKEN_FORMAL_VERBOSE:-0}" = 1 ]; then
        cat "$tlc_mutation_dir/$tlc_mut_idx.log"
      else
        tlc_mut_summary="$(awk 'NF { last = $0 } END { print last }' "$tlc_mutation_dir/$tlc_mut_idx.log" 2>/dev/null || true)"
        if [ -n "$tlc_mut_summary" ]; then
          printf 'TLC mutation PASS: %s\n' "$tlc_mut_summary"
        else
          printf 'TLC mutation PASS: %s\n' "${tlc_mutation_queue[$tlc_mut_idx]}"
        fi
      fi
      if [ "$tlc_mut_rc" -ne 0 ] && [ "$tlc_mut_first" -eq 0 ]; then
        tlc_mut_first="$tlc_mut_rc"
        tlc_mut_failed="${tlc_mutation_queue[$tlc_mut_idx]}"
      fi
    done
    if [ "$tlc_mut_first" -ne 0 ]; then
      formal_failure_kind="execution-failed"
      formal_failure_stage="tlc-mutations"
      formal_failure_subject="$tlc_mut_failed"
      echo "TLC mutation check failed (exit $tlc_mut_first): $tlc_mut_failed" >&2
      exit "$tlc_mut_first"
    fi
  fi
  trace_configs=("$rendered_trace_dir"/RustTrace*.cfg "$observation_rendered_dir"/RustTrace*.cfg)
  trace_status_dir="$formal_tmp_root/tlc-traces"
  mkdir -p "$trace_status_dir"
  trace_running=()
  for trace_idx in "${!trace_configs[@]}"; do
    trace_config="${trace_configs[$trace_idx]}"
    trace_module="${trace_config%.cfg}.tla"
    trace_name="$(basename "$trace_module" .tla)"
    while [ "${#trace_running[@]}" -ge "$tlc_aux_jobs" ]; do
      wait -n "${trace_running[@]}" || true
      trace_alive=()
      for trace_pid in "${trace_running[@]}"; do
        kill -0 "$trace_pid" 2>/dev/null && trace_alive+=("$trace_pid")
      done
      trace_running=("${trace_alive[@]}")
    done
    (
      set +e
      trace_tmp="$tlc_state_root/tmp-$trace_name"
      mkdir -p "$trace_tmp"
      java "${AWAKEN_TLC_DEFAULT_XMX:--Xmx1024m}" "-Djava.io.tmpdir=$trace_tmp" -XX:+UseParallelGC \
        -jar "$tla_jar" \
        -metadir "$tlc_state_root/$trace_name" \
        -config "$trace_config" "$trace_module" > "$formal_artifact_dir/$trace_name.log" 2>&1
      printf '%s\n' "$?" > "$trace_status_dir/$trace_idx.status"
    ) &
    trace_running+=("$!")
  done
  wait
  trace_first=0
  trace_failed=""
  for trace_idx in "${!trace_configs[@]}"; do
    trace_config="${trace_configs[$trace_idx]}"
    trace_module="${trace_config%.cfg}.tla"
    trace_name="$(basename "$trace_module" .tla)"
    trace_rc="$(cat "$trace_status_dir/$trace_idx.status" 2>/dev/null || echo 1)"
    if [ "$trace_rc" -ne 0 ] || [ "${AWAKEN_FORMAL_VERBOSE:-0}" = 1 ]; then
      cat "$formal_artifact_dir/$trace_name.log"
    else
      trace_summary="$(grep -E '^(Model checking completed\.|Finished in )' "$formal_artifact_dir/$trace_name.log" 2>/dev/null | paste -sd ' ' - || true)"
      if [ -n "$trace_summary" ]; then
        printf 'TLC trace PASS: %s (%s)\n' "$trace_name" "$trace_summary"
      else
        printf 'TLC trace PASS: %s\n' "$trace_name"
      fi
    fi
    if [ "$trace_rc" -ne 0 ] && [ "$trace_first" -eq 0 ]; then
      trace_first="$trace_rc"
      trace_failed="$trace_name"
    fi
  done
  if [ "$trace_first" -ne 0 ]; then
    formal_failure_kind="execution-failed"
    formal_failure_stage="tlc-trace"
    formal_failure_subject="$trace_failed"
    echo "TLC trace refinement failed (exit $trace_first): $trace_failed" >&2
    exit "$trace_first"
  fi
  fi
else
  echo "skipped TLC: set TLA2TOOLS_JAR and install Java 11+"
  missing=1
fi

if [ "$require_tools" -eq 1 ] && [ "$missing" -ne 0 ]; then
  echo "formal verification tools are required but unavailable" >&2
  exit 1
fi
formal_body_complete=1
