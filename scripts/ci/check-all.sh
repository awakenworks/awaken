#!/usr/bin/env bash
# Run every repository guardrail.
#
# On failure, ends with a summary that names each failed check and the exact
# command to reproduce it standalone, so the fix loop is: read summary → run
# one command → fix → retry.
#
# External CI can run independent gates concurrently without duplicating this
# release manifest: `scripts/ci/check-all.sh --group <name>`. The default remains
# the complete, sequential local gate.
set -uo pipefail
cd "$(dirname "$0")/../.."
source scripts/ci/_provider_environment.sh
awaken_unset_ambient_api_keys
awaken_append_repo_tools
source scripts/ci/_cargo_target.sh && awaken_configure_gate_temp "$PWD" || exit $?

groups=(static docs rust api contracts formal reliability postgres kubernetes k3d frontend e2e sandbox)
requested_group=all
selected_groups=()
stage_receipt=""
formal_scope=all
formal_scope_seen=0
# `--full-gate` is the scheduled entry point: every group, a log, and a summary.
# `--record` additionally blesses scripts/ci/gate_record.json — but only after
# the run below finds nothing failed, because a record written by a partial run
# is exactly the claim nobody earned. docs/adr/0080 owns the policy.
full_gate=0
record_full_gate=0
original_arguments=("$@")
usage() {
  echo "usage: scripts/ci/check-all.sh [--group <name>|--groups <a,b,...>|--list-groups|--full-gate [--record]] [--formal-scope <all|kani|kani-1|kani-2|tla|tla-1|tla-2>] [--stage-receipt <path>]" >&2
  exit 2
}
is_valid_group() {
  local candidate="$1" g
  for g in "${groups[@]}"; do
    [ "$candidate" = "$g" ] && return 0
  done
  return 1
}
group_selected() {
  local candidate="$1" g
  if [ "$requested_group" = all ]; then
    return 0
  fi
  for g in "${selected_groups[@]}"; do
    [ "$candidate" = "$g" ] && return 0
  done
  return 1
}
while [ "$#" -gt 0 ]; do
  case "$1" in
    --full-gate)
      full_gate=1
      shift
      ;;
    --record)
      [ "$full_gate" -eq 1 ] || usage
      record_full_gate=1
      shift
      ;;
    --group)
      [ -n "${2:-}" ] || usage
      [ "$requested_group" = all ] || usage
      is_valid_group "$2" || { echo "unknown check group: $2" >&2; exit 2; }
      requested_group="$2"
      selected_groups=("$2")
      shift 2
      ;;
    --groups)
      [ -n "${2:-}" ] || usage
      [ "$requested_group" = all ] || usage
      IFS=, read -r -a raw_groups <<< "$2"
      [ "${#raw_groups[@]}" -gt 0 ] || usage
      declare -A seen_req=()
      for g in "${raw_groups[@]}"; do
        is_valid_group "$g" || { echo "unknown check group: $g" >&2; exit 2; }
        [ -z "${seen_req[$g]:-}" ] || { echo "duplicate check group: $g" >&2; exit 2; }
        seen_req["$g"]=1
        selected_groups+=("$g")
      done
      requested_group="$2"
      shift 2
      ;;
    --formal-scope)
      if [ "$formal_scope_seen" -ne 0 ] || [ "$#" -lt 2 ]; then
        usage
      fi
      case "$2" in
        all|kani|kani-1|kani-2|tla|tla-1|tla-2) ;;
        *) usage ;;
      esac
      formal_scope="$2"
      formal_scope_seen=1
      shift 2
      ;;
    --stage-receipt)
      [ -n "${2:-}" ] || usage
      stage_receipt="$2"
      shift 2
      ;;
    --list-groups)
      printf '%s\n' "${groups[@]}"
      exit 0
      ;;
    *)
      usage
      ;;
  esac
done
if [ "$full_gate" -eq 1 ] && [ "$requested_group" != all ]; then
  usage
fi
if [ "$formal_scope" != all ]; then
  if [ "$full_gate" -eq 1 ] || [ "$requested_group" != formal ]; then
    usage
  fi
fi

source scripts/ci/_build_observation.sh
if [ "$full_gate" -eq 1 ]; then
  export AWAKEN_BUILD_WORKLOAD_KIND=qualification
elif [ "$requested_group" = formal ] && [ "${AWAKEN_BUILD_WORKLOAD_KIND:-}" != qualification ]; then
  export AWAKEN_BUILD_WORKLOAD_KIND=formal
else
  export AWAKEN_BUILD_WORKLOAD_KIND="${AWAKEN_BUILD_WORKLOAD_KIND:-feedback}"
fi
export AWAKEN_BUILD_OBSERVATION_KIND="${AWAKEN_BUILD_OBSERVATION_KIND:-project}"
awaken_begin_build_observation "check-all:$requested_group:full=$full_gate" || exit $?

