#!/usr/bin/env python3
"""Keep the repository's test graph on one executable authority.

``e2e/package.json`` owns suite composition and its deterministic suite order;
``e2e/stage_change_coverage_e2e.ts`` owns functional obligations.  CI and
coverage scripts may invoke those authorities, but may not maintain their own
scenario lists, execute a scenario twice, or turn a failure into success.
"""

from __future__ import annotations

import json
import os
import re
import shlex
import sys
import tempfile
from collections.abc import Iterator
from pathlib import Path

import _crate_boundary_workspace
import generate_hooks
from _nextest_policy_fitness import (
    NEXTEST_CONFIG, test_deadline_errors, self_test as nextest_policy_self_test,
)
from test_trusted_host_portability import self_test as trusted_host_portability_self_test
from shared_conformance import (TEST_ATTRIBUTE, shared_conformance_errors,
                                self_test as shared_conformance_self_test)
from check_sdk_consumer import admission_errors as sdk_admission_errors
from _k8s_container_gate_fitness import (
    k8s_container_gate_errors,
    self_test as k8s_container_gate_self_test,
)

# The live graph reads Rust tests, E2E runners, workflow/gate commands and
# imported fitness policies. Keep their ownership on the same generated hook.
INPUT_GLOBS: tuple[str, ...] = (
    "crates/**", "e2e/**", "scripts/ci/**", "scripts/e2e/*.sh", ".github/workflows/*.yml",
    ".config/**", "lefthook.yml", "pnpm-lock.yaml",
)

ROOT = Path(__file__).resolve().parents[2]
PACKAGE = ROOT / "e2e/package.json"
STAGE_GRAPH = ROOT / "e2e/stage_change_coverage_e2e.ts"

REQUIRED_DETERMINISTIC_SUITES = (
    "test",
    "test:protocols",
    "test:management",
    "test:application-auth",
    "test:durable",
    "test:fs",
    "test:extended",
    "test:acp-tool-bridge",
    "test:environment-matrix",
    "test:composition",
    "test:coordinator-authority",
    "test:runtime-stages",
    "test:coverage-gaps",
    "test:delegation-restart",
    "test:compatibility",
)
DETERMINISTIC_RUNNER = (
    "../scripts/ci/_provider_environment.sh --exec node deterministic_runner.mjs"
)
PINNED_SDK_SCRIPT = "test:sdk-pinned-runtime"
PINNED_SDK_GATE = f'run e2e "pinned-managed-sdk" npm --prefix e2e run {PINNED_SDK_SCRIPT}'
RELEASE_IMAGES_DRY_RUN_GATE = 'run e2e "release-images-dry-run" scripts/release/verify_release_images_local.sh'
BROWSER_NATIVE_ARTIFACTS_GATE = 'run frontend "browser-native-artifacts" prepare_browser_backend "$browser_bundle"'
PINNED_SDK_STEPS = [
    "node conformance/sdk_latest_runtime_canary.mjs --pinned",
    "npm run test:sdk-python-runtime",
]
REQUIRED_STAGE_SCENARIOS = (
    ("managed_full_chain", "managed_full_chain_e2e.mjs"),
    ("managed_mcp_hot_swap", "managed_mcp_hot_swap_e2e.ts"),
    ("managed_mcp_recovery", "managed_mcp_recovery_e2e.ts"),
)
REQUIRED_STAGE_ENVIRONMENTS = (
    (
        "acp_projected_container",
        "acp_projected_container_e2e.mjs",
        "AWAKEN_E2E_REQUIRE_CONTAINER",
        "1",
    ),
)
REQUIRED_DETERMINISTIC_EDGES = (
    ("test:compatibility", "test:sdk-behavior-owners"),
)
SECONDARY_RUNNERS = (
    "scripts/ci/e2e-coverage.sh",
    "scripts/ci/combined-coverage.sh",
)
PARALLEL_COVERAGE_MARKER = re.compile(
    r"(?:\bcargo\s+llvm-cov\b|\bllvm-cov\s+show-env\b|\*_e2e)"
)
REQUIRED_RELEASE_COMMANDS = (
    "check_test_orchestration.py",
    "provider_environment.sh --self-test",
    "npm --prefix e2e run test:runner",
    "check_public_api.sh --require-tools",
    "scripts/contract/generate-contracts.sh --check",
    "pnpm --filter @awaken/managed-sdk-oracle check",
    "cargo deny --log-level error check advisories",
    "cargo deny --log-level error check licenses",
    "cargo deny --exclude-dev --log-level error check -D unused-wrapper bans sources",
    "check_formal.sh --require-tools",
    "check-reliability.sh --require-tools",
    "pg_tests.sh --require-docker",
    "scripts/e2e/k8s_container_e2e.sh",
    "AWAKEN_K3D_REQUIRED=1 e2e/k3d/distributed_control_e2e.sh",
    "AWAKEN_K3D_REQUIRED=1 e2e/k3d/nats_wake_e2e.sh 12",
    "e2e/k3d/nats_wake_e2e.sh --self-test",
    "e2e/k3d/distributed_control_e2e.sh --self-test",
    "scripts/ci/e2e-coverage.sh",
    'run frontend "browser-e2e" pnpm -C web test:e2e',
    'run frontend "browser-readonly-e2e" env SESSION_ENVIRONMENT_TIER=namespace pnpm -C web test:e2e session-inputs.spec.ts --project=chromium --grep \'a readonly File is prepared by the original Run before model inspection|a selected conversation snapshot is immutable and message attachments survive later detachment\'',
    "sandbox_capability_suite.sh --require-substrates",
)
REQUIRED_RELEASE_GROUPS = (
    "static",
    "docs",
    "rust",
    "api",
    "contracts",
    "formal",
    "reliability",
    "postgres",
    "kubernetes",
    "k3d",
    "frontend",
    "e2e",
    "sandbox",
)
STORE_CONFORMANCE = "crates/platform/committed-truth/awaken-store-conformance/src/lib.rs"
STORE_BACKEND_TESTS = (
    "crates/sdk/runtime/awaken-store-inmem/tests/conformance.rs",
    "crates/platform/committed-truth/awaken-store-fs/tests/conformance.rs",
    "crates/platform/committed-truth/awaken-store-sqlite/tests/checkpoint_reader.rs",
    "crates/platform/committed-truth/awaken-store-postgres/tests/postgres_live.rs",
)
INGRESS_CONFORMANCE = "crates/platform/dispatch/awaken-dispatch-store/tests/dispatch_conformance.rs"
# A test may wait, but it must say how long. The runner's deadline stops a
# stuck test from taking the suite with it; it cannot tell you what the test
# was waiting for, and it spends five minutes not telling you. The debt is
# cleared, so every occurrence is refused (no baseline).
# HTTP tests in the Managed protocol crate must name the status a body arrived
# with. Discarding it is how a route that had begun answering 404 went
# unnoticed: the test read the empty body and then waited for work the failed
# request never scheduled, and parked forever. `support::Call` makes that a
# type error -- it has no accessor that yields the body alone -- but nothing
# stops a new helper from returning the bare tuple again, so the status-tuple
# shape is refused outright (no baseline). Discarding a status needs a tuple
# helper to destructure, so refusing the tuple also refuses the discard.
MANAGED_HTTP_TESTS = "crates/platform/protocols/awaken-protocol-managed/tests"
HTTP_HELPER_RETURN = re.compile(r"->\s*\(StatusCode,\s*Value\)")
RUST_FN = re.compile(r"\bfn\s+(\w+)")
TUPLE_HELPER = re.compile(r"->\s*\((?:axum::http::)?StatusCode\s*,")
UNBOUNDED_WAIT = re.compile(r"\.(?:notified|recv|acquire|changed)\(\)\s*\.await")
BOUNDED_WAIT = re.compile(r"time::timeout|tokio::select!|select!|signaled\(")
REAL_SUBPROCESS_MARKER = re.compile(
    r"\bbwrap\b|\bCommand::new\b|\bspawn_agent\b|\btree_command\b"
)
DETERMINISTIC_CLOCK_MARKER = re.compile(
    r"start_paused\s*=\s*true|\badvance_ms\b|\bManualMonotonicSource\b|\bManualClock\b|\bFakeClock\b|\bMockClock\b"
)
SHORT_SUBPROCESS_TTL = re.compile(
    r"(?:\b(?:idle_ttl|lease_ttl|reap_ttl|ttl)\s*:|\brefresh_deadline_authorized\s*\()\s*"
    r"(?:(?:std|tokio)::time::)?Duration::from_(millis|micros|nanos)\(\s*(\d[\d_]*)\s*\)"
)
SHORT_TTL_ALLOW = re.compile(r"awaken-allow\(short-ttl\):[ \t]*\S")
IMPL_DROP = re.compile(r"\bimpl\b[^{;]*\bDrop\s+for\s+([A-Za-z0-9_<>:, ']+)\s*\{")
ASYNC_DROP_SPAWN = re.compile(r"\b(?:Handle::try_current|tokio::spawn)\b|\.\s*spawn\s*\(")
ASYNC_DROP_ALLOW = re.compile(r"awaken-allow\(async-drop\):[ \t]*\S")
QUALITY_WORKFLOW = ".github/workflows/quality.yml"
RELEASE_WORKFLOW = ".github/workflows/release.yml"
SDK_DRIFT_WORKFLOW = ".github/workflows/sdk-drift-canary.yml"
PR_FAST_WORKFLOW = ".github/workflows/pr-fast.yml"
WINDOWS_NATIVE_WORKFLOW = ".github/workflows/windows-native-services.yml"
# Uploads with `if: always()` + `if-no-files-found: error` that are
# intentionally unconditional because they run on GitHub-hosted runners with no
# preflight gates before their producer and have bare `if: always()` locked by
# their owning policy checks.
UNCONDITIONAL_ALWAYS_UPLOAD_EXCEPTIONS: dict[tuple[str, str, str], str] = {
    (
        QUALITY_WORKFLOW,
        "dependency_fetch",
        "Retain cold dependency evidence",
    ): (
        "GitHub-hosted cold fetch starts build observations immediately after "
        "checkout/setup-python with no self-hosted preflight, and "
        "check_dependency_fetch.py locks bare `if: always()`."
    ),
    (
        QUALITY_WORKFLOW,
        "quality_gate_aggregate",
        "Retain exact-SHA quality evidence",
    ): (
        "GitHub-hosted aggregate job gated by `needs:` on all 12 stages whose "
        "summary producer runs under `if: always()`; W10 locks bare `if: always()`."
    ),
    (
        QUALITY_WORKFLOW,
        "performance_summary",
        "Retain workflow performance observations",
    ): (
        "GitHub-hosted summary job whose immediate producer runs with "
        "`if: always()`; ci_performance.py locks bare `if: always()`."
    ),
}
# A workflow suite command either comes from check-all.sh or has a distinct
# documented owner here. Resolve upstream versions only in the drift workflow.
#
# Key: the exact command. Value: why the release manifest does not own it.
WORKFLOW_ONLY_COMMANDS: dict[str, str] = {
    "npm --prefix e2e run test:sdk-latest-canary": (
        "The npm drift check admits exact reviewed candidates and enforces the "
        "promotion policy. The branch quality gate verifies the locked SDK."
    ),
    "pnpm --filter @awaken/managed-sdk-oracle check:python:online": (
        "The online variant of the oracle check: it queries PyPI for a newer "
        "`anthropic` release. The branch quality gate runs the pinned Python "
        "oracle and its runtime proof."
    ),
}
# The command shapes a workflow can use to run a repository suite. Matched
# anywhere on the line, not anchored: these appear inside `run: |` blocks with
# redirections, `| tee` and line continuations after them, and an anchored
# pattern silently matched none of them.
WORKFLOW_SUITE_COMMAND = re.compile(
    r"(npm --prefix \S+ run \S+|pnpm --filter \S+ \S+|pnpm -C \S+ \S+|scripts/ci/[\w.-]+\.sh)"
)
K8S_CONTAINER_GATE = "scripts/e2e/k8s_container_e2e.sh"


def e2e_sources(root: Path, suffixes: set[str]) -> Iterator[Path]:
    """Only repository E2E sources; installed packages are never test owners."""
    for directory, children, files in os.walk(root / "e2e"):
        children[:] = [child for child in children if child != "node_modules"]
        for name in files:
            path = Path(directory) / name
            if path.suffix in suffixes:
                yield path


def e2e_files(root: Path) -> set[str]:
    return {
        path.relative_to(root / "e2e").as_posix()
        for path in e2e_sources(root, {".js", ".mjs", ".ts"})
        if "e2e" in path.stem
    }


def scenario_port_errors(sources: dict[str, str]) -> list[str]:
    """Reject callers that bypass the harness-owned non-ephemeral port block."""

    fixed_port = re.compile(
        r"(?:withScenarioServer\(\s*[^,\n]+,\s*[^,\n]+|"
        r"(?:withRealServer|withServer)\(\s*[^,\n]+)"
        r"\s*,\s*[0-9][0-9_]*\s*,",
    )
    return [
        f"{relative} passes a fixed port to the shared server harness; use E2E_PORT"
        for relative, text in sorted(sources.items())
        if fixed_port.search(text)
    ]


def coverage_runner_texts(root: Path) -> dict[str, str]:
    """Load the canonical runners plus any competing E2E-local coverage shell."""

    runners = {
        relative: (root / relative).read_text(encoding="utf-8")
        for relative in SECONDARY_RUNNERS
    }
    for path in e2e_sources(root, {".sh"}):
        text = path.read_text(encoding="utf-8")
        if PARALLEL_COVERAGE_MARKER.search(text):
            runners[path.relative_to(root).as_posix()] = text
    return runners


def orchestration_errors(
    scripts: dict[str, str],
    deterministic_suites: list[str],
    stage_text: str,
    files: set[str],
    runner_texts: dict[str, str],
) -> list[str]:
    errors: list[str] = []
    if scripts.get("test:deterministic") != DETERMINISTIC_RUNNER:
        errors.append(
            "test:deterministic does not enter the canonical provider environment "
            "sanitizer before deterministic_runner.mjs"
        )
    if len(deterministic_suites) != len(set(deterministic_suites)):
        errors.append("deterministic suite order contains duplicates")
    if re.split(r"\s*&&\s*", scripts.get(PINNED_SDK_SCRIPT, "")) != PINNED_SDK_STEPS:
        errors.append("pinned Managed SDK must execute the locked TypeScript and Python runtimes once")

    for suite in REQUIRED_DETERMINISTIC_SUITES:
        if suite not in deterministic_suites:
            errors.append(f"deterministic suite order does not invoke {suite}")
    for owner, child in REQUIRED_DETERMINISTIC_EDGES:
        commands = re.split(r"\s*&&\s*", scripts.get(owner, ""))
        if f"npm run {child}" not in commands:
            errors.append(f"{owner} does not invoke {child}")

    expanded: list[tuple[str, str]] = []

    def visit(name: str, stack: tuple[str, ...] = ()) -> None:
        if name in stack:
            errors.append("cyclic deterministic suite: " + " -> ".join((*stack, name)))
            return
        body = scripts.get(name)
        if body is None:
            errors.append(f"deterministic suite does not exist: {name}")
            return
        if name == "test" and scripts.get("pretest"):
            visit("pretest", (*stack, name))
        for command in re.split(r"\s*&&\s*", body):
            nested = re.fullmatch(r"npm run ([^ ]+)", command)
            if nested and nested.group(1) in scripts:
                visit(nested.group(1), (*stack, name))
            else:
                expanded.append((command, " > ".join((*stack, name))))

    for suite in deterministic_suites:
        visit(suite)

    by_command: dict[str, list[str]] = {}
    for command, owner in expanded:
        by_command.setdefault(command, []).append(owner)
    for command, owners in sorted(by_command.items()):
        if len(owners) > 1:
            errors.append(
                f"duplicate deterministic command `{command}` via " + ", ".join(owners)
            )

    scenario_text, _, obligation_text = stage_text.partition("const obligations")
    scenario_ids = re.findall(r"\bid:\s*'([^']+)'", scenario_text)
    scenario_files = re.findall(r"\bfile:\s*'e2e/([^']+)'", scenario_text)
    obligation_ids = re.findall(r"\bid:\s*'([^']+)'", obligation_text)
    obligation_scenarios = re.findall(r"\bscenario:\s*'([^']+)'", obligation_text)
    if len(scenario_ids) != len(set(scenario_ids)):
        errors.append("stage cause/effect graph contains duplicate scenario ids")
    missing_scenarios = sorted(set(obligation_scenarios) - set(scenario_ids))
    if missing_scenarios:
        errors.append(
            "stage obligations reference unknown scenarios: " + ", ".join(missing_scenarios)
        )
    duplicate_obligations = sorted(
        obligation_id
        for obligation_id in set(obligation_ids)
        if obligation_ids.count(obligation_id) > 1
    )
    if duplicate_obligations:
        errors.append(
            "stage cause/effect graph contains duplicate obligation ids: "
            + ", ".join(duplicate_obligations)
        )
    for relative in scenario_files:
        if relative not in files:
            errors.append(f"stage scenario file does not exist: {relative}")
    for scenario_id, relative in REQUIRED_STAGE_SCENARIOS:
        binding = re.compile(
            rf"\{{\s*id:\s*'{re.escape(scenario_id)}'\s*,\s*"
            rf"file:\s*'e2e/{re.escape(relative)}'"
        )
        if not binding.search(scenario_text):
            errors.append(
                f"stage scenario graph does not bind {scenario_id} to e2e/{relative}"
            )
    for scenario_id, relative, name, value in REQUIRED_STAGE_ENVIRONMENTS:
        binding = re.compile(
            rf"\{{\s*id:\s*'{re.escape(scenario_id)}'\s*,\s*"
            rf"file:\s*'e2e/{re.escape(relative)}'\s*,\s*"
            rf"environment:\s*\{{[^}}]*\b{re.escape(name)}:\s*'{re.escape(value)}'",
        )
        if not binding.search(scenario_text):
            errors.append(
                f"stage scenario {scenario_id} does not require {name}={value}"
            )

    direct_scenario_files: set[str] = set()
    for command, _ in expanded:
        direct_scenario_files.update(
            re.findall(r"(?:^|\s)(?:node|tsx)\s+([^\s]+_e2e\.(?:js|mjs|ts))", command)
        )
    stage_overlap = sorted(set(scenario_files) & direct_scenario_files)
    if stage_overlap:
        errors.append(
            "stage scenarios also execute in deterministic package suites: "
            + ", ".join(stage_overlap)
        )

    # The package scripts plus the executable stage cause/effect graph are the
    # complete classification source. A newly added E2E must be deterministic,
    # live/opt-in, or a stage scenario; an unclassified file is never silently
    # omitted from every gate.
    classified_text = "\n".join(scripts.values()) + "\n" + stage_text
    unclassified = sorted(
        relative
        for relative in files
        if relative not in classified_text and Path(relative).name not in classified_text
    )
    if unclassified:
        errors.append("unclassified E2E files: " + ", ".join(unclassified))

    for relative, text in runner_texts.items():
        if relative not in SECONDARY_RUNNERS:
            errors.append(
                f"{relative} is a parallel E2E coverage runner; "
                "use the canonical scripts/ci runners"
            )
            continue
        if "run test:deterministic" not in text:
            errors.append(f"{relative} does not delegate to test:deterministic")
        if (
            'IGNORE="$(python3 scripts/ci/check_changed_e2e_line_coverage.py --print-ignore-filename-regex)"'
            not in text
            or len(re.findall(r"^IGNORE=", text, re.MULTILINE)) != 1
        ):
            errors.append(f"{relative} does not consume the canonical coverage scope exactly once")
        if not re.search(
            r"^source scripts/ci/_provider_environment\.sh$", text, re.MULTILINE
        ) or not re.search(r"^awaken_unset_ambient_api_keys$", text, re.MULTILINE):
            errors.append(
                f"{relative} does not use the canonical provider environment sanitizer"
            )
        if re.search(r"\|\|\s*true", text):
            errors.append(f"{relative} suppresses command failure with `|| true`")
        if "*_e2e" in text:
            errors.append(f"{relative} maintains a parallel E2E filename loop")
    return errors