gate_candidate_revision="${AWAKEN_FULL_GATE_CANDIDATE:-$(git rev-parse --verify HEAD)}" || exit 1
if [ "$requested_group" = formal ] && [ "$full_gate" -eq 0 ] \
    && [ "${AWAKEN_CARGO_ADMITTED:-}" != 1 ] && [ "${AWAKEN_ADMISSION_PHASE_MODE:-}" != 1 ] \
    && [ "$(uname -s)" = Linux ]; then
  source scripts/ci/_deadline.sh
  formal_budget="${AWAKEN_FORMAL_TIMEOUT_SECONDS:-86400}"
  [[ "$formal_budget" =~ ^[1-9][0-9]*$ ]] || { echo 'invalid formal group deadline' >&2; exit 2; }
  run_with_deadline --cooperative-admit "$formal_budget" "$0" "${original_arguments[@]}"
  exit $?
fi
if [ "$full_gate" -eq 1 ]; then
  export AWAKEN_ADMISSION_PROFILE=qualification
  if [ "${AWAKEN_CARGO_ADMITTED:-}" != 1 ]; then
    # The existing host lane admits the complete qualification, including its
    # Python/Java/container stages. Its shared external deadline starts after
    # admission; no second queue, executor or manually forged nested marker.
    python3 scripts/ci/gate_tools.py resources --profile qualification --require-host --observe || exit $?
    source scripts/ci/_deadline.sh
    host_cargo_directory=$(awaken_host_cargo_directory) || exit "$?"
    full_budget="${AWAKEN_FULL_GATE_TIMEOUT_SECONDS:-86400}"
    [[ "$full_budget" =~ ^[1-9][0-9]*$ ]] || { echo "invalid full-gate deadline" >&2; exit 2; }
    PATH="$host_cargo_directory:$PATH" \
    AWAKEN_FULL_GATE_CANDIDATE="$gate_candidate_revision" \
      run_with_deadline --admit "$full_budget" "$0" "${original_arguments[@]}"
    exit $?
  fi
  python3 scripts/ci/gate_tools.py resources --profile qualification --require-host || exit $?
fi

# A scheduled run needs a file to read afterwards, and a run that takes hours
# needs one even when a terminal goes away. Re-enter once with output teed; the
# marker variable is what stops that from recursing.
if [ "$full_gate" -eq 1 ] && [ -z "${AWAKEN_FULL_GATE_LOG:-}" ]; then
  full_gate_log_directory="${AWAKEN_FULL_GATE_LOG_DIR:-target/test-timings}"
  mkdir -p "$full_gate_log_directory"
  full_gate_log="$full_gate_log_directory/full-gate-$(date -u +%Y%m%dT%H%M%SZ).log"
  echo "full gate log: $full_gate_log"
  AWAKEN_FULL_GATE_CANDIDATE="$gate_candidate_revision" AWAKEN_FULL_GATE_LOG="$full_gate_log" \
    "$0" "${original_arguments[@]}" 2>&1 | tee "$full_gate_log"
  exit "${PIPESTATUS[0]}"
fi

failed=()   # labels of checks that failed
unset AWAKEN_FULL_GATE_CANDIDATE
repro=()    # standalone reproduce command, parallel to `failed`
first_failure_status=0
timing_file="${AWAKEN_TEST_TIMINGS_FILE:-$AWAKEN_BUILD_RUN_DIRECTORY/check-all-${requested_group}.tsv}"
initialize_timing_file() {
  mkdir -p "$(dirname "$timing_file")"
  if [ ! -e "$timing_file" ]; then
    printf 'group\tcheck\tstatus\tduration_seconds\texit_code\tfailure_kind\n' > "$timing_file"
  fi
}
rm -f "$timing_file"
initialize_timing_file
python3 scripts/ci/ci_performance.py register --kind gate --path "$timing_file" || exit $?

# Groups whose external tools have already been decided this run.
declare -A prechecked=()

source scripts/ci/_parallel_checks.sh
parallel_log_directory=$(mktemp -d "$(dirname "$timing_file")/static-checks.XXXXXX") || exit 1
default_static_jobs=4
if command -v nproc >/dev/null 2>&1; then
  detected_cpus="$(nproc 2>/dev/null || echo 4)"
  if [[ "$detected_cpus" =~ ^[0-9]+$ ]] && [ "$detected_cpus" -gt 0 ]; then
    default_static_jobs=$(( detected_cpus / 4 ))
    [ "$default_static_jobs" -ge 2 ] || default_static_jobs=2
    [ "$default_static_jobs" -le 8 ] || default_static_jobs=8
  fi
fi
parallel_checks_init "${AWAKEN_STATIC_JOBS:-$default_static_jobs}" "$parallel_log_directory" || {
  echo "invalid static check concurrency/budget" >&2; exit 2;
}
browser_bundle=
cleanup_browser_bundle() {
  if [ -n "$browser_bundle" ]; then
    awaken_remove_stale_gate_temp "$browser_bundle" || return 74
    browser_bundle=
  fi
}
trap 'parallel_checks_cancel; cleanup_browser_bundle; exit 130' INT
trap 'parallel_checks_cancel; cleanup_browser_bundle; exit 143' TERM
# A step that fails because of the host -- a full disk, a port another session
# holds, a registry that timed out -- is a 75 refusal, not a verdict on the
# change: land.py retries 75 and judges everything else. _environment_failure.py
# names the cause from the end of the step's output; 75 and 124 keep their own
# meaning. Prints the step's final status.
#
# The kernel's own count of memory kills is the other witness: a step that
# fails while the host killed a process for memory -- its own, or a neighbour
# whose loss it waited on -- failed under a host that could not run it, however
# its output reads, a timeout included. Third argument: the count at its start.
oom_kills() {
  # AWAKEN_VMSTAT_FILE stands in for /proc/vmstat in check-all's own fixture tests.
  awk '$1 == "oom_kill" { print $2; found = 1 } END { if (!found) print 0 }' \
    "${AWAKEN_VMSTAT_FILE:-/proc/vmstat}" 2>/dev/null || echo 0
}
environment_status() {
  local status="$1" log="$2" oom_before="${3:-}" cause oom_now
  if [ "$status" -ne 0 ] && [ "$status" -ne 75 ] && [ -n "$oom_before" ] \
      && oom_now="$(oom_kills)" && [ "$oom_now" -gt "$oom_before" ]; then
    echo "host failure, not the change: the kernel killed $((oom_now - oom_before)) process(es) for memory during this step; exiting 75 so it is rerun, not judged" >&2
    status=75
  elif [ "$status" -ne 0 ] && [ "$status" -ne 75 ] && [ "$status" -ne 124 ] \
      && cause="$(python3 scripts/ci/_environment_failure.py classify "$log")"; then
    echo "host failure, not the change: $cause; exiting 75 so it is rerun, not judged" >&2
    status=75
  fi
  echo "$status"
}
declare -A oom_at_submit=()

ci_group_begin() {
  if [ "${GITHUB_ACTIONS:-}" = "true" ]; then
    printf '::group::%s\n' "$1"
  fi
}

ci_group_end() {
  if [ "${GITHUB_ACTIONS:-}" = "true" ]; then
    printf '::endgroup::\n'
  fi
}

ci_error_annotation() {
  if [ "${GITHUB_ACTIONS:-}" = "true" ]; then
    printf '::error title=%s::%s\n' "$1" "$2"
  fi
}

parallel_checks_result() {
  local label="$1" status="$2" duration="$3" command="$4" log="$5" outcome=passed kind=none
  ci_group_begin "static: $label (${duration}s)"
  echo "-> $label (${duration}s)"
  cat "$log"
  status="$(environment_status "$status" "$log" "${oom_at_submit[$label]:-}")"
  ci_group_end
  if [ "$status" -ne 0 ]; then
    outcome=failed; failed+=("$label"); repro+=("$command")
    [ "$first_failure_status" -ne 0 ] || first_failure_status="$status"
    case "$status" in 75) kind=resource-unavailable ;; 124) kind=execution-timeout ;; *) kind=execution-failed ;; esac
    ci_error_annotation "Static check failed: $label" "exit=$status kind=$kind; reproduce: $command"
  fi
  initialize_timing_file
  printf 'static\t%s\t%s\t%s\t%s\t%s\n' "$label" "$outcome" "$duration" "$status" "$kind" >> "$timing_file"
  if [ "$status" -eq 75 ]; then
    parallel_checks_cancel
    echo "resource qualification unavailable; dependent checks were not started" >&2
    # If an earlier independent check already failed, keep that verdict.
    exit "$first_failure_status"
  fi
}

# A group's first check decides that group's environment first. Every external
# tool a group needs is declared in scripts/ci/gate_tools.json, and an absent one
# is reported as an absent tool here — never later, inside the check, wearing the
# name of whatever its absence happened to break.
precheck_group() {
  local group="$1"
  [ -z "${prechecked[$group]:-}" ] || return 0
  prechecked[$group]=1
  ci_group_begin "$group tool precheck"
  echo "-> $group tool precheck"
  # The floor every group needs to write its logs; below it the group would
  # crash on os error 28 mid-step instead of naming the disk. 75: rerun later.
  python3 scripts/ci/gate_tools.py disk --stage gate --disk-only || {
    local code=$?
    ci_group_end
    [ "$code" -ne 75 ] || { echo "resource qualification unavailable; the $group group did not start" >&2; exit 75; }
    failed+=("$group disk precheck"); repro+=("python3 scripts/ci/gate_tools.py disk --stage gate --disk-only")
    return 1
  }
  if [ "${AWAKEN_NO_PULL_IMAGES:-0}" != "1" ]; then
    python3 scripts/ci/gate_tools.py pull-images --gate "$group" || {
      local code=$?
      ci_group_end
      [ "$code" -ne 75 ] || { echo "required container image pre-pull unavailable; the $group group did not start" >&2; exit 75; }
      failed+=("$group image pre-pull"); repro+=("python3 scripts/ci/gate_tools.py pull-images --gate $group")
      return 1
    }
  fi
  if ! python3 scripts/ci/gate_tools.py require --gate "$group"; then
    ci_group_end
    failed+=("$group tool precheck")
    repro+=("python3 scripts/ci/gate_tools.py require --gate $group")
    return 1
  fi
  ci_group_end
}