def release_gate_errors(check_all: str, public_api: str, check_rust: str) -> list[str]:
    errors = [
        f"check-all does not require: {command}"
        for command in REQUIRED_RELEASE_COMMANDS
        if command not in check_all
    ]
    if "npm --prefix e2e run test:deterministic" in check_all:
        errors.append("check-all duplicates deterministic E2E already owned by its coverage runner")
    if check_all.splitlines().count(PINNED_SDK_GATE) != 1:
        errors.append("check-all must run pinned Managed SDK runtime once in the E2E group")
    if check_all.splitlines().count(RELEASE_IMAGES_DRY_RUN_GATE) != 1:
        errors.append("check-all must run release-images-dry-run once in the E2E group")
    if check_all.count(BROWSER_NATIVE_ARTIFACTS_GATE) != 1:
        errors.append("check-all must prepare one native backend bundle before its browser runs")
    if any(command in check_all for command in WORKFLOW_ONLY_COMMANDS):
        errors.append("check-all must leave live SDK registry checks to the drift workflow")
    if re.search(r'^excluded="[^"\n]+"', public_api, re.MULTILINE):
        errors.append("public API gate still excludes workspace crates")
    if 'readonly PUBLIC_API_TOOL_VERSION="0.52.0"' not in public_api:
        errors.append("public API gate does not pin cargo-public-api 0.52.0")
    if 'readonly PUBLIC_API_NIGHTLY="nightly-2026-07-14"' not in public_api:
        errors.append("public API gate does not pin its dated nightly")
    if "cargo +nightly public-api" in public_api:
        errors.append("public API gate still uses a moving nightly")
    for group in REQUIRED_RELEASE_GROUPS:
        if not re.search(rf"^run {re.escape(group)} ", check_all, re.MULTILINE):
            errors.append(f"check-all has no executable {group} group")
    if "duration_seconds" not in check_all or "AWAKEN_TEST_TIMINGS_FILE" not in check_all:
        errors.append("check-all does not publish a configurable timing artifact")
    sdk_behavior = "npm --prefix e2e run test:sdk-behavior-owners"
    if sdk_behavior in check_all:
        errors.append(
            "check-all duplicates SDK behavior already owned by deterministic compatibility"
        )
    authority_arithmetic = "python3 scripts/ci/check_authority_arithmetic.py"
    if re.search(
        r'^run \S+ "[^"]+" python3 scripts/ci/check_authority_arithmetic\.py$',
        check_all,
        re.MULTILINE,
    ):
        errors.append(
            "check-all duplicates authority arithmetic already owned by check-rust"
        )
    if authority_arithmetic not in check_rust:
        errors.append("check-rust does not own the authority-arithmetic check")
    boundary = 'run static "crate-boundaries" python3 scripts/ci/check_crate_boundaries.py'
    if (check_all.count(boundary) != 1
            or check_all.count("python3 scripts/ci/check_crate_boundaries.py") != 1
            or "python3 scripts/ci/check_crate_boundaries.py" in check_rust):
        errors.append("crate boundaries must run once in static, not again in the Rust gate")
    return errors


def e2e_lock_owner_errors(pnpm_lock: str) -> list[str]:
    if re.search(r"^  e2e:$", pnpm_lock, re.MULTILINE):
        return ["E2E dependencies have a duplicate pnpm importer beside package-lock.json"]
    return []


def workflow_gate_errors(workflows: dict[str, str]) -> list[str]:
    """Require one exact-SHA workflow to execute the canonical full gate."""

    errors: list[str] = []
    quality = workflows.get(QUALITY_WORKFLOW, "")
    release = workflows.get(RELEASE_WORKFLOW, "")
    full_job = re.search(r"^  quality_gate_aggregate:\n(?:(?!^  \S).|\n)*", quality, re.MULTILINE)
    portability = re.search(r"^  trusted_host_portability:\n(?:(?!^  \S).|\n)*", quality, re.MULTILINE)
    stage_defs = (
        ("quality_core_static", "static,docs,api,contracts", None, "target/test-timings/stage-core-static.receipt.json", "runs-on: [self-hosted, linux, x64, awaken-full-gate, cap-base]"),
        ("quality_core_rust", "rust", None, "target/test-timings/stage-core-rust.receipt.json", "runs-on: [self-hosted, linux, x64, awaken-full-gate, cap-base]"),
        ("quality_core_reliability", "reliability", None, "target/test-timings/stage-core-reliability.receipt.json", "runs-on: [self-hosted, linux, x64, awaken-full-gate, cap-base]"),
        ("quality_formal_kani_1", "formal", "kani-1", "target/test-timings/stage-formal-kani-1.receipt.json", "runs-on: [self-hosted, linux, x64, awaken-full-gate, cap-formal]"),
        ("quality_formal_kani_2", "formal", "kani-2", "target/test-timings/stage-formal-kani-2.receipt.json", "runs-on: [self-hosted, linux, x64, awaken-full-gate, cap-formal]"),
        ("quality_formal_tla_1", "formal", "tla-1", "target/test-timings/stage-formal-tla-1.receipt.json", "runs-on: [self-hosted, linux, x64, awaken-full-gate, cap-formal]"),
        ("quality_formal_tla_2", "formal", "tla-2", "target/test-timings/stage-formal-tla-2.receipt.json", "runs-on: [self-hosted, linux, x64, awaken-full-gate, cap-formal]"),
        ("quality_cluster_pg", "postgres,kubernetes", None, "target/test-timings/stage-cluster-pg.receipt.json", "runs-on: [self-hosted, linux, x64, awaken-full-gate, cap-podman]"),
        ("quality_cluster_k3d", "k3d", None, "target/test-timings/stage-cluster-k3d.receipt.json", "runs-on: [self-hosted, linux, x64, awaken-full-gate, cap-cluster]"),
        ("quality_frontend", "frontend", None, "target/test-timings/stage-frontend.receipt.json", "runs-on: [self-hosted, linux, x64, awaken-full-gate, cap-base]"),
        ("quality_e2e", "e2e", None, "target/test-timings/stage-e2e.receipt.json", "runs-on: [self-hosted, linux, x64, awaken-full-gate, cap-podman]"),
        ("quality_sandbox", "sandbox", None, "target/test-timings/stage-sandbox.receipt.json", "runs-on: [self-hosted, linux, x64, awaken-full-gate, cap-podman]"),
    )
    stage_jobs: dict[str, str] = {}
    for stage_name, _, _, _, _ in stage_defs:
        matched = re.search(rf"^  {stage_name}:\n(?:(?!^  \S).|\n)*", quality, re.MULTILINE)
        if matched:
            stage_jobs[stage_name] = matched.group(0)
    if portability:
        portable_job = portability.group(0)
        pnpm_marker = "      - uses: pnpm/action-setup@"
        pnpm_at = portable_job.find(pnpm_marker)
        pnpm_end = portable_job.find("\n      - ", pnpm_at + 1) if pnpm_at >= 0 else -1
        pnpm_step = portable_job[pnpm_at:pnpm_end if pnpm_end >= 0 else None]
        if (portable_job.count(pnpm_marker) != 1
            or not (portable_job.find("      - uses: actions/setup-node@") < pnpm_at
                    < portable_job.find("run: npm ci --prefix e2e")
                    < portable_job.find("      - name: Verify TrustedHost"))
            or "version: 11.6.0" not in pnpm_step
            or re.search(r"^        if:", pnpm_step, re.MULTILINE)):
            errors.append("portability matrix must install one pinned pnpm before the CLI build on every runner")
        calls = re.findall(
            r"^        run: scripts/ci/check-trusted-host-portability\.sh.*$",
            portability.group(0), re.MULTILINE,
        )
        expected = "run: scripts/ci/check-trusted-host-portability.sh"
        if calls != ["        " + expected]:
            errors.append("portability matrix must invoke the canonical cross-platform contract once")
        step = re.search(
            r"^      - name: Verify TrustedHost filesystem and native Sandbox contracts\n"
            r"(?:(?!^      - ).|\n)*", portability.group(0), re.MULTILINE,
        )
        if (not step or expected not in step.group(0)
            or re.search(r"^        if:", step.group(0), re.MULTILINE)
            or re.search(r"^    if:", portability.group(0), re.MULTILINE)):
            errors.append("portability matrix may not conditionally skip its canonical gate")
        # Early preflight failure (e.g. low runner disk headroom) skips the
        # observation-producing steps; `if: always()` uploads with
        # `if-no-files-found: error` must guard on those producers having run.
        for step_name, required_guard in (
            ("Retain native Session validation evidence", "steps.session_observations.outcome != 'skipped'"),
            ("Retain native build and cache observations", "env.AWAKEN_BUILD_RUN_ID != ''"),
        ):
            upload_step = re.search(
                rf"^      - name: {re.escape(step_name)}\n(?:(?!^      - ).|\n)*",
                portable_job,
                re.MULTILINE,
            )
            if (
                not upload_step
                or "if-no-files-found: error" not in upload_step.group(0)
                or required_guard not in upload_step.group(0)
            ):
                errors.append(
                    f"portability upload step '{step_name}' must guard against skipped producers with: {required_guard}"
                )
    core_job = stage_jobs.get("quality_core_static", "")
    if "scripts/ci/check-trusted-host-portability.sh --linux-supervision" not in core_job:
        errors.append("quality_core_static must own the Linux TrustedHost supervision gate once")
    for trigger in ("workflow_call:", "pull_request:", "push:", "workflow_dispatch:"):
        if trigger not in quality:
            errors.append(f"quality workflow does not declare {trigger}")
    required_stage_markers = (
        "persist-credentials: false",
        'source_revision="$(git rev-parse "$GITHUB_SHA^{commit}")"',
        'test "$(git rev-parse HEAD)" = "$source_revision"',
        "pnpm install --frozen-lockfile",
        "npm ci --prefix e2e",
    )
    covered_groups: list[str] = []
    covered_formal_scopes: list[str] = []
    for stage_name, expected_groups_csv, expected_formal_scope, expected_receipt, expected_runs_on in stage_defs:
        body = stage_jobs.get(stage_name, "")
        if not body:
            errors.append(f"quality workflow is missing required stage job: {stage_name}")
            continue
        if re.search(r"^    if:", body, re.MULTILINE):
            errors.append(f"quality stage {stage_name} may not be conditionally skipped")
        if expected_runs_on not in body:
            errors.append(f"{stage_name} does not require: {expected_runs_on}")
        for marker in required_stage_markers:
            if marker not in body:
                errors.append(f"{stage_name} does not require: {marker}")
        scope_flag = f" --formal-scope {expected_formal_scope}" if expected_formal_scope else ""
        expected_cmd = (
            f"run: scripts/ci/check-all.sh --groups {expected_groups_csv}"
            f"{scope_flag} --stage-receipt {expected_receipt}"
        )
        if body.count(expected_cmd) != 1:
            errors.append(f"{stage_name} must run its exact canonical group set once: {expected_groups_csv}{scope_flag}")
        if expected_formal_scope:
            covered_formal_scopes.append(expected_formal_scope)
            expected_evidence = f"AWAKEN_FORMAL_RUN_EVIDENCE: target/test-timings/formal-run-{expected_formal_scope}.json"
            if expected_evidence not in body:
                errors.append(f"{stage_name} must bind scoped formal evidence: {expected_evidence}")
        else:
            covered_groups.extend(expected_groups_csv.split(","))
    if sorted(covered_formal_scopes) == ["kani-1", "kani-2", "tla-1", "tla-2"]:
        covered_groups.append("formal")
    else:
        errors.append("quality workflow must cover kani-1, kani-2, tla-1, and tla-2 formal scopes once")
    expected_canonical = [
        "static", "docs", "rust", "api", "contracts", "formal",
        "reliability", "postgres", "kubernetes", "k3d", "frontend", "e2e", "sandbox",
    ]
    if sorted(covered_groups) != sorted(expected_canonical) or len(covered_groups) != len(expected_canonical):
        errors.append("quality stage jobs must partition all canonical check-all.sh groups without gaps or duplicates")
    if not full_job:
        errors.append("quality workflow does not declare quality_gate_aggregate aggregator job")
    else:
        full_body = full_job.group(0)
        if re.search(r"^    if:", full_body, re.MULTILINE):
            errors.append("quality workflow may not conditionally skip quality_gate_aggregate aggregation")
        for marker in (
            "persist-credentials: false",
            'source_revision="$(git rev-parse "$GITHUB_SHA^{commit}")"',
            'test "$(git rev-parse HEAD)" = "$source_revision"',
            "python3 scripts/ci/aggregate_quality_stages.py",
            "--merged-timings target/test-timings/check-all.tsv",
            "--formal-evidence target/test-timings/formal-run.json",
            "--formal-scope-evidence target/test-timings/formal-run-kani-1.json",
            "--formal-scope-evidence target/test-timings/formal-run-kani-2.json",
            "--formal-scope-evidence target/test-timings/formal-run-tla-1.json",
            "--formal-scope-evidence target/test-timings/formal-run-tla-2.json",
            "--record-freshness",
        ):
            if marker not in full_body:
                errors.append(f"quality_gate_aggregate aggregator does not require: {marker}")
        for _, _, _, expected_receipt, _ in stage_defs:
            if f"--receipt {expected_receipt}" not in full_body:
                errors.append(f"quality_gate_aggregate aggregator does not verify stage receipt: {expected_receipt}")
    # Explicit SDK qualification is a dispatch-only supplement, not a second
    # full-gate manifest. Its caller supplies the one first Source baseline.
    choice = re.search(r"^      sdk_qualification:\n(?:(?!^      \S).|\n)*", quality, re.MULTILINE)
    for marker in ("type: choice", "default: none", "options: [none, package, artifact, semver]"):
        if not choice or marker not in choice.group(0):
            errors.append("SDK qualification must be explicit dispatch none/package/artifact/semver with default none")
    for label, option, command in (
        ("Qualify complete SDK package archives", "package",
         "python3 scripts/ci/check_sdk_consumer.py --qualify-package"),
        ("Qualify SDK archive consumer tasks", "artifact",
         "python3 scripts/ci/check_sdk_consumer.py --qualify-artifact"),
        ("Qualify complete SDK pre-release source SemVer", "semver",
         "python3 scripts/ci/check_sdk_consumer.py --qualify-semver --baseline-rev bc827fddd1560d2bc3edc6624118b17bcedf31aa"),
    ):
        step = re.search(r"^      - name: " + re.escape(label) + r"\n(?:(?!^      - ).|\n)*",
                         core_job, re.MULTILINE)
        condition = "if: github.event_name == 'workflow_dispatch' && inputs.sdk_qualification == '" + option + "'"
        if (not step or "        " + condition not in step.group(0).splitlines()
                or "        run: " + command not in step.group(0).splitlines()
                or quality.count("run: " + command + "\n") != 1):
            errors.append("SDK qualification must invoke its exact opted-in source-bound command once: " + option)
        elif (step.start() < core_job.find("- name: Bind evidence to the exact workflow SHA")
              or step.end() > core_job.find("- name: Run static and contract repository gate groups")):
            errors.append("SDK qualification must follow Source binding and precede the core gate")
    evidence_step = re.search(
        r"^      - name: Retain exact-SHA quality evidence\n"
        r"(?:(?!^      - ).|\n)*",
        full_job.group(0) if full_job else "",
        re.MULTILINE,
    )
    for marker in (
        "        if: always()",
        "        uses: actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02",
        "          name: quality-${{ github.sha }}-${{ github.run_id }}",
        "          overwrite: true",
        "            target/test-timings/",
        "            web/test-results/",
        "            scripts/ci/gate_record.json",
        "          if-no-files-found: error",
    ):
        if not evidence_step or marker not in [line.split(" #", 1)[0] for line in evidence_step.group(0).splitlines()]:
            errors.append(f"full quality evidence step does not require: {marker.strip()}")
    if quality.count("run: scripts/ci/check-all.sh") != len(stage_defs):
        errors.append("quality workflow must invoke scripts/ci/check-all.sh exactly once per canonical stage")
    if "check-rust.sh --full" in quality:
        errors.append("quality workflow contains a parallel Rust gate invocation")
    if "continue-on-error:" in quality:
        errors.append("quality workflow may not suppress a gate failure")

    local_quality_call = "uses: ./.github/workflows/quality.yml"
    if release.count(local_quality_call) != 1:
        errors.append("release workflow must reuse the canonical quality workflow exactly once")
    drift = workflows.get(SDK_DRIFT_WORKFLOW, "")
    drift_call = f"    uses: ./{SDK_DRIFT_WORKFLOW}"
    drift_job = re.search(r"^  sdk_drift:\n(?:(?!^  \S).|\n)*", quality, re.MULTILINE)
    release_quality = re.search(r"^  quality:\n(?:(?!^  \S).|\n)*", release, re.MULTILINE)
    if (
        quality.splitlines().count(drift_call) != 1
        or not drift_job
        or drift_job.group(0).strip().splitlines()
        != [
            "sdk_drift:",
            "    name: Preflight / SDK Drift Canary",
            "    if: inputs.require_sdk_drift == true",
            drift_call,
        ]
        or "  workflow_call:\n    inputs:\n      require_sdk_drift:\n"
        "        type: boolean\n        default: false\n" not in quality
        or not release_quality
        or "    with:\n      require_sdk_drift: false\n" not in release_quality.group(0)
        or not {"  schedule:", "  workflow_call:"}.issubset(drift.splitlines())
    ):
        errors.append("quality must reuse one optional SDK drift workflow while release tags stay non-blocking")
    evidence_download = re.search(
        r"^      - name: Download the exact quality invocation evidence\n(?:(?!^      - ).|\n)*",
        release, re.MULTILINE,
    )
    # Unpack the quality bundle inside gitignored target/quality-evidence so
    # scripts/ci/gate_record.json never dirties the clean release checkout
    # validated by formal_run_evidence.validate_record().
    if (not evidence_download or not re.search(r"^          path: target/quality-evidence$", evidence_download.group(0), re.MULTILINE)
        or "AWAKEN_FORMAL_RUN_EVIDENCE: target/quality-evidence/target/test-timings/formal-run.json" not in release):
        errors.append("quality evidence download must unpack under gitignored target/quality-evidence and point proof-run at it")
    if "check-all.sh" in release or "check-rust.sh --full" in release:
        errors.append("release workflow duplicates the canonical quality workflow")
    if "quality-${{ github.sha }}-${{ github.run_attempt }}" in quality or "quality-${{ github.sha }}-${{ github.run_attempt }}" in release:
        errors.append("cross-job quality artifacts must bind to github.run_id (not github.run_attempt) so rerun --failed never 404s")
    if release.count("npm ci --prefix e2e") != 1 or "pnpm -C e2e install" in release:
        errors.append("release workflow must use the canonical E2E npm lock exactly once")

    gate_owners = sorted(
        relative
        for relative, workflow in workflows.items()
        if "scripts/ci/check-all.sh" in workflow
    )
    if gate_owners != [QUALITY_WORKFLOW]:
        errors.append(
            "canonical full gate must have exactly one workflow owner: "
            + ", ".join(gate_owners)
        )
    # Advisory PR fast feedback must stay strictly GitHub-hosted, read-only,
    # and never claim self-hosted runners or write-capable cache credentials.
    pr_fast = workflows.get(PR_FAST_WORKFLOW, "")
    if pr_fast:
        for forbidden, label in (
            ("self-hosted", "self-hosted runners"),
            ("local-runners", "local-runners environment"),
            ("AWAKEN_SCCACHE_OSS_ACCESS_KEY_ID", "write-capable OSS credentials"),
            ("AWAKEN_SCCACHE_OSS_SECRET_ACCESS_KEY", "write-capable OSS credentials"),
        ):
            if forbidden in pr_fast:
                errors.append(f"{PR_FAST_WORKFLOW}: advisory PR feedback may not use {label}")
        if "permissions:\n  contents: read\n" not in pr_fast:
            errors.append(f"{PR_FAST_WORKFLOW}: must restrict permissions to contents: read")
        if "persist-credentials: false" not in pr_fast:
            errors.append(f"{PR_FAST_WORKFLOW}: must disable checkout credential persistence")
    # rust-cache's post-save cleanup owns its cache, but a persistent runner
    # already owns Cargo's binaries, registry and credentials. Every invocation
    # must be fenced to GitHub-hosted runners, including mixed runner matrices.
    for path, workflow in workflows.items():
        for step in re.split(r"(?m)(?=^      - |^  \S)", workflow):
            if re.search(r"(?m)^ *(?:- )?uses: Swatinem/rust-cache@", step):
                if "        if: runner.environment == 'github-hosted'" not in step.splitlines():
                    errors.append(f"{path}: Rust cache must run only on GitHub-hosted runners")
    errors += workflow_only_registry_errors(workflows)
    errors += workflow_action_pin_errors(workflows)
    errors += workflow_always_upload_guard_errors(workflows)
    return errors