# run "<group>" "<label>" <command...> — runs the check; on failure records its label and
# a reproduce command. Ordinary failures accumulate; unavailable prerequisites
# or resource qualification stop dependent work before it can obscure the cause.
run() {
  local group="$1" label="$2" started duration status code=0 kind=none; shift 2
  # Finish every admitted static check before a dependent group or receipt.
  [ "$group" = static ] || parallel_checks_drain
  if ! group_selected "$group"; then
    return 0
  fi
  if ! precheck_group "$group"; then
    echo "the $group group did not start; the lines above name what is missing and the fix" >&2
    exit 1
  fi
  if [ "$group" = static ]; then
    oom_at_submit["$label"]="$(oom_kills)"
    parallel_checks_submit "$label" "$@"
    return 0
  fi
  parallel_checks_drain
  ci_group_begin "$group: $label"
  echo "-> $label"
  started=$SECONDS
  # The step's output is kept so a failure can be checked for a host cause.
  local step_log oom_before
  oom_before="$(oom_kills)"
  step_log="$(mktemp "$parallel_log_directory/step.XXXXXX")" || step_log=/dev/null
  "$@" 2>&1 | tee "$step_log"
  code="${PIPESTATUS[0]}"
  if [ "$code" -ne 0 ] && [ "$step_log" = /dev/null ]; then
    echo "host failure, not the change: the step log could not be created; exiting 75 so it is rerun" >&2
    code=75
  elif [ "$code" -ne 0 ]; then
    code="$(environment_status "$code" "$step_log" "$oom_before")"
  fi
  [ "$step_log" = /dev/null ] || rm -f -- "$step_log"
  ci_group_end
  duration=$((SECONDS - started))
  if [ "$code" -eq 0 ]; then
    status=passed
    if [ "${GITHUB_ACTIONS:-}" = "true" ]; then
      echo "✓ $group: $label (${duration}s)"
    fi
  else
    status=failed
    failed+=("$label")
    repro+=("$*")
    [ "$first_failure_status" -ne 0 ] || first_failure_status="$code"
    case "$code" in 75) kind=resource-unavailable ;; 124) kind=execution-timeout ;; *) kind=execution-failed ;; esac
    ci_error_annotation "Gate failed ($group/$label)" "exit=$code kind=$kind; reproduce: $*"
  fi
  # A substrate runner may rotate its Cargo target directory. Timing telemetry
  # must never turn a completed release gate into an orchestration failure.
  initialize_timing_file
  printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$group" "$label" "$status" "$duration" "$code" "$kind" >> "$timing_file"
  if [ "$code" -eq 75 ]; then
    echo "resource qualification unavailable; dependent checks were not started" >&2
    cleanup_browser_bundle || echo "could not remove the owned browser bundle $browser_bundle" >&2
    # If an earlier independent check already failed, keep that verdict.
    exit "$first_failure_status"
  fi
}

prepare_browser_backend() {
  local directory="$1" executable
  case "$(uname -s)" in
    MINGW*|MSYS*|CYGWIN*) directory=$(cygpath -m "$directory") || return 74 ;;
  esac
  if [ -n "${AWAKEN_E2E_CARGO_TARGET_DIR:-}" ]; then
    export CARGO_TARGET_DIR="$AWAKEN_E2E_CARGO_TARGET_DIR"
  fi
  source scripts/ci/_deadline.sh
  # Admit and build the exact checkout before Playwright starts its server
  # readiness deadline. Both browser invocations use the same owned snapshot.
  executable=$(run_with_deadline --admit 3600 env -u AWAKEN_E2E_AWAKEN_BIN \
    node e2e/cargo_binary.mjs --production-bundle "$directory") || return "$?"
  if [ -z "$executable" ] || [[ "$executable" == *$'\n'* ]]; then
    echo "browser backend build did not return one executable path" >&2
    return 74
  fi
  printf '%s\n' "$executable" > "$1/executable.pending" || return 74
  mv -- "$1/executable.pending" "$1/executable.txt"
}

record_browser_bundle_error() {
  local message="$1"
  printf '%s\n' "$message" >&2
  failed+=("$message")
  repro+=("scripts/ci/check-all.sh --group frontend")
  if [ "$first_failure_status" -eq 0 ]; then first_failure_status=74; fi
}