def workflow_always_upload_guard_errors(workflows: dict[str, str]) -> list[str]:
    """Require producer guards on `always()` + `if-no-files-found: error` uploads.

    When an early step fails (e.g. runner disk headroom, tool doctor, or lock
    install) before an artifact producer runs, an unguarded `if: always()`
    upload with `if-no-files-found: error` raises a secondary missing-files
    failure that masks the root cause. Every such upload across all workflows
    must either guard on a preceding producer step/env (`steps.<id>.outcome !=
    'skipped'`, `steps.<id>.conclusion != 'skipped'`, `steps.<id>.outputs.* !=
    ''`, `env.<VAR> != ''`, or `hashFiles(...) != ''`) or be registered in
    `UNCONDITIONAL_ALWAYS_UPLOAD_EXCEPTIONS`.
    """

    errors: list[str] = []
    step_split = re.compile(
        r"(?m)(?=^      - (?:name|id|if|uses|run|shell|with|env|continue-on-error|timeout-minutes|working-directory):)"
    )
    upload_uses_re = re.compile(r"(?m)^(?:      - |        )uses:\s*actions/upload-artifact@")
    step_name_re = re.compile(r"(?m)^(?:      - |        )name:\s*(.+?)\s*(?:#.*)?$")
    step_id_re = re.compile(r"(?m)^(?:      - |        )id:\s*([A-Za-z0-9_-]+)\s*(?:#.*)?$")
    step_if_re = re.compile(r"(?m)^(?:      - |        )if:\s*(.+?)\s*(?:#.*)?$")
    no_files_error_re = re.compile(r"(?m)^          if-no-files-found:\s*error\s*(?:#.*)?$")
    step_guard_re = re.compile(
        r"\bsteps\.([A-Za-z0-9_-]+)\.(?:outcome|conclusion)\s*!=\s*['\"]skipped['\"]"
        r"|\bsteps\.([A-Za-z0-9_-]+)\.outputs\.[A-Za-z0-9_-]+\s*!=\s*['\"]['\"]"
    )
    env_guard_re = re.compile(r"\benv\.([A-Z][A-Z0-9_]*)\s*!=\s*['\"]['\"]")
    hashfiles_guard_re = re.compile(r"\bhashFiles\s*\([^)]+\)\s*!=\s*['\"]['\"]")
    github_env_assign_re = re.compile(r"\b([A-Z][A-Z0-9_]*)=")

    for relative, workflow in sorted(workflows.items()):
        jobs_match = re.search(r"(?m)^jobs:\n", workflow)
        if not jobs_match:
            continue
        jobs_text = workflow[jobs_match.end():]
        for job_match in re.finditer(
            r"(?ms)^  ([A-Za-z0-9_-]+):\n(.*?)(?=^  [A-Za-z0-9_-]+:|\Z)",
            jobs_text,
        ):
            job_name, job_body = job_match.group(1), job_match.group(2)
            steps_match = re.search(r"(?m)^    steps:\n", job_body)
            if not steps_match:
                continue
            steps_text = job_body[steps_match.end():]
            seen_step_ids: set[str] = set()
            seen_env_producers: set[str] = set()
            for step_block in step_split.split(steps_text):
                if not step_block.startswith("      - "):
                    continue
                if upload_uses_re.search(step_block) and no_files_error_re.search(step_block):
                    if_match = step_if_re.search(step_block)
                    if if_match and re.search(r"\balways\s*\(\s*\)", if_match.group(1)):
                        name_match = step_name_re.search(step_block)
                        step_name = name_match.group(1) if name_match else "<unnamed>"
                        if (relative, job_name, step_name) not in UNCONDITIONAL_ALWAYS_UPLOAD_EXCEPTIONS:
                            if_expr = if_match.group(1)
                            referenced_ids = [
                                first or second
                                for first, second in step_guard_re.findall(if_expr)
                            ]
                            referenced_envs = env_guard_re.findall(if_expr)
                            has_hashfiles = bool(hashfiles_guard_re.search(if_expr))
                            if not referenced_ids and not referenced_envs and not has_hashfiles:
                                errors.append(
                                    f"{relative}: job `{job_name}` upload step `{step_name}` "
                                    "uses `always()` with `if-no-files-found: error` without "
                                    "guarding on a preceding producer (`steps.<id>.outcome != 'skipped'` "
                                    "or `env.<VAR> != ''`)"
                                )
                            else:
                                for step_id in referenced_ids:
                                    if step_id not in seen_step_ids:
                                        errors.append(
                                            f"{relative}: job `{job_name}` upload step `{step_name}` "
                                            f"guards on `steps.{step_id}`, which is not declared by any preceding step"
                                        )
                                for env_var in referenced_envs:
                                    if env_var not in seen_env_producers:
                                        errors.append(
                                            f"{relative}: job `{job_name}` upload step `{step_name}` "
                                            f"guards on `env.{env_var}`, which is not populated by any preceding step"
                                        )
                id_match = step_id_re.search(step_block)
                if id_match:
                    seen_step_ids.add(id_match.group(1))
                if "ci_performance.py begin" in step_block and "--github" in step_block:
                    seen_env_producers.update(("AWAKEN_BUILD_RUN_ID", "AWAKEN_BUILD_RUN_DIRECTORY"))
                if "GITHUB_ENV" in step_block:
                    seen_env_producers.update(github_env_assign_re.findall(step_block))
    return errors


def rust_async_reliability_errors(rust_sources: dict[str, str]) -> list[str]:
    """Refuse silent `MissedTickBehavior::Burst` timers and `Lagged`-swallowing loops.

    1. Every production `tokio::time::interval` / `interval_at` must explicitly
       set `set_missed_tick_behavior(...)` so host pauses never trigger bursts.
    2. In files using `tokio::sync::broadcast`, `while let Ok(...) = rx.recv().await`
       silently treats `RecvError::Lagged(_)` as a clean stream end instead of
       resyncing or reporting lag.
    """
    errors: list[str] = []
    interval_re = re.compile(r"\btokio::time::interval(?:_at)?\s*\(")
    lag_swallow_re = re.compile(r"\bwhile\s+let\s+Ok\s*\([^)]*\)\s*=\s*[\w.]+\.recv\s*\(\s*\)\s*\.await\b")
    for path, text in sorted(rust_sources.items()):
        # Exclude inline #[cfg(test)] tails so production rules only govern runtime code.
        prod_text = text.split("#[cfg(test)]", 1)[0]
        lines = prod_text.splitlines()
        uses_broadcast = "broadcast::" in prod_text or "sync::broadcast" in prod_text
        for idx, line in enumerate(lines):
            stripped = line.strip()
            if stripped.startswith("//"):
                continue
            if interval_re.search(line):
                window = "\n".join(lines[idx : idx + 8])
                if "set_missed_tick_behavior" not in window:
                    errors.append(
                        f"{path}:{idx + 1}: tokio::time::interval must set explicit set_missed_tick_behavior(...)"
                    )
            if uses_broadcast and lag_swallow_re.search(line):
                errors.append(
                    f"{path}:{idx + 1}: broadcast recv loop must match RecvError::Lagged explicitly instead of `while let Ok(...)`"
                )
    return errors


def postgres_repeatable_read_errors(rust_sources: dict[str, str]) -> list[str]:
    """Forbid unannotated writable `REPEATABLE READ` transactions.

    Read-only `REPEATABLE READ` (`READ ONLY`) snapshots never raise SQLSTATE 40001.
    Writable `REPEATABLE READ` transactions that acquire `FOR UPDATE` or mutate
    rows MUST be wrapped in `awaken_sql_storage::retry_pg_transaction` (or an
    equivalent fresh-transaction 40001/40P01 retry loop) and document that owner
    immediately above the SQL statement with `awaken-allow(writable-repeatable-read):`.
    """
    errors: list[str] = []
    rr_re = re.compile(
        r"SET\s+TRANSACTION\s+ISOLATION\s+LEVEL\s+REPEATABLE\s+READ\b",
        re.IGNORECASE,
    )
    read_only_re = re.compile(r"REPEATABLE\s+READ\s*,?\s+READ\s+ONLY\b", re.IGNORECASE)
    for path, text in sorted(rust_sources.items()):
        prod_text = text.split("#[cfg(test)]", 1)[0]
        lines = prod_text.splitlines()
        for idx, line in enumerate(lines):
            stripped = line.strip()
            if stripped.startswith("//"):
                continue
            if rr_re.search(line) and not read_only_re.search(line):
                context = "\n".join(lines[max(0, idx - 3) : idx + 1])
                if "awaken-allow(writable-repeatable-read):" not in context:
                    errors.append(
                        f"{path}:{idx + 1}: writable REPEATABLE READ transaction must declare READ ONLY "
                        "or run inside a 40001/40P01 retry owner annotated with `awaken-allow(writable-repeatable-read):`"
                    )
    return errors


def container_daemon_isolation_errors(
    scripts: dict[str, str],
    deterministic_suites: list[str],
    stage_text: str,
    runner_text: str,
    e2e_file_texts: dict[str, str],
) -> list[str]:
    """Every deterministic container-daemon E2E must serialize before stage coverage.

    ``stage_change_coverage_e2e.ts`` enforces exact host-wide ``awaken.sandbox=1``
    container counts inside ``container_docker``/``container_podman`` behind its
    ``containerWaiters`` mutex. Any other deterministic leaf command that launches
    Docker/Podman sandboxes or inspects ``awaken.sandbox=1`` on the host daemon
    must match ``SERIAL_PREPASS_PATTERN`` in ``e2e/deterministic_runner.mjs`` so
    it cannot run concurrently with stage coverage.
    """

    errors: list[str] = []
    match = re.search(
        r"const\s+SERIAL_PREPASS_PATTERN\s*=\s*/(.+?)/[a-z]*;",
        runner_text,
    )
    if not match:
        return [
            "e2e/deterministic_runner.mjs is missing SERIAL_PREPASS_PATTERN for container-daemon isolation"
        ]
    try:
        serial_pattern = re.compile(match.group(1))
    except re.error as exc:
        return [f"e2e/deterministic_runner.mjs SERIAL_PREPASS_PATTERN is invalid: {exc}"]

    if "containerWaiters" not in stage_text:
        errors.append(
            "e2e/stage_change_coverage_e2e.ts lost its containerWaiters serialization mutex"
        )

    expanded: list[tuple[str, str]] = []

    def visit(name: str, stack: tuple[str, ...] = ()) -> None:
        if name in stack or name not in scripts:
            return
        if name == "test" and scripts.get("pretest"):
            visit("pretest", (*stack, name))
        for command in re.split(r"\s*&&\s*", scripts[name]):
            nested = re.fullmatch(r"npm run ([^ ]+)", command)
            if nested and nested.group(1) in scripts:
                visit(nested.group(1), (*stack, name))
            else:
                expanded.append((command, " > ".join((*stack, name))))

    for suite in deterministic_suites:
        visit(suite)

    container_env_re = re.compile(
        r"(?:^|\s)(?:SESSION_ENVIRONMENT_TIER|AWAKEN_E2E_CONTAINER_ENGINE)=[^\s]*(?:docker|podman)"
    )
    non_container_tier_default_re = re.compile(
        r"process\.env\.SESSION_ENVIRONMENT_TIER\s*\?\?\s*['\"](?:local|namespace)['\"]"
    )
    leaf_file_re = re.compile(r"([A-Za-z0-9_./-]+_e2e\.(?:m?js|ts))")
    for command, owner in expanded:
        if "stage_change_coverage_e2e.ts" in command:
            continue
        touches_sandbox_daemon = bool(container_env_re.search(command))
        if not touches_sandbox_daemon:
            for file_match in leaf_file_re.finditer(command):
                text = e2e_file_texts.get(file_match.group(1), "")
                if "awaken.sandbox=1" in text and not non_container_tier_default_re.search(text):
                    touches_sandbox_daemon = True
                    break
        if touches_sandbox_daemon and not serial_pattern.search(command):
            errors.append(
                f"container-daemon deterministic command `{command}` ({owner}) is not "
                "matched by SERIAL_PREPASS_PATTERN in e2e/deterministic_runner.mjs "
                "and could collide with stage_change_coverage_e2e.ts"
            )
    return errors