run_frontend_browsers() {
  if ! browser_bundle=$(mktemp -d "${TMPDIR:-/tmp}/web-native.XXXXXX"); then
    record_browser_bundle_error "could not allocate an owned browser bundle"
    return
  fi
  run frontend "browser-native-artifacts" prepare_browser_backend "$browser_bundle"
  if [ -s "$browser_bundle/executable.txt" ]; then
    local -x AWAKEN_E2E_AWAKEN_BIN
    if IFS= read -r AWAKEN_E2E_AWAKEN_BIN < "$browser_bundle/executable.txt"; then
      run frontend "browser-e2e" pnpm -C web test:e2e
      # The same File cases retain their physical readonly oracles on an enforcing
      # substrate. Local covers their API/draft prefix; it cannot qualify isolation.
      run frontend "browser-readonly-e2e" env SESSION_ENVIRONMENT_TIER=namespace pnpm -C web test:e2e session-inputs.spec.ts --project=chromium --grep 'a readonly File is prepared by the original Run before model inspection|a selected conversation snapshot is immutable and message attachments survive later detachment'
    else
      record_browser_bundle_error "could not read the browser backend executable receipt"
    fi
  fi
  cleanup_browser_bundle ||
    record_browser_bundle_error "could not remove the owned browser bundle $browser_bundle"
}

run static "repository-hygiene self-test" python3 scripts/ci/check_repository_hygiene.py --self-test
run static "repository-hygiene" python3 scripts/ci/check_repository_hygiene.py
run static "git-dep-pins" python3 scripts/ci/check_git_dep_pins.py
run static "tempdir-hygiene" python3 scripts/ci/check_tempdir_hygiene.py
run static "dependency-sources self-test" python3 scripts/ci/check_dependency_sources.py --self-test
run static "host failure classifier self-test" python3 scripts/ci/_environment_failure.py --self-test
run static "TLC verdict store self-test" python3 scripts/ci/tlc_verdicts.py --self-test
run static "main verdict store self-test" python3 scripts/ci/main_verdicts.py --self-test
run static "trust-roots self-test" python3 scripts/ci/check_trust_roots.py --self-test
run static "trust-root compatibility" python3 scripts/ci/check_trust_roots.py
run static "cold dependency fetch self-test" python3 scripts/ci/check_dependency_fetch.py --self-test
run static "receive hook integration" python3 scripts/ci/install_receive_hooks.py --self-test
run static "authority-arithmetic self-test" python3 scripts/ci/check_authority_arithmetic.py --self-test
run static "crate-boundaries" python3 scripts/ci/check_crate_boundaries.py
run static "docker-volumes self-test" python3 -m unittest scripts/ci/test_check_docker_volumes.py
run static "docker-volumes" python3 scripts/ci/check_docker_volumes.py
run static "hook-glob generator self-test" python3 scripts/ci/generate_hooks.py --self-test
run static "hook-glob generation" python3 scripts/ci/generate_hooks.py --check
run static "test-orchestration self-test" python3 scripts/ci/check_test_orchestration.py --self-test
run static "test-orchestration" python3 scripts/ci/check_test_orchestration.py
run static "quality stage aggregator self-test" python3 scripts/ci/aggregate_quality_stages.py --self-test
run static "TLA+ shard planner self-test" python3 scripts/ci/tla_shards.py --self-test
run static "CI stage summary self-test" python3 scripts/ci/ci_stage_summary.py --self-test
run static "local fast-build env helper self-test" scripts/dev/fast-build-env.sh --self-test
run static "affected Rust plan self-test" python3 scripts/ci/rust_test_plan.py --self-test
run static "affected service plan self-test" python3 scripts/ci/service_test_plan.py --self-test
run static "CI performance report self-test" python3 scripts/ci/ci_performance.py --self-test
run static "CI performance artifact policy" python3 scripts/ci/ci_performance.py workflow
run static "required Rust run (nextest JUnit) self-test" python3 scripts/ci/nextest_execution.py --self-test
run static "ordinary Rust benchmark evidence self-test" python3 scripts/ci/benchmark_rust_build.py --self-test
run static "SDK consumer admission self-test" python3 scripts/ci/check_sdk_consumer.py --self-test
run static "sdk-toolset-smoke self-test" scripts/ci/check-sdk-toolset-smoke.sh --self-test
run static "runner infra & health tests" python3 -m unittest infra/github-runners/test_runner_infra.py
run static "parallel static check tests" python3 scripts/ci/test_parallel_checks.py
run static "combined coverage gate tests" python3 scripts/ci/test_combined_coverage.py
run static "unit-test CLI decision table" python3 scripts/ci/test_strict_unittest.py
run static "formal-product-ledger" python3 scripts/ci/check_feature_coverage.py --require-complete
run static "managed-wire-naming self-test" python3 scripts/ci/check_managed_wire_naming.py --self-test
run static "managed-wire-naming" python3 scripts/ci/check_managed_wire_naming.py
# A checker that accepts an argument it does not implement runs something other
# than what this file asked for, and still exits zero — which is how the
# degrading-defaults self-test below was invoked as `--selftest` for years while
# that script's flag was `--self-test`, so it never once ran. The rule is over
# the whole set of gate entry points, so a checker added tomorrow inherits it.
run static "gate-argument hygiene self-test" python3 scripts/ci/check_gate_arguments.py --self-test
# An executable no lane runs reads as coverage and is cited as evidence while
# never executing. Every one is selected by a lane or registered with a reason.
run static "lane-reachability self-test" python3 scripts/ci/check_lane_reachability.py --self-test
run static "lane reachability" python3 scripts/ci/check_lane_reachability.py
run static "gate-argument hygiene" python3 scripts/ci/check_gate_arguments.py
run static "guard navigation self-test" python3 scripts/ci/guards.py --self-test
run static "gate path references self-test" python3 scripts/ci/check_gate_path_references.py --self-test
run static "gate path references" python3 scripts/ci/check_gate_path_references.py
run static "test inventory self-test" python3 scripts/ci/check_test_inventory.py --self-test
run static "test inventory" python3 scripts/ci/check_test_inventory.py
run static "hook input closure self-test" python3 scripts/ci/_input_closure.py --self-test
run static "hook input closure" python3 scripts/ci/_input_closure.py
run static "lefthook serial pre-commit self-test" python3 scripts/ci/lefthook_serial.py --self-test
run static "merge queue (land.py) self-test" python3 scripts/ci/land.py --self-test
run static "dependency-gates self-test" python3 scripts/ci/check_dependency_gates.py --self-test
run static "dependency-gates" python3 scripts/ci/check_dependency_gates.py
run static "degrading-defaults self-test" python3 scripts/ci/check_degrading_defaults.py --self-test
run static "degrading-defaults" python3 scripts/ci/check_degrading_defaults.py
run static "fabricated-facts self-test" python3 scripts/ci/check_fabricated_facts.py --self-test
run static "fabricated-facts" python3 scripts/ci/check_fabricated_facts.py
run static "proof-input-derivation self-test" python3 scripts/ci/check_proof_input_derivation.py --self-test
run static "contract-shape self-test" python3 scripts/ci/check_contract_shape.py --self-test
run static "contract-shape" python3 scripts/ci/check_contract_shape.py
run static "coverage checker tests" python3 scripts/ci/test_changed_e2e_line_coverage.py
run static "LCOV export tests" python3 scripts/ci/test_export_homogeneous_lcov.py
run static "per-crate coverage tests" python3 scripts/ci/test_coverage_summary.py
run static "provider-environment self-test" scripts/ci/_provider_environment.sh --self-test
# The runner below imports e2e/node_modules. Report an uninstalled root as an
# uninstalled root: its absence otherwise surfaces as ERR_MODULE_NOT_FOUND,
# which reads as a broken import in this repository.
run static "node dependencies" python3 scripts/ci/check_node_dependencies.py
run static "e2e runner unit" npm --prefix e2e run test:runner
run static "command deadline tests" python3 scripts/ci/test_deadline.py
run static "full-gate host admission tests" python3 scripts/ci/test_full_gate_admission.py
run static "hook feedback process tests" python3 scripts/ci/test_hook_feedback.py
run static "native service runner self-test" python3 scripts/ci/test_native_services.py
run static "native physical recovery decision tables" python3 scripts/ci/test_native_recovery.py
run static "native PostgreSQL storage selection" python3 scripts/ci/test_postgres_storage.py
run static "native PostgreSQL resource selection" python3 scripts/ci/test_postgres_resources.py
run static "native service evidence first-cause tests" python3 scripts/ci/test_native_recording.py
run static "native served PostgreSQL runner laws" python3 scripts/ci/test_native_postgres_e2e.py
run static "Test layer source matrix" python3 scripts/ci/check_test_layers.py --self-test
run static "postgres harness self-test" scripts/ci/pg_tests.sh --self-test
run static "k3d harness self-test" e2e/k3d/harness.sh --self-test
run static "distributed role rollout self-test" e2e/k3d/distributed_control_e2e.sh --self-test
run static "NATS wake runner self-test" e2e/k3d/nats_wake_e2e.sh --self-test
run static "k3d-product-image-contract" python3 deploy/k3d/test_image_contract.py
# The product backend topology contract renders and asserts the shipped overlay
# without a cluster. It sat executable and unrun; a topology assertion nothing
# executes is indistinguishable from one that passes.
run static "k3d product topology contract" e2e/k3d/product_backend_contract_test.sh
run static "standard local storage deployment contract" python3 deploy/storage/local-pv/test_contract.py
run static "secrets self-test" python3 scripts/ci/check_secrets.py --self-test
run static "secrets" python3 scripts/ci/check_secrets.py
run static "file-limits self-test" python3 scripts/ci/check_file_limits.py --self-test
run static "file-limits" python3 scripts/ci/check_file_limits.py
run static "test-wait self-test" python3 scripts/ci/check_test_waits.py --self-test
run static "test waits name a durable fact" python3 scripts/ci/check_test_waits.py
run static "scan-scope self-test" python3 scripts/ci/check_scan_scope.py --self-test
run static "a guard's scope is derived, not hand-written" python3 scripts/ci/check_scan_scope.py
run static "commit-message self-test" python3 scripts/ci/check_commit_message.py --self-test
run static "commit wrapper self-test" scripts/ci/commit.sh --self-test
run static "release-package self-test" python3 scripts/release/package.py --self-test
run static "product release checker self-test" python3 scripts/ci/check_product_release.py --self-test
run static "product release contract" python3 scripts/ci/check_product_release.py
# Plan v5 S3: the principle table is printed by a command, never hand-counted.
# The report is informational; only the tool's own decision table can fail.
run static "principle status self-test" python3 scripts/ci/principle_status.py --self-test
run static "principle status (informational)" python3 scripts/ci/principle_status.py --guards
run static "observation-collapse self-test" python3 scripts/ci/check_observation_collapse.py --self-test
run static "observation-collapse" python3 scripts/ci/check_observation_collapse.py
# Three bounded groups retain every original decision row. Windows runs real
# private Git/process fixtures here; one nine-fixture batch exceeded 600 seconds.
run static "reliability checker preflight self-test" python3 scripts/ci/check_reliability.py --self-test preflight
run static "reliability output directories self-test" python3 scripts/ci/check_reliability.py --self-test directories
run static "reliability tool failures self-test" python3 scripts/ci/check_reliability.py --self-test faults
run static "reliability evidence contract" python3 scripts/ci/check_reliability.py
run static "Cargo target isolation self-test" scripts/ci/_cargo_target.sh --self-test
run static "public API gate tests" python3 scripts/ci/test_public_api.py
run static "Rust gate control-flow self-test" scripts/ci/check-rust.sh --self-test
run static "Rust changed coverage runner self-test" scripts/ci/rust-changed-coverage.sh --self-test
# The bootstrap owns the qualified Kani package. Its publication rules run
# here as well as in the formal group, because a machine that cannot run the
# formal group is exactly the one those rules exist to keep working.
run static "Kani bootstrap publication rules" python3 scripts/ci/test_bootstrap_kani.py
# The tool manifest is the one declaration of what every group needs from this
# machine. Its self-test proves each row still locates by the method it states,
# so a missing tool is reported as a missing tool and never as a proof failure,
# a broken import, or a container pull error.
run static "gate tool manifest self-test" python3 scripts/ci/gate_tools.py --self-test
# Disk is a prerequisite like any other, and it filled twice in one session. The
# reclaimer decides what is derived build output and what is a checkout; that
# decision is what must stay proved, because it runs with --apply.
run static "build-space reclamation self-test" python3 scripts/ci/reclaim_build_space.py --self-test
# The full gate takes hours, so it is rarely run end to end; main once carried
# four unrelated defects behind a gate that had never completed, each hiding the
# next. This reports how far main has walked from the last recorded green full
# gate. It warns here and fails only under --require-fresh, so an ordinary run is
# never blocked by somebody else's schedule; docs/adr/0080 owns the policy.
run static "full-gate freshness self-test" python3 scripts/ci/check_gate_freshness.py --self-test
run static "full-gate freshness" python3 scripts/ci/check_gate_freshness.py
run static "prerequisite doctor self-test" scripts/ci/doctor.sh --self-test
run static "sandbox image build deadline self-test" deploy/images/sandbox/build.sh --self-test
run static "sandbox image provenance self-test" python3 scripts/release/awaken_sandbox_image_provenance.py self-test
run static "sandbox image release checker self-test" python3 scripts/ci/check_sandbox_image_release.py --self-test
run static "sandbox image release contract" python3 scripts/ci/check_sandbox_image_release.py
run docs "documentation" scripts/ci/check-docs.sh
# The single-crate runner derives features and companion builds from the same
# profile and Cargo resolve the full gate uses; its dry-run rows need cargo.
run rust "crate test runner self-test" scripts/ci/test.sh --self-test
run rust "rust" scripts/ci/check-rust.sh --full
run rust "rust-changed-coverage" scripts/ci/rust-changed-coverage.sh --full
run rust "dependency-advisories" cargo deny --log-level error check advisories
run rust "dependency-licenses" cargo deny --log-level error check licenses
run rust "dependency-policy" cargo deny --exclude-dev --log-level error check -D unused-wrapper bans sources
run api "public-api" scripts/ci/check_public_api.sh --require-tools
run api "sdk-semver" python3 scripts/ci/check_sdk_semver.py
# Generated wire artifacts (JSON Schema, OpenAPI, TS types, the Managed SDK
# oracle) are derived from Rust DTOs and the pinned official SDK. They drift
# silently unless a gate regenerates and compares them.
run contracts "generated-contracts" scripts/contract/generate-contracts.sh --check
run contracts "managed-sdk-oracle" pnpm --filter @awaken/managed-sdk-oracle check
run contracts "sdk-toolset-smoke" scripts/ci/check-sdk-toolset-smoke.sh
# A harness can be green and constrain nothing. This walks every #[kani::proof]
# in the tree and refuses a proof-only fork inside a production entrypoint, a
# harness that restates its callee's body, and a free symbol standing in for a
# fact production computes -- against the justified registry and the debts
# tagged on harnesses, which may not outnumber those at the merge-base.
case "$formal_scope" in
  kani|kani-1|kani-2|tla-2) ;;
  *)