def workflow_action_pin_errors(workflows: dict[str, str]) -> list[str]:
    """Every third-party GitHub Action must be pinned to one consistent 40-hex SHA."""

    errors: list[str] = []
    pins: dict[str, dict[str, list[str]]] = {}
    action_use = re.compile(
        r"^\s*(?:-\s*)?uses:\s*([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)?)@([^\s#]+)"
    )
    hex_sha = re.compile(r"^[0-9a-f]{40}$")
    for relative, workflow in sorted(workflows.items()):
        for lineno, line in enumerate(workflow.splitlines(), 1):
            match = action_use.match(line)
            if not match:
                continue
            action, ref = match.group(1), match.group(2)
            if not hex_sha.match(ref):
                errors.append(
                    f"{relative}:{lineno}: action `{action}@{ref}` must be pinned to a 40-char commit SHA"
                )
                continue
            pins.setdefault(action, {}).setdefault(ref, []).append(f"{relative}:{lineno}")
    for action, shas in sorted(pins.items()):
        if len(shas) > 1:
            summary = "; ".join(
                f"{sha} ({', '.join(locs)})" for sha, locs in sorted(shas.items())
            )
            errors.append(
                f"inconsistent commit SHA pins for `{action}` across workflows: {summary}"
            )
    return errors


def workflow_command_copy_errors(workflows: dict[str, str], check_all: str) -> list[str]:
    """W2: a second workflow may not keep its own spelling of a gate command.

    Registry drift has its own workflow. Other suites use the same command
    as the pinned gate so their entry points continue to agree.
    """

    errors: list[str] = []
    for relative, workflow in sorted(workflows.items()):
        for command in WORKFLOW_SUITE_COMMAND.findall(workflow):
            if command in WORKFLOW_ONLY_COMMANDS:
                if relative != SDK_DRIFT_WORKFLOW:
                    errors.append(f"{relative}: live SDK check `{command}` belongs to {SDK_DRIFT_WORKFLOW}")
                continue
            if relative in (QUALITY_WORKFLOW, RELEASE_WORKFLOW):
                continue
            # Compared to end of line, not by substring: `test:sdk-latest` is a
            # prefix of `test:sdk-latest-canary`, and a rule that cannot tell
            # those apart is the rule that let the two lanes drift.
            if f"{command}\n" in check_all:
                continue
            if (
                relative == PR_FAST_WORKFLOW
                and f"{command} --full\n" in check_all
                and f"{command} --quick" in workflow
                and f"{command} --full" not in workflow
            ):
                continue
            errors.append(
                f"{relative}: runs `{command}`, which scripts/ci/check-all.sh does not run. A "
                "second workflow holding its own spelling of a suite command is a copy of "
                "release-gate logic that nothing keeps in step; use the manifest's exact "
                "command or register it in WORKFLOW_ONLY_COMMANDS with why it must differ"
            )
    return errors


def workflow_only_registry_errors(workflows: dict[str, str]) -> list[str]:
    """Each registered online command must execute once in the drift workflow."""

    commands = WORKFLOW_SUITE_COMMAND.findall(workflows.get(SDK_DRIFT_WORKFLOW, ""))
    return [
        f"{SDK_DRIFT_WORKFLOW} must invoke `{command}` once ({reason.split('.')[0]})"
        for command, reason in sorted(WORKFLOW_ONLY_COMMANDS.items())
        if commands.count(command) != 1
    ]




# The two commands `--push` exists to run: workspace clippy under
# `-D warnings` (dead code has turned main red after a green pre-commit) and
# the formal coverage ledger (a Kani harness the derived plan cannot select
# fails the formal group hours later; the ledger check derives the plan in
# seconds).
# Static scans the Rust gate owns: each must run exactly once, from the gate
# rather than from a hook of its own, and must not become a successful skip when
# Cargo is absent. The hook that delegates to the gate must also trigger on the
# checker's own source, or editing the checker never re-runs it.
GATE_OWNED_CHECKERS = (
    "check_dependency_sources.py",
    "check_feature_matrix.py",
)

# The two ledger checks `--push` adds on top of what `--full` compiles. These
# are push-only by design: they answer in seconds and their answers come hours
# later otherwise. Everything else `--push` runs is *derived* from `--full`
# below, never listed here.
PUSH_ONLY_COMMANDS = (
    "python3 scripts/ci/check_formal_coverage.py",
    "python3 scripts/ci/check_formal_surface.py --require-complete",
)
# A compile-or-lint command, as it appears in the gate, up to its first quoted
# argument (`"${locked[@]}"`), which is where the two lanes stop being textually
# identical.
GATE_CARGO_COMMAND = re.compile(r"^\s*(cargo (?:clippy|check) --workspace [^\n\"]*)", re.MULTILINE)
# The compile surface a lint must cover. Narrowing it is the defect: the gate
# once compiled 108 features with `cargo check` and linted one named feature
# with clippy, so `-D warnings` had never been applied to most of what compiled.
MAXIMAL_COMPILE_SURFACE = "--workspace --all-features --all-targets"


def push_gate_commands(gate: str) -> tuple[str, ...]:
    """What `--push` must run, derived from what `--full` runs.

    Two literal lists is how the lanes diverged: somebody widened the full
    gate's compile surface and nobody widened the push gate's, so a commit could
    leave a machine having satisfied a strictly weaker check than the one that
    would judge it. The push list is therefore not written down at all -- it is
    read off the `--full` arm, plus the two ledger checks push adds.
    """

    full = generate_hooks.gate_branch(gate, "--full")
    derived = [command.rstrip() for command in GATE_CARGO_COMMAND.findall(full)]
    return tuple(dict.fromkeys(derived)) + PUSH_ONLY_COMMANDS


def execution_framework_hook_errors(hooks: str) -> list[str]:
    """Keep impact planning and expensive runner fixtures independently triggered."""
    blocks=generate_hooks.command_blocks(hooks)
    framework=blocks.get("nextest-evidence", "")
    # The impact planner's own fixtures run through generate_hooks.py
    # --script-tests whenever its closure changes, not on every Rust edit.
    expected={"nextest-evidence":"python3 scripts/ci/benchmark_rust_build.py --self-test "
                  "&& python3 scripts/ci/nextest_execution.py --self-test"}
    errors=[]
    for name,command in expected.items():
        actual=re.findall(r"(?m)^      run: (.*)$",blocks.get(name,""))
        if actual!=[command] or sum(block.count(command) for block in blocks.values())!=1:
            errors.append("test framework must keep one canonical fixture owner: "+name)
    for block,paths in ((framework,("scripts/ci/nextest_execution.py", "scripts/ci/crate_test.py",
                            ".config/nextest.toml", ".config/rust-tests.toml")),):
        pattern=re.search(r'(?m)^      glob: "([^"\n]+)"$',block)
        if pattern is None or any(not generate_hooks.glob_matches(pattern.group(1),path) for path in paths):
            errors.append("test framework trigger omits a required input")
    pattern=re.search(r'(?m)^      glob: "([^"\n]+)"$',framework)
    if pattern and generate_hooks.glob_matches(pattern.group(1),"crates/example/src/lib.rs"):
        errors.append("ordinary Rust edits must keep the independent fixture fast path")
    return errors


def rust_hook_errors(hooks: str, gate: str) -> list[str]:
    """Rust hook composition delegates each scan to its existing gate.

    Pre-commit runs `--quick`; pre-push runs `--push`, which is `--quick` plus
    everything `--full` compiles or lints plus the two ledger checks. The gate
    must actually run those commands on its `--push` path: a hook that names a
    mode the script does not implement, or a mode that silently drops one of the
    commands, keeps the pre-commit latency and loses the reason the mode exists.

    The list is derived from the `--full` arm rather than restated, so widening
    the full gate's compile surface without widening the push gate's is a
    failure here instead of a divergence nobody notices.
    """
    hooks = generate_hooks.pre_commit_view(hooks)
    errors = []
    pre_commit = hooks.split("pre-commit:", 1)[-1].split("\npre-push:", 1)[0]
    owner = re.search(r"(?m)^    rust-quick:\n((?:      .*\n)+)", pre_commit)
    owner_text = owner.group(1) if owner else ""
    if owner_text.count("run: python3 scripts/ci/_native_shell.py scripts/ci/check-rust.sh --quick") != 1:
        errors.append("Rust pre-commit must delegate to the canonical gate once")
    orchestration = ("run: python3 scripts/ci/check_test_orchestration.py --self-test "
                     "&& python3 scripts/ci/check_test_orchestration.py")
    if [line.strip() for line in pre_commit.splitlines()].count(orchestration) != 1:
        errors.append("test orchestration must run both its fixtures and the live repository scan once")
    errors.extend(execution_framework_hook_errors(hooks))
    errors.extend(sdk_admission_errors(owner_text, gate))
    if hooks.count("run: python3 scripts/ci/check_crate_boundaries.py") != 1:
        errors.append("crate boundaries must have one universal pre-commit owner")
    # Pre-push running `--push` (never `--quick`) and the public API gate is
    # generate_hooks.hook_entry_errors' exact push-qualification list.
    push_branch = re.search(r"(?ms)^  --quick\|--push\)\n(.*?)^    ;;", gate)
    push_body = push_branch.group(1) if push_branch else ""
    if not push_branch or 'if [ "$mode" = "--push" ]' not in push_body:
        errors.append("check-rust.sh must implement --push as --quick plus push-only steps")
    derived = push_gate_commands(gate)
    if len(derived) == len(PUSH_ONLY_COMMANDS):
        errors.append(
            "check-rust.sh --full compiles or lints nothing this rule can derive; the push "
            "gate would then be derived from an empty set and assert nothing"
        )
    for command in derived:
        if command not in push_body:
            errors.append(
                f"check-rust.sh --push must run {command} — it is what --full runs, and a push "
                "gate weaker than the gate that judges the commit lets the difference reach main"
            )
    if "-D warnings" not in push_body:
        errors.append("check-rust.sh --push clippy must deny warnings")
    errors += lint_surface_errors(gate)
    cargo_gate = gate.find("if ! command -v cargo")
    for checker in GATE_OWNED_CHECKERS:
        command = f"python3 scripts/ci/{checker}"
        if command in pre_commit:
            errors.append(f"Rust pre-commit duplicates {checker}")
        if gate.count(command) != 1:
            errors.append(f"Rust gate must execute {checker} exactly once")
        trigger = re.search(r'(?m)^      glob: "([^"]+)"$', owner_text)
        if trigger and not generate_hooks.glob_matches(trigger.group(1), f"scripts/ci/{checker}"):
            errors.append(f"Rust hook does not cover changes to {checker}")
        if cargo_gate < 0 or gate.find(command) > cargo_gate:
            errors.append(f"Cargo absence must not suppress {checker}")
    return errors


def lint_surface_errors(gate: str) -> list[str]:
    """`-D warnings` must be applied to the maximal graph in every judging lane.

    The gate compiled 108 optional features with `cargo check` and linted a
    single named feature with clippy, so everything it proved *compiles* was
    never proved warning-free. The two commands were independent literals, which
    is why nobody noticed they had stopped agreeing.

    The rule is over the surface, not the command: a lane that lints at all must
    lint `--workspace --all-features --all-targets`. `--quick` may still compile
    a narrower graph for speed -- that surface is a strict subset of the maximal
    one, so it cannot hide anything the judging lanes will not see.
    """

    errors: list[str] = []
    for arm, must_lint in (("--quick|--push", True), ("--full", True)):
        body = generate_hooks.gate_branch(gate, arm)
        if not body:
            errors.append(f"check-rust.sh has no {arm} arm to check the lint surface of")
            continue
        linted = {
            command.split("cargo clippy ", 1)[1].strip()
            for command in GATE_CARGO_COMMAND.findall(body)
            if command.strip().startswith("cargo clippy")
        }
        if must_lint and not linted:
            errors.append(
                f"check-rust.sh {arm} compiles the workspace but runs no workspace clippy; "
                "a lane that judges a commit must lint what it compiles"
            )
            continue
        if MAXIMAL_COMPILE_SURFACE not in linted:
            errors.append(
                f"check-rust.sh {arm} lints {sorted(linted)} instead of "
                f"`{MAXIMAL_COMPILE_SURFACE}`; clippy must cover the same feature set "
                "cargo check covers, or the gate must state and enforce why a narrower set "
                "is correct"
            )
    return errors


def test_body(text: str, start: int) -> str:
    """The brace-balanced body of the test function declared at ``start``."""

    opening = text.find("{", start)
    if opening < 0:
        return ""
    end = _crate_boundary_workspace._balanced_end(text, opening, "{", "}")
    return text[opening:end]


def unbounded_wait_errors(sources: dict[str, str]) -> list[str]:
    """Refuse a test that waits on a signal without stating a deadline.

    Such a test does not fail when its producer stops running -- it parks and
    reports nothing. The runner kills it after its deadline, which bounds the
    damage but still leaves a failure that says "timed out" instead of naming
    what it waited for.
    """

    offenders: list[str] = []
    for relative, text in sorted(sources.items()):
        for match in TEST_ATTRIBUTE.finditer(text):
            # A paused-clock test cannot state a wall-clock deadline: its
            # runtime auto-advances virtual time whenever every task is idle,
            # so `tokio::time::timeout` there is not a bound but a trap that
            # always fires. The runner's real deadline is what bounds these.
            if "start_paused" in match.group(0):
                continue
            body = test_body(text, match.end())
            if UNBOUNDED_WAIT.search(body) and not BOUNDED_WAIT.search(body):
                offenders.append(f"{relative}::{match.group(1)}")
    if offenders:
        return [
            f"{len(offenders)} test(s) wait on a signal without a deadline, so a "
            "stuck producer reads as a runner timeout instead of naming what was "
            "awaited. Wrap the wait in tokio::time::timeout. First: "
            + ", ".join(offenders[:5])
        ]
    return []


def subprocess_short_ttl_errors(sources: dict[str, str]) -> list[str]:
    """Refuse real-subprocess tests with unannotated sub-second wall-clock TTL/deadlines.

    Spawning real subprocesses (`bwrap`, `Command::new`, `spawn_agent`,
    `tree_command`) alongside a short real wall-clock TTL or refresh deadline
    (`< 1000ms`) without a deterministic/manual clock races main assertions under
    loaded or instrumented (`llvm-cov`) CI runners. Either decouple with a
    deterministic clock / `>= 1s` budget or isolate the short-TTL case and
    justify it with `awaken-allow(short-ttl): <reason>`.
    """

    errors: list[str] = []
    for relative, text in sorted(sources.items()):
        if not SHORT_SUBPROCESS_TTL.search(text):
            continue
        for match in TEST_ATTRIBUTE.finditer(text):
            opening = text.find("{", match.end())
            if opening < 0:
                continue
            end = _crate_boundary_workspace._balanced_end(text, opening, "{", "}")
            if end is None:
                continue
            body = text[opening:end]
            body_lines = body.splitlines()
            code_text = "\n".join(
                line for line in body_lines if not line.lstrip().startswith("//")
            )
            if not REAL_SUBPROCESS_MARKER.search(code_text):
                continue
            fn_header_ctx = text[max(0, match.start() - 300) : match.end()]
            if DETERMINISTIC_CLOCK_MARKER.search(fn_header_ctx) or DETERMINISTIC_CLOCK_MARKER.search(code_text):
                continue
            fn_start_line = text[:opening].count("\n") + 1
            for idx, line in enumerate(body_lines):
                if line.lstrip().startswith("//"):
                    continue
                for ttl_match in SHORT_SUBPROCESS_TTL.finditer(line):
                    unit = ttl_match.group(1)
                    raw_val = int(ttl_match.group(2).replace("_", ""))
                    scale = 1_000_000 if unit == "millis" else 1_000 if unit == "micros" else 1
                    ttl_ns = raw_val * scale
                    if ttl_ns == 0 or ttl_ns >= 1_000_000_000:
                        continue
                    local_ctx = "\n".join(body_lines[max(0, idx - 8) : min(len(body_lines), idx + 2)])
                    if (
                        SHORT_TTL_ALLOW.search(local_ctx)
                        or SHORT_TTL_ALLOW.search(fn_header_ctx)
                    ):
                        continue
                    abs_line = fn_start_line + idx
                    ms_display = f"{ttl_ns / 1_000_000:g}ms"
                    errors.append(
                        f"{relative}:{abs_line}: test `{match.group(1)}` spawns real "
                        f"subprocesses with short wall-clock TTL/deadline ({ms_display} < 1000ms); "
                        "decouple with a deterministic clock or >= 1s, or isolate and annotate with "
                        "`awaken-allow(short-ttl): <justification>`"
                    )
    return errors


def _crate_root_of(relative: str) -> str:
    if "/src/" in relative:
        return relative.split("/src/", 1)[0]
    if "/tests/" in relative:
        return relative.split("/tests/", 1)[0]
    return relative.rsplit("/", 1)[0] if "/" in relative else relative


def async_drop_dual_runtime_errors(sources: dict[str, str]) -> list[str]:
    """Require explicit rationale + `dual_runtime_test!` for any production async `Drop`.

    A `Drop` impl that spawns teardown onto Tokio (`Handle::try_current` /
    `.spawn(...)`) leaves cleanup queued behind the current task on
    `current_thread` runtimes while racing peers on `multi_thread` runtimes.
    Every production async `Drop` must carry `awaken-allow(async-drop): <reason>`
    and its owning crate must invoke `dual_runtime_test!` so both scheduler
    flavors stay permanently verified.
    """

    crates_with_dual_runtime = {
        _crate_root_of(relative)
        for relative, text in sources.items()
        if "dual_runtime_test!" in text
    }
    errors: list[str] = []
    for relative, text in sorted(sources.items()):
        parts = relative.split("/")
        if "tests" in parts or parts[-1] == "tests.rs" or parts[-1].endswith("_tests.rs"):
            continue
        if "Drop" not in text:
            continue
        cfg_test_at = text.find("#[cfg(test)]")
        prod_text = text[:cfg_test_at] if cfg_test_at >= 0 else text
        for match in IMPL_DROP.finditer(prod_text):
            opening = prod_text.find("{", match.start())
            if opening < 0:
                continue
            end = _crate_boundary_workspace._balanced_end(prod_text, opening, "{", "}")
            if end is None:
                continue
            body = prod_text[opening:end]
            code_text = "\n".join(
                line for line in body.splitlines() if not line.lstrip().startswith("//")
            )
            if not ASYNC_DROP_SPAWN.search(code_text):
                continue
            drop_type = " ".join(match.group(1).split())
            line_no = prod_text[: match.start()].count("\n") + 1
            context = prod_text[max(0, match.start() - 300) : end]
            crate_root = _crate_root_of(relative)
            if not ASYNC_DROP_ALLOW.search(context):
                errors.append(
                    f"{relative}:{line_no}: production `Drop for {drop_type}` spawns async "
                    "cleanup onto Tokio without `awaken-allow(async-drop): <justification>` "
                    "explaining synchronous revocation and settlement bounds"
                )
            if crate_root not in crates_with_dual_runtime:
                errors.append(
                    f"{relative}:{line_no}: crate `{crate_root}` has production async "
                    f"`Drop for {drop_type}` without any `dual_runtime_test!` covering both "
                    "`current_thread` and `multi_thread` Tokio runtimes"
                )
    return errors


def status_tuple_errors(sources: dict[str, str]) -> list[str]:
    """Refuse an HTTP test helper that returns a status tuple."""

    helpers = [
        f"{relative}:{text[: match.start()].count(chr(10)) + 1}"
        for relative, text in sorted(sources.items())
        for match in TUPLE_HELPER.finditer(text)
    ]
    if helpers:
        return [
            f"{len(helpers)} test helper(s) return a status tuple a caller can "
            f"destructure past, starting at {helpers[0]}. Return support::Call, "
            "whose body is only reachable through expect(status)."
        ]
    return []


def validate(root: Path) -> list[str]:
    package = json.loads((root / "e2e/package.json").read_text(encoding="utf-8"))
    scripts: dict[str, str] = package.get("scripts", {})
    deterministic_suites = package.get("awakenTest", {}).get("deterministicSuites", [])
    if not isinstance(deterministic_suites, list) or not all(
        isinstance(suite, str) for suite in deterministic_suites
    ):
        return ["awakenTest.deterministicSuites must be an array of script names"]
    stage_text = (root / "e2e/stage_change_coverage_e2e.ts").read_text(encoding="utf-8")
    errors = orchestration_errors(
        scripts,
        deterministic_suites,
        stage_text,
        e2e_files(root),
        coverage_runner_texts(root),
    )
    errors.extend(
        scenario_port_errors(
            {
                path.relative_to(root).as_posix(): path.read_text(encoding="utf-8")
                for path in e2e_sources(root, {".js", ".mjs", ".ts"})
            }
        )
    )
    rust_prod_sources = {
        path.relative_to(root).as_posix(): path.read_text(encoding="utf-8")
        for path in sorted((root / "crates").rglob("*.rs"))
        if "tests" not in path.parts
        and path.name != "tests.rs"
        and not path.name.endswith("_tests.rs")
    }
    errors.extend(rust_async_reliability_errors(rust_prod_sources))
    errors.extend(postgres_repeatable_read_errors(rust_prod_sources))
    errors.extend(
        container_daemon_isolation_errors(
            scripts,
            deterministic_suites,
            stage_text,
            (root / "e2e/deterministic_runner.mjs").read_text(encoding="utf-8"),
            {
                path.relative_to(root / "e2e").as_posix(): path.read_text(encoding="utf-8")
                for path in e2e_sources(root, {".js", ".mjs", ".ts"})
            },
        )
    )
    errors.extend(
        release_gate_errors(
            (root / "scripts/ci/check-all.sh").read_text(encoding="utf-8"),
            (root / "scripts/ci/check_public_api.sh").read_text(encoding="utf-8"),
            (root / "scripts/ci/check-rust.sh").read_text(encoding="utf-8"),
        )
    )
    errors.extend(
        k8s_container_gate_errors(
            (root / K8S_CONTAINER_GATE).read_text(encoding="utf-8")
        )
    )
    errors.extend(rust_hook_errors(
        (root / "lefthook.yml").read_text(encoding="utf-8"),
        (root / "scripts/ci/check-rust.sh").read_text(encoding="utf-8"),
    ))
    # Hook shape, bootstrap and generated triggers: generate_hooks.py --check.
    errors.extend(
        test_deadline_errors(
            (root / NEXTEST_CONFIG).read_text(encoding="utf-8"),
            (root / "scripts/ci/check-rust.sh").read_text(encoding="utf-8"),
        )
    )
    errors.extend(
        status_tuple_errors(
            {
                path.relative_to(root).as_posix(): path.read_text(encoding="utf-8")
                for path in (root / MANAGED_HTTP_TESTS).rglob("*.rs")
            }
        )
    )
    all_rust_sources = {
        path.relative_to(root).as_posix(): path.read_text(
            encoding="utf-8", errors="replace"
        )
        for path in (root / "crates").rglob("*.rs")
    }
    errors.extend(unbounded_wait_errors(all_rust_sources))
    errors.extend(subprocess_short_ttl_errors(all_rust_sources))
    errors.extend(async_drop_dual_runtime_errors(all_rust_sources))
    errors.extend(
        shared_conformance_errors(
            (root / STORE_CONFORMANCE).read_text(encoding="utf-8"),
            {
                relative: (root / relative).read_text(encoding="utf-8")
                for relative in STORE_BACKEND_TESTS
            },
            (root / INGRESS_CONFORMANCE).read_text(encoding="utf-8"),
        )
    )
    errors.extend(
        workflow_gate_errors(
            {
                path.relative_to(root).as_posix(): path.read_text(encoding="utf-8")
                for path in (root / ".github" / "workflows").glob("*.yml")
            }
        )
    )
    errors.extend(
        workflow_command_copy_errors(
            {
                path.relative_to(root).as_posix(): path.read_text(encoding="utf-8")
                for path in (root / ".github" / "workflows").glob("*.yml")
            },
            (root / "scripts/ci/check-all.sh").read_text(encoding="utf-8"),
        )
    )
    errors.extend(e2e_lock_owner_errors((root / "pnpm-lock.yaml").read_text(encoding="utf-8")))
    return errors