run formal "proof-input-derivation" python3 scripts/ci/check_proof_input_derivation.py --require-complete --debt-ratchet
    ;;
esac
# The Kani tier is the caller's: a pull request runs the pr tier, narrowed to
# the packages its changes can alter (AWAKEN_FORMAL_TIER=pr with
# AWAKEN_FORMAL_AFFECTED_BASE=<merge-base>); a push, a release and the
# scheduled run keep the full tier, the only receipt a release accepts.
formal_tier=()
case "${AWAKEN_FORMAL_TIER:-full}" in
  full) formal_tier=(--tier full) ;;
  pr)
    formal_tier=(--tier pr)
    if [ -n "${AWAKEN_FORMAL_AFFECTED_BASE:-}" ]; then
      formal_tier+=(--affected "$AWAKEN_FORMAL_AFFECTED_BASE")
    fi
    ;;
  *) echo "AWAKEN_FORMAL_TIER must be full or pr, got ${AWAKEN_FORMAL_TIER}" >&2; exit 2 ;;
esac
formal_scope_args=()
formal_check_label="formal"
if [ "$formal_scope" != all ]; then
  formal_scope_args=(--scope "$formal_scope")
  formal_check_label="formal-$formal_scope"
fi
run formal "$formal_check_label" scripts/ci/check_formal.sh --require-tools "${formal_tier[@]}" "${formal_scope_args[@]}"
# The service groups follow the formal tier's rule: a caller that knows its
# merge-base narrows them to the suites its change can reach (the env var below);
# --full-gate, a release and the scheduled run always run every suite.
service_affected=()
if [ -n "${AWAKEN_SERVICE_AFFECTED_BASE:-}" ] && [ "$full_gate" -eq 0 ]; then
  service_affected=(--affected "$AWAKEN_SERVICE_AFFECTED_BASE")