def self_test() -> None:
    nextest_policy_self_test(ROOT)
    # Unbounded waits (plain deny). W1 a test waits on a signal without a
    # deadline -> reject; W2 the test bounds the wait itself -> accept; W3 a
    # paused-clock test is bounded by the runner -> accept.
    waiting = '#[tokio::test]\nasync fn waits() { gate.notified().await; }\n'
    bounded = ('#[tokio::test]\nasync fn waits() '
               '{ tokio::time::timeout(d, gate.notified()).await; }\n')
    paused = '#[tokio::test(start_paused = true)]\nasync fn waits() { gate.notified().await; }\n'
    assert unbounded_wait_errors({"crates/x/src/w.rs": waiting}), "W1 refuse the first one"
    assert not unbounded_wait_errors({"crates/x/src/ok.rs": bounded}), "W2 bounded"
    assert not unbounded_wait_errors({"crates/x/src/p.rs": paused}), "W3 paused clock"
    assert not unbounded_wait_errors({}), "W1 nothing waiting unbounded"
    # Real-subprocess short-TTL wall-clock guard (D-2b):
    # S1 uncoupled bwrap / Command::new / spawn_agent + idle_ttl < 1000ms => reject;
    # S2 annotated with `awaken-allow(short-ttl): <reason>` => accept;
    # S3 idle_ttl >= 1000ms, Duration::from_secs, disabled (0ms), or pure unit test => accept.
    short_bwrap = (
        "#[tokio::test]\nasync fn real_bwrap_race() {\n"
        '    let _ = Command::new("bwrap");\n'
        "    let cfg = PoolCfg { idle_ttl: Duration::from_millis(250) };\n"
        "}\n"
    )
    short_cmd = (
        "#[tokio::test]\nasync fn cmd_race() {\n"
        '    let _ = Command::new("sh");\n'
        "    let cfg = PoolCfg { idle_ttl: std::time::Duration::from_millis(500) };\n"
        "}\n"
    )
    short_spawn_unrelated_wait = (
        "#[tokio::test]\nasync fn spawn_race() {\n"
        "    let _ = sandbox.spawn_agent(cmd).await;\n"
        "    let cfg = PoolCfg { idle_ttl: Duration::from_millis(999) };\n"
        "    // awaken-allow(wait): unrelated sleep\n"
        "}\n"
    )
    short_micros = (
        "#[tokio::test]\nasync fn micros_race() {\n"
        '    let _ = Command::new("bwrap");\n'
        "    let cfg = PoolCfg { idle_ttl: Duration::from_micros(500_000) };\n"
        "}\n"
    )
    short_empty_allow = (
        "#[tokio::test]\nasync fn empty_allow() {\n"
        '    let _ = Command::new("bwrap");\n'
        "    // awaken-allow(short-ttl):\n"
        "    let cfg = PoolCfg { idle_ttl: Duration::from_millis(250) };\n"
        "}\n"
    )
    annotated_short = (
        "#[tokio::test]\nasync fn isolated_reap() {\n"
        '    let _ = Command::new("bwrap");\n'
        "    // awaken-allow(short-ttl): isolated reap pool decoupled from checkout assertions\n"
        "    let cfg = PoolCfg { idle_ttl: Duration::from_millis(250) };\n"
        "}\n"
    )
    safe_one_sec = (
        "#[tokio::test]\nasync fn safe_1000ms() {\n"
        '    let _ = Command::new("bwrap");\n'
        "    let cfg = PoolCfg { idle_ttl: Duration::from_millis(1000) };\n"
        "}\n"
    )
    safe_secs = (
        "#[tokio::test]\nasync fn safe_30s() {\n"
        '    let _ = Command::new("bwrap");\n'
        "    let cfg = PoolCfg { idle_ttl: Duration::from_secs(30) };\n"
        "}\n"
    )
    safe_disabled = (
        "#[tokio::test]\nasync fn disabled_ttl() {\n"
        '    let _ = Command::new("bwrap");\n'
        "    let cfg = PoolCfg { idle_ttl: Duration::from_millis(0) };\n"
        "}\n"
    )
    pure_unit_short = (
        "#[tokio::test]\nasync fn pure_unit() {\n"
        "    let cfg = PoolCfg { idle_ttl: Duration::from_millis(50) };\n"
        "}\n"
    )
    assert subprocess_short_ttl_errors({"crates/x/src/a.rs": short_bwrap}), "S1 bwrap + 250ms rejected"
    assert subprocess_short_ttl_errors({"crates/x/src/a.rs": short_cmd}), "S1 Command::new + 500ms rejected"
    assert subprocess_short_ttl_errors({"crates/x/src/a.rs": short_spawn_unrelated_wait}), "S1 unrelated wait comment rejected"
    assert subprocess_short_ttl_errors({"crates/x/src/a.rs": short_micros}), "S1 sub-second micros rejected"
    assert subprocess_short_ttl_errors({"crates/x/src/a.rs": short_empty_allow}), "S1 empty justification rejected"
    short_legacy_wait = (
        "#[tokio::test]\nasync fn legacy_wait() {\n"
        '    let _ = Command::new("bwrap");\n'
        "    let cfg = PoolCfg { idle_ttl: Duration::from_millis(250) };\n"
        "    // awaken-allow(wait): real wall-clock idle_ttl (250ms) poll\n"
        "}\n"
    )
    short_refresh_deadline = (
        "#[tokio::test]\nasync fn scoped_refresh() {\n"
        "    let _ = tree_command(8080);\n"
        "    let _ = process.refresh_deadline_authorized(Duration::from_millis(30), |g| g).await;\n"
        "}\n"
    )
    deterministic_clock_short = (
        "#[tokio::test]\nasync fn manual_clock_ttl() {\n"
        '    let _ = Command::new("bwrap");\n'
        "    let cfg = GrantSpec { ttl: Duration::from_millis(100) };\n"
        "    clock.advance_ms(99);\n"
        "}\n"
    )
    assert subprocess_short_ttl_errors({"crates/x/src/a.rs": short_legacy_wait}), "S1 legacy wait comment no longer exempts short-ttl"
    assert subprocess_short_ttl_errors({"crates/x/src/a.rs": short_refresh_deadline}), "S1 subprocess refresh_deadline_authorized < 1s rejected"
    assert not subprocess_short_ttl_errors({"crates/x/src/a.rs": deterministic_clock_short}), "S3 deterministic clock admitted"
    assert not subprocess_short_ttl_errors({"crates/x/src/a.rs": annotated_short}), "S2 annotated short-ttl admitted"
    assert not subprocess_short_ttl_errors({"crates/x/src/a.rs": safe_one_sec}), "S3 1000ms admitted"
    assert not subprocess_short_ttl_errors({"crates/x/src/a.rs": safe_secs}), "S3 Duration::from_secs admitted"
    assert not subprocess_short_ttl_errors({"crates/x/src/a.rs": safe_disabled}), "S3 disabled 0ms admitted"
    assert not subprocess_short_ttl_errors({"crates/x/src/a.rs": pure_unit_short}), "S3 pure unit test admitted"
    # Production async Drop guard (AD1-AD5):
    async_drop_bare = (
        "impl Drop for Foo {\n"
        "    fn drop(&mut self) {\n"
        "        if let Ok(h) = tokio::runtime::Handle::try_current() { h.spawn(async {}); }\n"
        "    }\n"
        "}\n"
    )
    async_drop_annotated = (
        "impl Drop for Foo {\n"
        "    fn drop(&mut self) {\n"
        "        // awaken-allow(async-drop): bounded async cleanup with synchronous revocation\n"
        "        if let Ok(h) = tokio::runtime::Handle::try_current() { h.spawn(async {}); }\n"
        "    }\n"
        "}\n"
    )
    dual_test_file = "awaken_reliability_testkit::dual_runtime_test! { async fn f() {} }\n"
    sync_drop = "impl Drop for Bar { fn drop(&mut self) { self.close(); } }\n"
    cfg_test_async_drop = "#[cfg(test)]\nmod tests {\n" + async_drop_bare + "}\n"
    assert len(async_drop_dual_runtime_errors({"crates/x/src/a.rs": async_drop_bare})) == 2, "AD1 bare async Drop missing allow + dual_runtime_test!"
    assert len(async_drop_dual_runtime_errors({"crates/x/src/a.rs": async_drop_annotated})) == 1, "AD2 annotated async Drop still requires dual_runtime_test!"
    assert not async_drop_dual_runtime_errors(
        {"crates/x/src/a.rs": async_drop_annotated, "crates/x/src/tests.rs": dual_test_file}
    ), "AD3 annotated async Drop + dual_runtime_test! admitted"
    assert not async_drop_dual_runtime_errors({"crates/x/src/a.rs": sync_drop}), "AD4 sync Drop admitted"
    assert not async_drop_dual_runtime_errors({"crates/x/src/a.rs": cfg_test_async_drop}), "AD5 cfg(test) async Drop ignored"
    # Status tuples (plain deny). T1 a helper returns (StatusCode, Value) ->
    # reject; T2 a helper returns support::Call -> accept.
    tuple_helper = "async fn get(app: &App) -> (StatusCode, Value) { todo!() }\n"
    call_helper = "async fn get(app: &App) -> Call { todo!() }\n"
    assert status_tuple_errors({"tests/a.rs": tuple_helper}), "T1 tuple helper"
    assert not status_tuple_errors({"tests/a.rs": call_helper}), "T2 support::Call"
    # Hook cause/effect table: H1 canonical nested owner + checker-edit trigger
    # + static-before-Cargo -> accept. H2 duplicate direct/nested invocation ->
    # reject. H3 missing nested invocation/trigger -> reject. H4 Cargo checked
    # first -> reject, because an absent toolchain must not hide static failures.
    # Cross H2/H3/H4 with the remaining gate-owned scans; crate boundaries
    # instead runs once in the universal hook and once in release static.
    # These original composition mutants operate on the canonical logical
    # command view. Native grouping/transport mutations have their own process
    # tests; both views are derived by generate_hooks' single source reader.
    hooks = generate_hooks.pre_commit_view((ROOT / "lefthook.yml").read_text(encoding="utf-8"))
    gate = (ROOT / "scripts/ci/check-rust.sh").read_text(encoding="utf-8")
    assert not rust_hook_errors(hooks, gate), "H1 single owner"
    orchestration = ("python3 scripts/ci/check_test_orchestration.py --self-test "
                     "&& python3 scripts/ci/check_test_orchestration.py")
    for replacement in ("python3 scripts/ci/check_test_orchestration.py --self-test",
                        "python3 scripts/ci/check_test_orchestration.py", "true"):
        assert rust_hook_errors(hooks.replace(orchestration, replacement), gate), "O1 missing live scan or fixtures"
    duplicate = hooks.replace("    nextest-evidence:\n",
                              "    duplicate:\n      run: " + orchestration + "\n\n    nextest-evidence:\n")
    assert rust_hook_errors(duplicate, gate), "O2 duplicate orchestration owner"
    assert not execution_framework_hook_errors(hooks), "F1 independently triggered fixtures"
    fixture_command="python3 scripts/ci/nextest_execution.py --self-test"
    assert rust_hook_errors(hooks.replace(fixture_command,"true"),gate), "F2 missing runner fixtures"
    assert rust_hook_errors(hooks.replace("    nextest-evidence:","    removed-framework:"),gate), "F3 missing owner"
    lines,spans=generate_hooks._spans(hooks)
    start,end=next((start,end) for name,start,end in spans if name=="nextest-evidence")
    block="".join(lines[start:end])
    for pattern in ("docs/**", "**"):
        broken=re.sub(r'(?m)^      glob: .*$',f'      glob: "{pattern}"',block)
        changed="".join(lines[:start])+broken+"".join(lines[end:])
        assert rust_hook_errors(changed,gate), "F4 under-trigger or lost fast path"
    # B1 hook and release static each own one invocation; B2 a missing or
    # duplicated invocation, or a Rust-gate copy, must reject the graph.
    boundary = "python3 scripts/ci/check_crate_boundaries.py"
    assert rust_hook_errors(hooks.replace(f"run: {boundary}", "run: true"), gate), "B2 hook"
    assert rust_hook_errors(hooks + f"\n    copy:\n      run: {boundary}\n", gate), "B2 duplicate hook"
    # Push-mode table. Causes: P1 pre-commit runs --quick; P2 pre-push runs
    # --push; P3 the gate's --push branch runs workspace clippy under
    # -D warnings; P4 it runs the formal coverage ledger; P5 pre-push still
    # names --quick; P6 the hook invokes the canonical fail-closed public API
    # gate exactly once. Effects: accept / reject.
    # | Rule | P1 | P2 | P3 | P4 | P5 | P6 | Effect |
    # | H5   | T  | T  | T  | T  | F  | T  | accept |
    # | H6   | F  | T  | T  | T  | F  | T  | reject: pre-commit off --quick |
    # | H8   | T  | F  | T  | T  | F  | T  | reject: pre-push names no gate mode |
    # | H9   | T  | T  | F  | T  | F  | T  | reject: --push without clippy |
    # | H10  | T  | T  | T  | F  | F  | T  | reject: --push without the ledger |
    # | H11  | T  | T  | T* | T  | F  | T  | reject: clippy present but warnings allowed |
    # | H12  | --full widens its compile/lint surface, --push does not | reject |
    # | H13  | the lint surface is narrower than the compiled surface  | reject |
    pre_push_at = hooks.index("\npre-push:")
    assert rust_hook_errors(
        hooks[:pre_push_at].replace("check-rust.sh --quick", "check-rust.sh --push") + hooks[pre_push_at:],
        gate,
    ), "H6 pre-commit must keep --quick"
    # H7/H8 (pre-push names --push, never --quick) and H14 (public API) are
    # generate_hooks --self-test / _lefthook_fitness E3 rows on hook_entry_errors.
    push_start = gate.index("  --quick|--push)")
    push_end = gate.index("    ;;", push_start)
    push_body = gate[push_start:push_end]
    clippy_command = "cargo clippy " + MAXIMAL_COMPILE_SURFACE
    assert clippy_command in push_body and "check_formal_coverage.py" in push_body, (
        "H5 the live --push branch carries both commands"
    )
    # H5b the push list is derived from --full, not restated: every compile or
    # lint command the full arm runs is in the push arm, and the derivation is
    # what says so.
    assert set(push_gate_commands(gate)) - set(PUSH_ONLY_COMMANDS), (
        "H5b the derivation must read at least one command off the --full arm"
    )
    for derived in push_gate_commands(gate):
        assert derived in push_body, f"H5b --push is missing the derived command {derived}"
    # H12 widen --full alone: the derivation makes that a failure, where two
    # literal lists let the lanes silently disagree.
    full_start = gate.index("  --full)")
    widened = gate[:full_start] + gate[full_start:].replace(
        clippy_command, "cargo clippy --workspace --all-features --all-targets --tests", 1
    )
    assert rust_hook_errors(hooks, widened), "H12 a wider --full must widen --push too"
    # H13 narrow the lint surface while the compile surface stays maximal.
    narrowed = gate.replace(clippy_command, "cargo clippy --workspace --all-targets")
    assert lint_surface_errors(narrowed), "H13 the lint surface must equal the compiled surface"
    assert not lint_surface_errors(gate), "H13 the live gate lints what it compiles"
    without_clippy = gate[:push_start] + push_body.replace(clippy_command, "true") + gate[push_end:]
    assert rust_hook_errors(hooks, without_clippy), "H9 --push must run workspace clippy"
    without_ledger = gate[:push_start] + push_body.replace("python3 scripts/ci/check_formal_coverage.py", "true") + gate[push_end:]
    assert rust_hook_errors(hooks, without_ledger), "H10 --push must run the formal ledger"
    allowing = gate[:push_start] + push_body.replace("-D warnings", "-W warnings") + gate[push_end:]
    assert rust_hook_errors(hooks, allowing), "H11 --push clippy must deny warnings"
    assert rust_hook_errors(hooks, gate.replace("  --quick|--push)", "  --quick)")), "H8 gate without a --push branch"
    # Generated trigger globs (N1-N3) are generate_hooks --self-test rows; the
    # live hook file is generate_hooks --check.
    for checker in GATE_OWNED_CHECKERS:
        command = f"python3 scripts/ci/{checker}"
        duplicate = hooks.replace("pre-commit:", f"pre-commit:\n    duplicate:\n      run: {command}", 1)
        assert rust_hook_errors(duplicate, gate), f"H2 direct {checker}"
        assert rust_hook_errors(hooks, gate + "\n" + command), f"H2 nested {checker}"
        assert rust_hook_errors(hooks, gate.replace(command, "true")), f"H3 missing {checker}"
        # H3 removes the actual covering patterns (including broad generated
        # patterns), rather than making a no-op edit to an obsolete literal.
        rust_owner = re.search(r"(?m)^    rust-quick:\n((?:      .*\n)+)", hooks).group(1)
        trigger = re.search(r'(?m)^      glob: "([^"]+)"$', rust_owner).group(1)
        remaining = [pattern for pattern in generate_hooks._expand_braces(trigger)
                     if not generate_hooks.glob_matches(pattern, f"scripts/ci/{checker}")]
        missing = hooks.replace(rust_owner, rust_owner.replace(trigger, "{" + ",".join(remaining) + "}"), 1)
        assert f"Rust hook does not cover changes to {checker}" in rust_hook_errors(missing, gate), f"H3 trigger {checker}"
        assert rust_hook_errors(hooks, "if ! command -v cargo\n" + gate), f"H4 {checker}"
    # Cause/effect decision table for the checker itself:
    # C1 canonical aggregate includes every required package suite and required
    # stage scenario, including the full-chain patch/manifest/apply/test/review-ref
    # closure exactly once;
    # C2 every E2E belongs to package scripts or the stage cause/effect graph;
    # C3 secondary runners delegate to the aggregate; C4 secondary runners
    # preserve failure status; C5 functional obligation ids are unique; C6 the
    # release gate requires every external/API/dependency suite, including both
    # RustSec advisories and dependency-policy bans, and the canonical
    # deterministic-environment self-test without exclusions, while SDK behavior
    # and authority arithmetic each retain exactly one nested gate owner;
    # C7 every shared conformance testkit is executed by every production backend;
    # C8 deterministic leaf commands are unique; C9 stage scenarios have one owner;
    # C10 a scenario credited with container behavior explicitly requires that
    # substrate instead of returning a successful skip; C11 every
    # shared server-harness caller consumes the harness-owned non-ephemeral port
    # rather than retaining a 38xxx literal.
    # `test:compatibility` is part of C1, while the network-backed latest-SDK
    # canary is part of C6 so it runs once at the release boundary rather than
    # contaminating the hermetic deterministic runner.
    #
    # | Rule | C1 | C2 | C3 | C4 | C5 | C6 | C7 | C8 | C9 | C10 | Effect |
    # | R1   | T  | T  | T  | T  | T  | T  | T  | T  | T  | T   | accept |
    # | R2   | F  | *  | *  | *  | *  | *  | *  | *  | *  | *   | reject missing suite |
    # | R3   | T  | F  | *  | *  | *  | *  | *  | *  | *  | *   | reject unclassified E2E |
    # | R4   | T  | T  | F  | *  | *  | *  | *  | *  | *  | *   | reject parallel runner |
    # | R5   | T  | T  | T  | F  | *  | *  | *  | *  | *  | *   | reject swallowed failure |
    # | R6   | T  | T  | T  | T  | F  | *  | *  | *  | *  | *   | reject duplicate obligation |
    # | R7   | T  | T  | T  | T  | T  | F  | *  | *  | *  | *   | reject incomplete release gate |
    # | R8   | T  | T  | T  | T  | T  | T  | F  | *  | *  | *   | reject detached testkit/backend |
    # | R9   | T  | T  | T  | T  | T  | T  | T  | F  | *  | *   | reject duplicate command |
    # | R10  | T  | T  | T  | T  | T  | T  | T  | T  | F  | *   | reject package/stage overlap |
    # | R14  | T  | T  | T  | T  | T  | T  | T  | T  | T  | F   | reject false-green substrate |
    # Port decision table: P1 C11=true => accept; P2 C11=false => reject the
    # duplicate fixed-port authority before any scenario process starts.
    package = json.loads(PACKAGE.read_text(encoding="utf-8"))
    scripts: dict[str, str] = package["scripts"]
    deterministic_suites: list[str] = package["awakenTest"]["deterministicSuites"]
    stage_text = STAGE_GRAPH.read_text(encoding="utf-8")
    files = e2e_files(ROOT)
    runners = coverage_runner_texts(ROOT)
    # P3 source-boundary table: C1 project files and C2 nested project scripts
    # remain visible; C3 installed node_modules churns during npm ci. P3a
    # C1+C2 => enumerate both owners. P3b C3 => enumerate none of its files,
    # even when an installed script looks like an E2E test or coverage runner.
    with tempfile.TemporaryDirectory() as fixture_root:
        fixture_e2e = Path(fixture_root) / "e2e"
        (fixture_e2e / "k3d").mkdir(parents=True)
        (fixture_e2e / "node_modules" / "package").mkdir(parents=True)
        (fixture_e2e / "own_e2e.ts").write_text("", encoding="utf-8")
        (fixture_e2e / "k3d" / "own.sh").write_text("", encoding="utf-8")
        (fixture_e2e / "node_modules" / "package" / "foreign_e2e.ts").write_text("", encoding="utf-8")
        (fixture_e2e / "node_modules" / "package" / "foreign.sh").write_text("", encoding="utf-8")
        assert e2e_files(Path(fixture_root)) == {"own_e2e.ts"}, "P3a/P3b test source"
        assert [path.relative_to(fixture_e2e).as_posix() for path in e2e_sources(Path(fixture_root), {".sh"})] == ["k3d/own.sh"], "P3a/P3b runner source"
    errors = orchestration_errors(scripts, deterministic_suites, stage_text, files, runners)
    if errors:
        raise AssertionError("R1 repository fixture must be valid: " + "; ".join(errors))
    scenario_sources = {
        path.relative_to(ROOT).as_posix(): path.read_text(encoding="utf-8")
        for path in e2e_sources(ROOT, {".js", ".mjs", ".ts"})
    }
    assert not scenario_port_errors(scenario_sources), "P1 harness port authority"
    runner_text = (ROOT / "e2e/deterministic_runner.mjs").read_text(encoding="utf-8")
    e2e_file_texts = {
        path.relative_to(ROOT / "e2e").as_posix(): path.read_text(encoding="utf-8")
        for path in e2e_sources(ROOT, {".js", ".mjs", ".ts"})
    }
    rust_prod_sources = {
        path.relative_to(ROOT).as_posix(): path.read_text(encoding="utf-8")
        for path in sorted((ROOT / "crates").rglob("*.rs"))
        if "tests" not in path.parts
        and path.name != "tests.rs"
        and not path.name.endswith("_tests.rs")
    }
    assert not rust_async_reliability_errors(rust_prod_sources), (
        "C13 live Rust sources satisfy interval MissedTickBehavior and broadcast Lagged gates"
    )
    assert not postgres_repeatable_read_errors(rust_prod_sources), (
        "C14 live Rust sources confine writable REPEATABLE READ to vetted 40001/40P01 retry owners"
    )
    assert postgres_repeatable_read_errors(
        {
            "crates/foo/src/lib.rs": 'sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").execute(&mut *tx).await;\n'
        }
    ), "C14 raw writable REPEATABLE READ outside vetted retry owners is rejected"
    assert not postgres_repeatable_read_errors(
        {
            "crates/foo/src/lib.rs": 'sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY").execute(&mut *tx).await;\n'
        }
    ), "C14 read-only REPEATABLE READ snapshot is allowed"
    assert not postgres_repeatable_read_errors(
        {
            "crates/foo/src/lib.rs": '// awaken-allow(writable-repeatable-read): runs inside retry_pg_transaction\nsqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").execute(&mut *tx).await;\n'
        }
    ), "C14 annotated retry-guarded writable REPEATABLE READ is allowed"
    assert rust_async_reliability_errors(
        {"crates/foo/src/lib.rs": "let mut t = tokio::time::interval(Duration::from_secs(1));\nloop { t.tick().await; }\n"}
    ), "C13 missing set_missed_tick_behavior is rejected"
    assert rust_async_reliability_errors(
        {"crates/foo/src/lib.rs": "use tokio::sync::broadcast;\nwhile let Ok(msg) = rx.recv().await { handle(msg); }\n"}
    ), "C13 broadcast while-let-Ok Lagged swallowing is rejected"
    assert not container_daemon_isolation_errors(
        scripts, deterministic_suites, stage_text, runner_text, e2e_file_texts
    ), "C12 live deterministic container commands are serialized"
    assert container_daemon_isolation_errors(
        {**scripts, "test:rogue-docker": "node rogue_container_e2e.mjs"},
        [*deterministic_suites, "test:rogue-docker"],
        stage_text,
        runner_text,
        {**e2e_file_texts, "rogue_container_e2e.mjs": "docker ps -q --filter label=awaken.sandbox=1"},
    ), "C12 unserialized awaken.sandbox=1 leaf is rejected"
    assert container_daemon_isolation_errors(
        scripts,
        deterministic_suites,
        stage_text,
        runner_text.replace("docker|podman", "nevermatch"),
        e2e_file_texts,
    ), "C12 removing docker|podman from SERIAL_PREPASS_PATTERN is rejected"
    assert scenario_port_errors(
        {
            "e2e/fixed_e2e.mjs": "withScenarioServer('management', 'mcp', 38146, run)",
            "e2e/real_fixed_e2e.mjs": "withRealServer('echo', 38147, run)",
        }
    ) == [
        "e2e/fixed_e2e.mjs passes a fixed port to the shared server harness; use E2E_PORT",
        "e2e/real_fixed_e2e.mjs passes a fixed port to the shared server harness; use E2E_PORT",
    ], "P2 fixed shared-harness port"
    assert not scenario_port_errors(
        {
            "e2e/dynamic_e2e.mjs": """
                withRealServer('echo', Number(process.env.E2E_PORT), run);
                withRealServer('vision', Number(process.env.E2E_PORT), run);
                withScenarioServer(
                    'management', 'mcp', Number(process.env.E2E_PORT), run
                );
            """,
        }
    ), "P3 dynamic calls cannot merge into one false fixed-port match"

    # Scope rules S1: both runners consume the same denominator; S2: a local
    # regex or override creates a competing authority and must be rejected.
    for runner in SECONDARY_RUNNERS:
        drifted = dict(runners)
        drifted[runner] += "\nIGNORE='awaken-store-postgres/'\n"
        assert any(
            "canonical coverage scope" in error
            for error in orchestration_errors(
                scripts, deterministic_suites, stage_text, files, drifted
            )
        ), f"S2 duplicate scope in {runner}"

    # Deterministic-environment rule: C10=the package entry crosses the one
    # provider-environment sanitizer before Node starts; E10=every expanded leaf
    # receives one already-sanitized environment snapshot. R11 C10=>E10;
    # !C10 rejects a raw runner entry that would force JavaScript callers to own
    # another provider-key predicate.
    raw_deterministic_entry = dict(scripts)
    raw_deterministic_entry["test:deterministic"] = "node deterministic_runner.mjs"
    assert any(
        "does not enter the canonical provider environment sanitizer" in error
        for error in orchestration_errors(
            raw_deterministic_entry,
            deterministic_suites,
            stage_text,
            files,
            runners,
        )
    ), "R11 canonical deterministic environment"

    missing_suite = [suite for suite in deterministic_suites if suite != "test:protocols"]
    assert any(
        "does not invoke test:protocols" in error
        for error in orchestration_errors(scripts, missing_suite, stage_text, files, runners)
    ), "R2"
    missing_compatibility = [
        suite for suite in deterministic_suites if suite != "test:compatibility"
    ]
    assert any(
        "does not invoke test:compatibility" in error
        for error in orchestration_errors(
            scripts, missing_compatibility, stage_text, files, runners
        )
    ), "R2 compatibility"
    detached_sdk_behavior = dict(scripts)
    detached_sdk_behavior["test:compatibility"] = detached_sdk_behavior[
        "test:compatibility"
    ].replace(" && npm run test:sdk-behavior-owners", "", 1)
    assert any(
        "test:compatibility does not invoke test:sdk-behavior-owners" in error
        for error in orchestration_errors(
            detached_sdk_behavior, deterministic_suites, stage_text, files, runners
        )
    ), "R2 SDK behavior remains under its sole deterministic compatibility owner"
    # Required-stage ownership table: C1=the canonical stage graph binds the
    # required scenario id to its executable file; C2=the package graph does
    # not execute that file separately. Effects: E1=C1+C2 accepts one owner;
    # E2=!C1 rejects missing evidence; E3=!C2 rejects duplicate execution.
    # Each required scenario takes R2 below, while the existing R10 mutation
    # covers E3 without creating a second list of scenario commands.
    #
    # | Rule | C1 | C2 | Effect |
    # | R1   | T  | T  | E1 accept one Stage owner |
    # | R2   | F  | *  | E2 reject missing Stage binding |
    # | R10  | T  | F  | E3 reject package/Stage overlap |
    for scenario_id, relative in REQUIRED_STAGE_SCENARIOS:
        missing_required_stage = stage_text.replace(
            f"id: '{scenario_id}'",
            f"id: '{scenario_id}_removed'",
            1,
        )
        assert any(
            f"does not bind {scenario_id}" in error
            for error in orchestration_errors(
                scripts,
                deterministic_suites,
                missing_required_stage,
                files,
                runners,
            )
        ), f"R2 {scenario_id} remains in the Stage aggregate"

    duplicate_full_chain = [*deterministic_suites, "test:full-chain"]
    assert any(
        "managed_full_chain_e2e.mjs" in error and "also execute" in error
        for error in orchestration_errors(
            scripts, duplicate_full_chain, stage_text, files, runners
        )
    ), "R10 full-chain closure has one stage owner"

    optional_container_stage = stage_text.replace(
        "environment: { AWAKEN_E2E_REQUIRE_CONTAINER: '1' },",
        "",
        1,
    )
    assert any(
        "acp_projected_container does not require AWAKEN_E2E_REQUIRE_CONTAINER=1" in error
        for error in orchestration_errors(
            scripts,
            deterministic_suites,
            optional_container_stage,
            files,
            runners,
        )
    ), "R14 stage coverage cannot credit an optional container skip"

    unclassified = set(files)
    unclassified.add("unclassified_e2e.mjs")
    assert any(
        "unclassified_e2e.mjs" in error
        for error in orchestration_errors(scripts, deterministic_suites, stage_text, unclassified, runners)
    ), "R3"

    parallel = dict(runners)
    parallel[SECONDARY_RUNNERS[0]] = "for f in *_e2e.mjs; do node $f; done"
    parallel_errors = orchestration_errors(scripts, deterministic_suites, stage_text, files, parallel)
    assert any("does not delegate" in error for error in parallel_errors), "R4 delegate"
    assert any("parallel E2E" in error for error in parallel_errors), "R4 list"

    # Coverage-runner cause/effect design: C11=an E2E-local shell runs llvm-cov
    # or owns a scenario glob; C12=a canonical coverage runner omits the shared
    # provider-key sanitizer. Effects: E11=reject a second suite authority;
    # E12=reject ambient-secret-dependent deterministic execution. Constraint:
    # only the two SECONDARY_RUNNERS may orchestrate coverage, both delegate to
    # test:deterministic, and both source/call the single canonical sanitizer.
    #
    # | Rule | C11 | C12 | Effect |
    # | R12  | T   | -   | E11: reject the competing runner |
    # | R13  | F   | T   | E12: reject the unsanitized canonical runner |
    # | R1   | F   | F   | apply the existing C1-C10 acceptance rules |
    reintroduced_runner = dict(runners)
    reintroduced_runner["e2e/coverage.sh"] = (
        "eval \"$(cargo llvm-cov show-env --sh)\"\n"
        "for f in *_e2e.mjs; do node \"$f\"; done\n"
    )
    assert any(
        "e2e/coverage.sh is a parallel E2E coverage runner" in error
        for error in orchestration_errors(
            scripts,
            deterministic_suites,
            stage_text,
            files,
            reintroduced_runner,
        )
    ), "R12 parallel coverage runner"

    unsanitized = dict(runners)
    unsanitized[SECONDARY_RUNNERS[0]] = unsanitized[SECONDARY_RUNNERS[0]].replace(
        "source scripts/ci/_provider_environment.sh\nawaken_unset_ambient_api_keys\n",
        "",
        1,
    )
    assert any(
        "does not use the canonical provider environment sanitizer" in error
        for error in orchestration_errors(
            scripts,
            deterministic_suites,
            stage_text,
            files,
            unsanitized,
        )
    ), "R13 canonical provider sanitizer"

    swallowed = dict(runners)
    swallowed[SECONDARY_RUNNERS[1]] += "\nnpm run test:deterministic || true\n"
    assert any(
        "suppresses command failure" in error
        for error in orchestration_errors(scripts, deterministic_suites, stage_text, files, swallowed)
    ), "R5"

    duplicate_obligation = stage_text.replace(
        "{ id: 'D0-02'", "{ id: 'D0-01'", 1
    )
    assert any(
        "duplicate obligation ids" in error
        for error in orchestration_errors(
            scripts, deterministic_suites, duplicate_obligation, files, runners
        )
    ), "R6"

    duplicate_command = dict(scripts)
    duplicate_command["test:protocols"] += " && node managed_e2e.mjs"
    assert any(
        "duplicate deterministic command `node managed_e2e.mjs`" in error
        for error in orchestration_errors(
            duplicate_command, deterministic_suites, stage_text, files, runners
        )
    ), "R9"

    stage_overlap = dict(scripts)
    stage_overlap["test:protocols"] += " && node sandbox_provisioning_e2e.mjs"
    assert any(
        "stage scenarios also execute" in error
        for error in orchestration_errors(
            stage_overlap, deterministic_suites, stage_text, files, runners
        )
    ), "R10"

    check_all = (ROOT / "scripts/ci/check-all.sh").read_text(encoding="utf-8")
    public_api = (ROOT / "scripts/ci/check_public_api.sh").read_text(encoding="utf-8")
    check_rust = (ROOT / "scripts/ci/check-rust.sh").read_text(encoding="utf-8")
    assert not release_gate_errors(check_all, public_api, check_rust), "R1/C6"
    assert release_gate_errors(check_all.replace('run static "crate-boundaries" python3 scripts/ci/check_crate_boundaries.py', ''), public_api, check_rust), "B2 missing static"
    assert release_gate_errors(check_all + '\nrun static "copy" python3 scripts/ci/check_crate_boundaries.py\n', public_api, check_rust), "B2 duplicate static"
    assert release_gate_errors(check_all, public_api, check_rust + '\npython3 scripts/ci/check_crate_boundaries.py\n'), "B2 duplicate Rust"
    # C11 coverage invokes the canonical deterministic suite once; C12 the
    # browser suite executes at the frontend boundary. Effects: duplicates or
    # omission reject the graph (R16/R17), rather than silently losing evidence.
    assert release_gate_errors(
        check_all + '\nrun e2e "duplicate" npm --prefix e2e run test:deterministic\n',
        public_api, check_rust,
    ), "R16 duplicate deterministic run"
    assert release_gate_errors(
        check_all.replace('run frontend "browser-e2e" pnpm -C web test:e2e', ""),
        public_api, check_rust,
    ), "R17 missing browser"
    # C13 the full and Namespace browsers share one exact-checkout backend
    # bundle. Removing preparation puts admission inside the readiness deadline.
    # Repeating it reintroduces a separate build and admission for the same bytes.
    assert release_gate_errors(check_all.replace(BROWSER_NATIVE_ARTIFACTS_GATE, ""), public_api, check_rust), "R17 missing browser build phase"
    assert release_gate_errors(check_all + "\n" + BROWSER_NATIVE_ARTIFACTS_GATE, public_api, check_rust), "R17 duplicate browser build phase"
    # R18 Local's File/API prefix is insufficient for physical readonly
    # execution; the same two original cases must remain selected on Namespace.
    assert release_gate_errors(
        check_all.replace('run frontend "browser-readonly-e2e"', 'retired frontend "browser-readonly-e2e"'),
        public_api, check_rust,
    ), "R18 missing enforcing browser profile"
    assert release_gate_errors(
        check_all.replace("pg_tests.sh --require-docker", "pg_tests.sh"),
        public_api,
        check_rust,
    ), "R7 required infrastructure"
    assert release_gate_errors(
        check_all.replace("scripts/ci/_provider_environment.sh --self-test", ""),
        public_api,
        check_rust,
    ), "R7 canonical deterministic environment cannot inherit developer opt-outs"
    assert release_gate_errors(
        check_all
        + '\nrun e2e "duplicate-sdk-behavior" npm --prefix e2e run test:sdk-behavior-owners\n',
        public_api,
        check_rust,
    ), "R7 SDK behavior has one deterministic compatibility owner"
    # SDK decision table: one pinned E2E entry plus both locked runtimes passes.
    # Missing or duplicate pinned entries, incomplete runtime coverage, and
    # live npm or PyPI resolution in check-all each fail independently.
    for bad_gate in (
        check_all.replace(PINNED_SDK_GATE, ""),
        check_all + f"\n{PINNED_SDK_GATE}\n",
        *(check_all + f'\nrun e2e "registry" {command}\n'
          for command in WORKFLOW_ONLY_COMMANDS),
    ):
        assert any("SDK" in e for e in release_gate_errors(bad_gate, public_api, check_rust))
    for missing_runtime in PINNED_SDK_STEPS:
        incomplete = {**scripts, PINNED_SDK_SCRIPT: " && ".join(
            step for step in PINNED_SDK_STEPS if step != missing_runtime
        )}
        assert any(
            "pinned Managed SDK" in error for error in orchestration_errors(
                incomplete, deterministic_suites, stage_text, files, runners
            )
        ), f"SDK missing runtime: {missing_runtime}"
    assert release_gate_errors(
        check_all.replace("cargo deny --log-level error check advisories\n", "\n"),
        public_api,
        check_rust,
    ), "R7 RustSec advisories cannot disappear behind the bans-only gate"
    assert release_gate_errors(
        check_all.replace("cargo deny --log-level error check licenses\n", "\n"),
        public_api,
        check_rust,
    ), "R7 license compliance cannot disappear behind the advisories/bans gate"
    assert release_gate_errors(
        check_all.replace("--exclude-dev --log-level error check -D unused-wrapper bans sources", "--log-level error check bans sources"),
        public_api,
        check_rust,
    ), "R7 the transport bans run on the production graph and refuse a stale wrapper"
    assert release_gate_errors(
        check_all.replace("scripts/e2e/k8s_container_e2e.sh", ""),
        public_api,
        check_rust,
    ), "R7 required Kubernetes infrastructure"
    assert release_gate_errors(
        check_all,
        public_api + '\nexcluded="awaken-cli"\n',
        check_rust,
    ), (
        "R7 public API exclusion"
    )
    without_e2e_group = check_all.replace(
        'run e2e "deterministic-e2e"', 'run static "deterministic-e2e"'
    ).replace(
        PINNED_SDK_GATE, PINNED_SDK_GATE.replace("run e2e", "run static", 1)
    ).replace(
        RELEASE_IMAGES_DRY_RUN_GATE, RELEASE_IMAGES_DRY_RUN_GATE.replace("run e2e", "run static", 1)
    )
    assert release_gate_errors(
        without_e2e_group,
        public_api,
        check_rust,
    ), "R7 independently sharded release group"

    k8s_container_gate_self_test(
        (ROOT / K8S_CONTAINER_GATE).read_text(encoding="utf-8")
    )

    # Workflow cause/effect decision table: C14 the candidate SHA is exact;
    # C15 one full-gate invocation owns all groups; C16 PR/main/release enter
    # that same workflow; C17 evidence uploads even on failure; C18 the runner
    # advertises every required substrate. Effects: E14 accept the workflow
    # graph only when C14-C18 all hold; otherwise E15 reject false-green,
    # partial, duplicate, or untraceable execution. Rules W1 all=>E14; W2
    # missing any cause=>E15; W3 a second workflow invokes check-all=>E15.
    # C19 job/step conditions and shell suffixes can hide execution failures;
    # W4 either conditional skip or a modified command => E15, never acceptance.
    workflows = {
        path.relative_to(ROOT).as_posix(): path.read_text(encoding="utf-8")
        for path in (ROOT / ".github" / "workflows").glob("*.yml")
    }
    check_all_text = (ROOT / "scripts/ci/check-all.sh").read_text(encoding="utf-8")
    assert not workflow_gate_errors(workflows), "W1"
    # WC1: a cache action is hosted-only => allowed, including a mixed matrix.
    # WC2: no condition, opposite condition, or unconditional condition =>
    # rejected before it can clean the persistent runner's Cargo environment.
    # WC3: adding a second unprotected invocation anywhere => also rejected.
    hosted_only = "        if: runner.environment == 'github-hosted'\n"
    for path, workflow in workflows.items():
        if "Swatinem/rust-cache@" not in workflow:
            continue
        for condition in ("", "        if: runner.environment == 'self-hosted'\n",
                          "        if: always()\n"):
            changed = dict(workflows)
            changed[path] = workflow.replace(hosted_only, condition, 1)
            assert any("Rust cache must run only" in error
                       for error in workflow_gate_errors(changed)), "WC2"
    changed = dict(workflows)
    changed[QUALITY_WORKFLOW] = workflows[QUALITY_WORKFLOW].replace(
        "      - name: Observe local Cargo footprint",
        "      - uses: Swatinem/rust-cache@fixture\n"
        "      - name: Observe local Cargo footprint", 1)
    assert any("Rust cache must run only" in error
               for error in workflow_gate_errors(changed)), "WC3"
    # WSDK cause/effect: dispatch choice none/package/artifact/semver defaults none;
    # each exact SDK command has one matching dispatch condition and follows
    # exact SHA binding, before the unchanged mandatory Native gate. Accept only
    # all causes together. Missing optin/baseline, modified command, duplicate,
    # late/early execution or suppressed failure is rejected. Ordinary events
    # never select qualification; this table does not run a fake Cargo/build.
    quality_source = workflows[QUALITY_WORKFLOW]
    for original, changed_text in (
        ("default: none", "default: package"),
        ("options: [none, package, artifact, semver]", "options: [package, artifact, semver]"),
        ("options: [none, package, artifact, semver]", "options: [none, package, semver]"),
        ("inputs.sdk_qualification == 'package'", "inputs.sdk_qualification != 'none'"),
        ("github.event_name == 'workflow_dispatch' && inputs.sdk_qualification == 'semver'",
         "inputs.sdk_qualification == 'semver'"),
        ("--qualify-package\n", "--qualify-package || true\n"),
        ("--qualify-artifact\n", "--qualify-artifact || true\n"),
        ("github.event_name == 'workflow_dispatch' && inputs.sdk_qualification == 'artifact'",
         "inputs.sdk_qualification == 'artifact'"),
        ("--baseline-rev bc827fddd1560d2bc3edc6624118b17bcedf31aa", "--baseline-rev HEAD"),
    ):
        changed = dict(workflows)
        changed[QUALITY_WORKFLOW] = quality_source.replace(original, changed_text, 1)
        assert any("SDK qualification" in e for e in workflow_gate_errors(changed)), "WSDK refusal"
    package_step = re.search(
        r"^      - name: Qualify complete SDK package archives\n(?:(?!^      - ).|\n)*",
        quality_source, re.MULTILINE,
    ).group(0)
    for broken in (
        quality_source.replace(package_step, package_step + package_step, 1),
        quality_source.replace(package_step, "", 1).replace(
            "      - name: Bind evidence to the exact workflow SHA\n",
            package_step + "      - name: Bind evidence to the exact workflow SHA\n", 1),
        quality_source.replace(package_step, "", 1).replace(
            "      - name: Compare representative ordinary Cargo builds\n",
            package_step + "      - name: Compare representative ordinary Cargo builds\n", 1),
    ):
        changed = dict(workflows)
        changed[QUALITY_WORKFLOW] = broken
        assert any("SDK qualification" in e for e in workflow_gate_errors(changed)), "WSDK duplicate/order"
    # WSDK-A: the new archive consumer has the same unique-command and
    # exact-source order obligations; duplicate/early/late archive execution
    # must not be accepted because the older package step remains valid.
    artifact_step = re.search(
        r"^      - name: Qualify SDK archive consumer tasks\n(?:(?!^      - ).|\n)*",
        quality_source, re.MULTILINE,
    ).group(0)
    for broken in (
        quality_source.replace(artifact_step, artifact_step + artifact_step, 1),
        quality_source.replace(artifact_step, "", 1).replace(
            "      - name: Bind evidence to the exact workflow SHA\n",
            artifact_step + "      - name: Bind evidence to the exact workflow SHA\n", 1),
        quality_source.replace(artifact_step, "", 1).replace(
            "      - name: Compare representative ordinary Cargo builds\n",
            artifact_step + "      - name: Compare representative ordinary Cargo builds\n", 1),
    ):
        changed = dict(workflows)
        changed[QUALITY_WORKFLOW] = broken
        assert any("SDK qualification" in e for e in workflow_gate_errors(changed)), "WSDK-A duplicate/order"
    assert not workflow_command_copy_errors(workflows, check_all_text), \
        "W13 the live workflows spell every gate command the way the manifest does"
    # W13 the scheduled/reusable workflow is the sole online owner. A second
    # owner or missing command fails. Branch quality uses pinned runtimes
    # by default. Release publication consumes quality with drift opted in.
    canary = SDK_DRIFT_WORKFLOW
    assert not workflow_command_copy_errors(
        {canary: "run: npm --prefix e2e run test:sdk-latest-canary\n"}, ""
    ), "W13 registered npm canary owns registry resolution"
    assert workflow_command_copy_errors(
        {canary: "run: npm --prefix e2e run test:sdk-latest\n"},
        "",
    ), "W13 a workflow may not hold its own spelling of a gate command"
    assert workflow_command_copy_errors(
        {QUALITY_WORKFLOW: "run: pnpm --filter @awaken/managed-sdk-oracle check:python:online\n"},
        "",
    ), "W13 online SDK checks have one workflow owner"
    assert not workflow_command_copy_errors(
        {PR_FAST_WORKFLOW: "run: scripts/ci/check-rust.sh --quick\nrun: scripts/ci/check-frontend.sh --quick\n"},
        check_all_text,
    ), "W14 PR fast workflow may run --quick modes of --full check-all gates"
    assert workflow_command_copy_errors(
        {PR_FAST_WORKFLOW: "run: scripts/ci/check-rust.sh --full\n"},
        check_all_text,
    ), "W14 PR fast workflow may not duplicate --full gate runs"
    assert workflow_command_copy_errors(
        {PR_FAST_WORKFLOW: "run: scripts/ci/invented-suite.sh --quick\n"},
        check_all_text,
    ), "W14 PR fast workflow may not invent non-canonical suite commands"
    if PR_FAST_WORKFLOW in workflows:
        for forbidden_snippet in (
            "runs-on: [self-hosted, linux]",
            "environment: local-runners",
            "AWAKEN_SCCACHE_OSS_ACCESS_KEY_ID",
            "scripts/ci/check-all.sh",
        ):
            mutated = {**workflows, PR_FAST_WORKFLOW: workflows[PR_FAST_WORKFLOW] + f"\n# {forbidden_snippet}\n"}
            assert workflow_gate_errors(mutated), f"W14 PR fast must reject {forbidden_snippet}"
    assert workflow_only_registry_errors({canary: "run: true\n"}), \
        "W13 a registered command no workflow runs is stale"
    assert not workflow_only_registry_errors(workflows), "W13 the live registry is current"
    assert not workflow_action_pin_errors(workflows), "W15 every workflow action uses one canonical 40-hex SHA"
    assert workflow_action_pin_errors({".github/workflows/a.yml": "      - uses: actions/checkout@v6\n"}), \
        "W15 unpinned tag ref is rejected"
    assert workflow_action_pin_errors({
        ".github/workflows/a.yml": "      - uses: actions/download-artifact@d3f86a106a0bac45b974a628896c90dbdf5c8093\n",
        ".github/workflows/b.yml": "      - uses: actions/download-artifact@d3f86a106a0bac45b974a628896c90dfdb5c8093\n",
    }), "W15 transposed or divergent SHA pin is rejected"
    for changed_workflows in (
        {**workflows, canary: workflows[canary].replace("  workflow_call:\n", "")},
        {**workflows, RELEASE_WORKFLOW: workflows[RELEASE_WORKFLOW].replace(
            "      require_sdk_drift: false", "      require_sdk_drift: true", 1
        )},
        {**workflows, QUALITY_WORKFLOW: workflows[QUALITY_WORKFLOW].replace(
            "if: inputs.require_sdk_drift == true", "if: always()", 1
        )},
        {**workflows, QUALITY_WORKFLOW: workflows[QUALITY_WORKFLOW].replace(
            "        type: boolean\n        default: false",
            "        type: boolean\n        default: true", 1
        )},
    ):
        assert any("SDK drift" in error for error in workflow_gate_errors(changed_workflows)), \
            "W13 SDK drift stays opt-in and non-blocking for frozen release tags"
    # W12 lock-owner table: C4 root pnpm importers exclude E2E => the reviewed
    # npm lock is its sole dependency source. A duplicate importer is rejected
    # even if release happens to install via npm today.
    pnpm_lock = (ROOT / "pnpm-lock.yaml").read_text(encoding="utf-8")
    assert not e2e_lock_owner_errors(pnpm_lock), "W12a single E2E lock owner"
    assert e2e_lock_owner_errors(pnpm_lock.replace("importers:\n", "importers:\n  e2e:\n", 1)), "W12b duplicate importer"
    quality = workflows[QUALITY_WORKFLOW]
    # W12 dependency-owner table: C1 quality already installs the exact npm
    # lock; C2 release uses that same lock once; C3 no pnpm E2E install remains.
    # W12a C1+C2+C3 => one dependency tree. W12b !C2 or !C3 => reject a
    # missing or parallel release tree before native Session tests can run.
    release = workflows[RELEASE_WORKFLOW]
    for broken in (
        release.replace("npm ci --prefix e2e", "pnpm -C e2e install --frozen-lockfile", 1),
        release.replace("npm ci --prefix e2e", "true", 1),
        release.replace("npm ci --prefix e2e", "npm ci --prefix e2e\n          npm ci --prefix e2e", 1),
    ):
        changed = dict(workflows)
        changed[RELEASE_WORKFLOW] = broken
        assert any("canonical E2E npm lock" in error for error in workflow_gate_errors(changed)), "W12b"
    # W11 cause/effect table: non-Linux portability job calls the cross-platform
    # contract once unconditionally, while quality_core owns Linux supervision.
    call = next(line for line in quality.splitlines()
                if "run: scripts/ci/check-trusted-host-portability.sh" in line)
    for broken in (
        call + " --linux-supervision",
        call + "\n" + call,
        "        if: false\n" + call,
    ):
        changed = dict(workflows)
        changed[QUALITY_WORKFLOW] = quality.replace(call, broken, 1)
        assert any("portability matrix" in error for error in workflow_gate_errors(changed)), "W11"
    changed = dict(workflows)
    changed[QUALITY_WORKFLOW] = quality.replace(
        "  trusted_host_portability:\n", "  trusted_host_portability:\n    if: false\n", 1,
    )
    assert any("portability matrix" in error for error in workflow_gate_errors(changed)), "W11 job skip"
    changed = dict(workflows)
    changed[QUALITY_WORKFLOW] = quality.replace("scripts/ci/check-trusted-host-portability.sh --linux-supervision", "true", 1)
    assert any("Linux TrustedHost supervision" in error for error in workflow_gate_errors(changed)), "W11 Linux supervision"
    # W11b: C1 one pnpm 11.6 setup follows Node; C2 it precedes npm and the
    # Rust gate on every runner. E1 the CLI build script sees the exact tool;
    # E2 absent/late/conditional/duplicate/wrong-version setup fails the check.
    # Rules P1=C1+C2=>E1; P2=!C1|!C2=>E2.
    pnpm_step = re.search(
        r"      - uses: pnpm/action-setup@[^\n]+\n        with:\n          version: 11\.6\.0\n",
        quality,
    ).group(0)
    for broken in (
        quality.replace(pnpm_step, "", 1),
        quality.replace(pnpm_step, pnpm_step.replace("        with:", "        if: runner.os != 'Windows'\n        with:"), 1),
        quality.replace(pnpm_step, pnpm_step.replace("11.6.0", "10.17.1"), 1),
        quality.replace(pnpm_step, pnpm_step + pnpm_step, 1),
        quality.replace(pnpm_step, "", 1).replace(call, call + "\n" + pnpm_step.rstrip(), 1),
    ):
        changed = dict(workflows)
        changed[QUALITY_WORKFLOW] = broken
        assert any("install one pinned pnpm" in error for error in workflow_gate_errors(changed)), "W11b"
    for broken in (
        quality.replace(" && steps.session_observations.outcome != 'skipped'", "", 1),
        quality.replace("if: always() && env.AWAKEN_BUILD_RUN_ID != ''\n        uses: actions/upload-artifact@", "if: always()\n        uses: actions/upload-artifact@", 1),
    ):
        changed = dict(workflows)
        changed[QUALITY_WORKFLOW] = broken
        assert any("portability upload step" in error for error in workflow_gate_errors(changed)), "W11c upload guard"
    # W16 whole-repo `always()` + `if-no-files-found: error` upload guard:
    # Stripping the producer guard from any stage upload, sdk-drift-canary,
    # windows-native-services, or release binary_packages upload must fail, as
    # must an undeclared step id or unpopulated env variable in any workflow.
    assert not workflow_always_upload_guard_errors(workflows), "W16 live workflows pass upload guard"
    for stage_label in ("core-static", "core-rust", "formal-kani-1", "frontend", "sandbox"):
        broken_stage = quality.replace(
            f"      - name: Retain stage {stage_label} evidence\n        if: always() && env.AWAKEN_BUILD_RUN_ID != ''",
            f"      - name: Retain stage {stage_label} evidence\n        if: always()",
            1,
        )
        assert workflow_always_upload_guard_errors({QUALITY_WORKFLOW: broken_stage}), f"W16 unguarded stage {stage_label}"
    assert workflow_always_upload_guard_errors({
        SDK_DRIFT_WORKFLOW: workflows[SDK_DRIFT_WORKFLOW].replace(
            "if: always() && (steps.typescript.outcome != 'skipped' || steps.python.outcome != 'skipped')",
            "if: always()",
            1,
        )
    }), "W16 unguarded sdk-drift-canary upload"
    assert workflow_always_upload_guard_errors({
        WINDOWS_NATIVE_WORKFLOW: workflows[WINDOWS_NATIVE_WORKFLOW].replace(
            "if: always() && steps.dependency_fetch.outcome != 'skipped'",
            "if: always()",
            1,
        )
    }), "W16 unguarded windows-native-services upload"
    assert workflow_always_upload_guard_errors({
        RELEASE_WORKFLOW: workflows[RELEASE_WORKFLOW].replace(
            " && steps.session_observations.outcome != 'skipped'",
            "",
            1,
        )
    }), "W16 platform-only guard on release upload is insufficient"
    synthetic_upload = (
        "jobs:\n"
        "  sample:\n"
        "    steps:\n"
        "      - name: Produce\n"
        "        id: prod\n"
        "        run: echo ok\n"
        "      - name: Upload\n"
        "        if: always() && steps.prod.outcome != 'skipped'\n"
        "        uses: actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02\n"
        "        with:\n"
        "          path: out/\n"
        "          if-no-files-found: error\n"
    )
    assert not workflow_always_upload_guard_errors({".github/workflows/s.yml": synthetic_upload}), "W16 valid step guard"
    assert workflow_always_upload_guard_errors({
        ".github/workflows/s.yml": synthetic_upload.replace("steps.prod.outcome != 'skipped'", "steps.missing.outcome != 'skipped'")
    }), "W16 undeclared step id rejected"
    assert workflow_always_upload_guard_errors({
        ".github/workflows/s.yml": synthetic_upload.replace("steps.prod.outcome != 'skipped'", "env.AWAKEN_BUILD_RUN_ID != ''")
    }), "W16 unpopulated env var rejected"
    assert not workflow_always_upload_guard_errors({
        ".github/workflows/s.yml": synthetic_upload.replace("if-no-files-found: error", "if-no-files-found: warn").replace(" && steps.prod.outcome != 'skipped'", "")
    }), "W16 warn mode admitted"
    assert not workflow_always_upload_guard_errors({
        ".github/workflows/s.yml": synthetic_upload.replace("        if: always() && steps.prod.outcome != 'skipped'\n", "")
    }), "W16 default success() upload admitted"
    prefix, gate_aggregate = quality.split("  quality_gate_aggregate:\n", 1)
    workflow_mutations = (
        quality.replace('test "$(git rev-parse HEAD)" = "$source_revision"', "true", 1),
        quality.replace("run: scripts/ci/check-all.sh --groups formal --formal-scope kani-1", "run: scripts/ci/check-all.sh --group rust", 1),
        quality.replace("pull_request:", "pull_request_removed:", 1),
        quality.replace("      - name: Retain exact-SHA quality evidence\n        if: always()", "      - name: Retain exact-SHA quality evidence\n        if: success()", 1),
        quality.replace("awaken-full-gate", "generic-runner", 1),
        quality.replace("cap-formal", "cap-base", 1),
        quality.replace("cap-cluster", "cap-base", 1),
        quality.replace("cap-podman", "cap-base", 1),
        quality.replace("run: scripts/ci/check-all.sh --groups formal --formal-scope kani-1", "run: scripts/ci/check-all.sh --groups formal --formal-scope kani-1 || true", 1),
        quality.replace("  quality_formal_kani_1:", "  quality_formal_kani_1:\n    if: false", 1),
        quality.replace("  quality_formal_kani_2:", "  quality_formal_kani_2:\n    if: false", 1),
        quality.replace("  quality_formal_tla_1:", "  quality_formal_tla_1:\n    if: false", 1),
        quality.replace("  quality_formal_tla_2:", "  quality_formal_tla_2:\n    if: false", 1),
        quality.replace("  quality_gate_aggregate:", "  quality_gate_aggregate:\n    if: false", 1),
    )
    for rule, mutated in enumerate(workflow_mutations, 2):
        changed = dict(workflows)
        changed[QUALITY_WORKFLOW] = mutated
        assert workflow_gate_errors(changed), f"W{rule}"
    # E1 complete staged gate + aggregator freshness record + root-preserving
    # upload/download + original proof consumer => accept. E2 remove record
    # selection/file, nest extraction, or move consumer => reject before packaging.
    for broken in (
        quality.replace("            --record-freshness\n", "", 1),
        quality.replace("            scripts/ci/gate_record.json\n", "", 1),
        quality.replace("            --receipt target/test-timings/stage-formal-kani-1.receipt.json \\\n", "", 1),
        quality.replace("            --receipt target/test-timings/stage-formal-kani-2.receipt.json \\\n", "", 1),
        quality.replace("            --receipt target/test-timings/stage-formal-tla-1.receipt.json \\\n", "", 1),
        quality.replace("            --receipt target/test-timings/stage-formal-tla-2.receipt.json \\\n", "", 1),
        quality.replace("            --formal-scope-evidence target/test-timings/formal-run-kani-1.json \\\n", "", 1),
        quality.replace("            --formal-scope-evidence target/test-timings/formal-run-kani-2.json \\\n", "", 1),
        quality.replace("            --formal-scope-evidence target/test-timings/formal-run-tla-1.json \\\n", "", 1),
        quality.replace("            --formal-scope-evidence target/test-timings/formal-run-tla-2.json \\\n", "", 1),
    ):
        changed = dict(workflows); changed[QUALITY_WORKFLOW] = broken
        assert workflow_gate_errors(changed), "E2 missing executed full-gate record"
    for broken in (
        release.replace("          path: target/quality-evidence\n", "          path: .\n", 1),
        release.replace("          path: target/quality-evidence\n", "          path: target/test-timings\n", 1),
        release.replace("AWAKEN_FORMAL_RUN_EVIDENCE: target/quality-evidence/target/test-timings/formal-run.json", "AWAKEN_FORMAL_RUN_EVIDENCE: target/test-timings/formal-run.json", 1),
    ):
        changed = dict(workflows); changed[RELEASE_WORKFLOW] = broken
        assert workflow_gate_errors(changed), "E2 artifact consumer path mismatch"
    # W10 cause/effect table: C1 exact full-quality upload exists; C2 its
    # condition is unconditional-on-result; C3 its artifact binds SHA/attempt
    # and includes both evidence owners; C4 another job also uploads evidence.
    evidence_name = "      - name: Retain exact-SHA quality evidence\n"
    before_evidence, evidence = gate_aggregate.split(evidence_name, 1)
    for condition in ("if: success()", "if: always() && false", "if: false"):
        changed = dict(workflows)
        changed[QUALITY_WORKFLOW] = prefix + "  quality_gate_aggregate:\n" + before_evidence + evidence_name + evidence.replace("if: always()", condition)
        assert workflow_gate_errors(changed), f"W10b {condition}"
    for marker in (evidence_name, "target/test-timings/", "web/test-results/", "${{ github.sha }}", "${{ github.run_id }}", "overwrite: true", "if-no-files-found: error", "actions/upload-artifact@"):
        changed = dict(workflows)
        changed[QUALITY_WORKFLOW] = prefix + "  quality_gate_aggregate:\n" + before_evidence + (evidence_name + evidence).replace(marker, "removed")
        assert workflow_gate_errors(changed), f"W10b missing {marker}"
    changed = dict(workflows)
    changed[QUALITY_WORKFLOW] = prefix.replace("if: always()", "if: success()") + "  quality_gate_aggregate:\n" + gate_aggregate
    assert not workflow_gate_errors(changed), "W10a unrelated job condition"
    duplicate = dict(workflows)
    duplicate[".github/workflows/parallel-quality.yml"] = quality
    assert workflow_gate_errors(duplicate), "W3 duplicate owner"
    assert release_gate_errors(
        check_all.replace("AWAKEN_TEST_TIMINGS_FILE", "REMOVED_TIMINGS_FILE"),
        public_api,
        check_rust,
    ), "R7 timing artifact"
    assert release_gate_errors(
        check_all
        + '\nrun static "duplicate-authority-arithmetic" '
        + 'python3 scripts/ci/check_authority_arithmetic.py\n',
        public_api,
        check_rust,
    ), "R7 authority arithmetic has one Rust-gate owner"
    assert release_gate_errors(
        check_all,
        public_api,
        check_rust.replace(
            "python3 scripts/ci/check_authority_arithmetic.py",
            "python3 scripts/ci/removed_authority_arithmetic.py",
        ),
    ), "R7 authority arithmetic cannot disappear from its Rust-gate owner"
    # Public-API toolchain decision table: C1 exact generator version and C2
    # exact dated rustdoc toolchain. E1 the release manifest is reproducible;
    # E2 either coordinate drifting is rejected before snapshots are trusted.
    # R11 C1+C2 -> E1; R12 !C1 -> E2; R13 !C2 -> E2.
    assert release_gate_errors(
        check_all,
        public_api.replace(
            'PUBLIC_API_TOOL_VERSION="0.52.0"',
            'PUBLIC_API_TOOL_VERSION="0.53.0"',
        ),
        check_rust,
    ), "R12 public API generator drift"
    assert release_gate_errors(
        check_all,
        public_api.replace(
            'PUBLIC_API_NIGHTLY="nightly-2026-07-14"',
            'PUBLIC_API_NIGHTLY="nightly"',
        ),
        check_rust,
    ), "R13 public API nightly drift"

    store_suite = (ROOT / STORE_CONFORMANCE).read_text(encoding="utf-8")
    backend_tests = {
        relative: (ROOT / relative).read_text(encoding="utf-8")
        for relative in STORE_BACKEND_TESTS
    }
    ingress_tests = (ROOT / INGRESS_CONFORMANCE).read_text(encoding="utf-8")
    shared_conformance_self_test(store_suite, backend_tests, ingress_tests)
    trusted_host_portability_self_test()


def main(argv: list[str]) -> int:
    if argv == ["--self-test"]:
        self_test()
        return 0
    if argv:
        print("usage: check_test_orchestration.py [--self-test]", file=sys.stderr)
        return 2
    errors = validate(ROOT)
    if errors:
        print("check-test-orchestration:", file=sys.stderr)
        for error in errors:
            print(f"  {error}", file=sys.stderr)
        return 1
    print("check-test-orchestration: canonical suite graph is complete")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