fi
run reliability "reliability" scripts/ci/check-reliability.sh --require-tools "${service_affected[@]}"
# Release completeness is strict: unavailable infrastructure is a failed gate,
# never a successful skip. Developer-specific partial suites remain runnable by
# invoking their scripts without the required flags.
run postgres "postgres" scripts/ci/pg_tests.sh --require-docker "${service_affected[@]}"
run kubernetes "kubernetes-container" scripts/e2e/k8s_container_e2e.sh
run k3d "distributed-k3d" env AWAKEN_K3D_REQUIRED=1 e2e/k3d/distributed_control_e2e.sh
run k3d "generic preallocated local PVCs" e2e/k3d/local_storage_e2e.sh
run k3d "nats-wake-k3d" env AWAKEN_K3D_REQUIRED=1 e2e/k3d/nats_wake_e2e.sh 12
run frontend "frontend" scripts/ci/check-frontend.sh --full
if group_selected frontend; then
  run_frontend_browsers
fi
run e2e "deterministic-e2e" scripts/ci/e2e-coverage.sh
run e2e "pinned-managed-sdk" npm --prefix e2e run test:sdk-pinned-runtime
run e2e "release-images-dry-run" scripts/release/verify_release_images_local.sh
run sandbox "sandbox-capabilities" scripts/e2e/sandbox_capability_suite.sh --require-substrates

parallel_checks_drain

if [ "${#failed[@]}" -ne 0 ]; then
  {
    echo ""
    echo "❌ ${#failed[@]} check(s) failed:"
    for i in "${!failed[@]}"; do
      echo "   • ${failed[$i]}"
      echo "       reproduce: ${repro[$i]}"
    done
  } >&2
  exit "$first_failure_status"
fi
echo "✅ repository check group '$requested_group' passed"
echo "   timings: $timing_file"
if [ "$full_gate" -eq 1 ]; then
  echo ""
  echo "full gate summary:"
  if command -v column >/dev/null 2>&1; then
    column -t -s "$(printf '\t')" "$timing_file"
  else
    cat "$timing_file"
  fi
  if [ -n "${AWAKEN_FULL_GATE_LOG:-}" ]; then
    echo "   log: $AWAKEN_FULL_GATE_LOG"
  fi
fi
# Reached only when every group above passed, so this is the one place a record
# can be written and the only run that is entitled to write one.
if [ -n "$stage_receipt" ]; then
  stage_groups_list=("${groups[@]}")
  if [ "$requested_group" != all ]; then
    stage_groups_list=("${selected_groups[@]}")
  fi
  mkdir -p "$(dirname "$stage_receipt")"
  python3 - "$stage_receipt" "$gate_candidate_revision" "$timing_file" "$formal_scope" "${stage_groups_list[@]}" <<'PYRECEIPT'
import json, pathlib, sys
receipt_path, revision, timing_file, formal_scope, *stage_groups = sys.argv[1:]
receipt = {
    "schema_version": 1,
    "revision": revision,
    "groups": stage_groups,
    "status": "passed",
    "timing_file": timing_file,
}
if formal_scope != "all":
    receipt["formal_scope"] = formal_scope
pathlib.Path(receipt_path).write_text(
    json.dumps(receipt, indent=2) + "\n",
    encoding="utf-8",
)
PYRECEIPT
fi
if [ "$record_full_gate" -eq 1 ]; then
  python3 scripts/ci/check_gate_freshness.py --record --gates "${groups[*]}" \
    --expected-commit "$gate_candidate_revision" || exit 1
fi
