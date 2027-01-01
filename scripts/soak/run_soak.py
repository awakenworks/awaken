#!/usr/bin/env python3
"""Nightly soak and chaos orchestrator for Awaken.

Executes profile-defined soak, flake-hunting, stateful property testing, and
browser chaos stages, capturing per-stage duration, exit code, and peak RSS
memory usage into `soak-report.json` and a Markdown step summary.

Pure Python 3.12+ standard library.
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import os
import resource
import shlex
import subprocess
import sys
import threading
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Callable, Mapping, Sequence

DEFAULT_REPO_ROOT = Path(__file__).resolve().parents[2]
FLAKE_HUNTER_SCRIPT = "scripts/ci/flake_hunter.py"
PLAYWRIGHT_CHAOS_SPEC = "web/e2e/async_race_chaos.spec.ts"


@dataclasses.dataclass(frozen=True)
class ProfileConfig:
    name: str
    flake_runs: int
    proptest_cases: int
    include_playwright_chaos: bool


PROFILES: dict[str, ProfileConfig] = {
    "quick": ProfileConfig(
        name="quick",
        flake_runs=5,
        proptest_cases=256,
        include_playwright_chaos=False,
    ),
    "standard": ProfileConfig(
        name="standard",
        flake_runs=20,
        proptest_cases=1000,
        include_playwright_chaos=True,
    ),
    "extended": ProfileConfig(
        name="extended",
        flake_runs=40,
        proptest_cases=2000,
        include_playwright_chaos=True,
    ),
}

ALL_STAGE_NAMES: tuple[str, ...] = (
    "managed_soak",
    "durable_soak_fairness",
    "flake_hunter",
    "proptest_quiescence",
    "playwright_chaos",
)


@dataclasses.dataclass(frozen=True)
class StageSpec:
    name: str
    description: str
    command: tuple[str, ...]
    cwd: Path
    env_overrides: dict[str, str] = dataclasses.field(default_factory=dict)

    def to_dict(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "description": self.description,
            "command": list(self.command),
            "cwd": str(self.cwd),
            "env_overrides": dict(self.env_overrides),
        }


@dataclasses.dataclass(frozen=True)
class StageOutcome:
    exit_code: int | None
    timed_out: bool
    duration_seconds: float
    peak_rss_kib: int | None
    stdout: str
    stderr: str


@dataclasses.dataclass(frozen=True)
class StageResult:
    name: str
    description: str
    status: str  # PASS | FAIL | TIMEOUT
    command: tuple[str, ...]
    cwd: str
    env_overrides: dict[str, str]
    exit_code: int | None
    timed_out: bool
    duration_seconds: float
    peak_rss_kib: int | None
    log_path: str | None = None

    def to_dict(self) -> dict[str, Any]:
        data: dict[str, Any] = {
            "name": self.name,
            "description": self.description,
            "status": self.status,
            "command": list(self.command),
            "cwd": self.cwd,
            "env_overrides": dict(self.env_overrides),
            "exit_code": self.exit_code,
            "timed_out": self.timed_out,
            "duration_seconds": round(self.duration_seconds, 4),
            "peak_rss_kib": self.peak_rss_kib,
            "peak_rss_mib": round(self.peak_rss_kib / 1024.0, 2) if self.peak_rss_kib is not None else None,
        }
        if self.log_path:
            data["log_path"] = self.log_path
        return data


StageRunner = Callable[[StageSpec, float, Mapping[str, str] | None], StageOutcome]


def _read_proc_status_rss_kib(pid: int) -> int | None:
    """Read VmRSS (or VmHWM) in KiB from /proc/<pid>/status on Linux."""
    status_path = Path(f"/proc/{pid}/status")
    try:
        text = status_path.read_text(encoding="utf-8", errors="ignore")
    except OSError:
        return None
    vm_rss: int | None = None
    vm_hwm: int | None = None
    for line in text.splitlines():
        if line.startswith("VmRSS:"):
            parts = line.split()
            if len(parts) >= 2 and parts[1].isdigit():
                vm_rss = int(parts[1])
        elif line.startswith("VmHWM:"):
            parts = line.split()
            if len(parts) >= 2 and parts[1].isdigit():
                vm_hwm = int(parts[1])
    if vm_rss is not None:
        return vm_rss
    return vm_hwm


def _proc_child_pids(pid: int) -> list[int]:
    children: list[int] = []
    task_dir = Path(f"/proc/{pid}/task")
    try:
        for entry in task_dir.iterdir():
            child_file = entry / "children"
            try:
                raw = child_file.read_text(encoding="utf-8", errors="ignore")
            except OSError:
                continue
            for token in raw.split():
                if token.isdigit():
                    children.append(int(token))
    except OSError:
        return []
    return children


def sample_process_tree_rss_kib(root_pid: int) -> int | None:
    """Sum VmRSS across root_pid and its descendant processes via /proc."""
    if not Path("/proc").is_dir():
        return None
    visited: set[int] = set()
    queue = [root_pid]
    total = 0
    found_any = False
    while queue:
        pid = queue.pop()
        if pid in visited:
            continue
        visited.add(pid)
        rss = _read_proc_status_rss_kib(pid)
        if rss is not None:
            total += rss
            found_any = True
        queue.extend(_proc_child_pids(pid))
    return total if found_any else None


def sample_process_tree_fd_and_pid_counts(root_pid: int) -> tuple[int, int] | None:
    """Return (total_open_fds, process_count) across root_pid's process tree on Linux."""
    if not Path("/proc").is_dir():
        return None
    visited: set[int] = set()
    queue = [root_pid]
    total_fds = 0
    while queue:
        pid = queue.pop()
        if pid in visited:
            continue
        visited.add(pid)
        fd_dir = Path(f"/proc/{pid}/fd")
        try:
            total_fds += sum(1 for _ in fd_dir.iterdir())
        except OSError:
            pass
        queue.extend(_proc_child_pids(pid))
    return (total_fds, len(visited)) if visited else None


def _children_maxrss_kib() -> int:
    raw = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
    if sys.platform == "darwin":
        return int(raw // 1024)
    return int(raw)


def default_stage_runner(
    spec: StageSpec,
    timeout_seconds: float,
    base_env: Mapping[str, str] | None = None,
) -> StageOutcome:
    env = dict(os.environ if base_env is None else base_env)
    env.update(spec.env_overrides)

    started = time.monotonic()
    rusage_before = _children_maxrss_kib()

    proc = subprocess.Popen(
        list(spec.command),
        cwd=str(spec.cwd),
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )

    stdout_chunks: list[str] = []
    stderr_chunks: list[str] = []

    def _drain(stream: Any, sink: list[str]) -> None:
        if stream is None:
            return
        try:
            sink.append(stream.read())
        finally:
            try:
                stream.close()
            except OSError:
                pass

    t_out = threading.Thread(target=_drain, args=(proc.stdout, stdout_chunks), daemon=True)
    t_err = threading.Thread(target=_drain, args=(proc.stderr, stderr_chunks), daemon=True)
    t_out.start()
    t_err.start()

    peak_rss_kib: int | None = None
    timed_out = False
    deadline = started + timeout_seconds

    while proc.poll() is None:
        sample = sample_process_tree_rss_kib(proc.pid)
        if sample is not None:
            peak_rss_kib = sample if peak_rss_kib is None else max(peak_rss_kib, sample)
        if time.monotonic() >= deadline:
            timed_out = True
            proc.kill()
            break
        time.sleep(0.2)

    proc.wait()
    t_out.join(timeout=5.0)
    t_err.join(timeout=5.0)

    elapsed = time.monotonic() - started
    rusage_after = _children_maxrss_kib()
    if peak_rss_kib is None and rusage_after > 0:
        peak_rss_kib = rusage_after if rusage_after >= rusage_before else rusage_before

    return StageOutcome(
        exit_code=None if timed_out else proc.returncode,
        timed_out=timed_out,
        duration_seconds=elapsed,
        peak_rss_kib=peak_rss_kib,
        stdout="".join(stdout_chunks),
        stderr="".join(stderr_chunks),
    )


def parse_stage_filter(raw_stages: Sequence[str] | None) -> list[str] | None:
    if not raw_stages:
        return None
    selected: list[str] = []
    seen: set[str] = set()
    for item in raw_stages:
        for token in item.split(","):
            name = token.strip()
            if not name:
                continue
            if name not in ALL_STAGE_NAMES:
                available = ", ".join(ALL_STAGE_NAMES)
                raise ValueError(f"Unknown stage '{name}' (available: {available})")
            if name not in seen:
                selected.append(name)
                seen.add(name)
    return selected or None


def build_soak_plan(
    profile_name: str,
    *,
    repo_root: Path = DEFAULT_REPO_ROOT,
    artifact_dir: Path | None = None,
    flake_runs: int | None = None,
    proptest_cases: int | None = None,
    stage_filter: Sequence[str] | None = None,
    python_executable: str = sys.executable or "python3",
) -> tuple[list[StageSpec], dict[str, Any]]:
    if profile_name not in PROFILES:
        raise ValueError(f"Unknown profile '{profile_name}' (available: {', '.join(sorted(PROFILES))})")
    cfg = PROFILES[profile_name]

    effective_flake_runs = cfg.flake_runs if flake_runs is None else flake_runs
    effective_proptest_cases = cfg.proptest_cases if proptest_cases is None else proptest_cases
    if effective_flake_runs < 1:
        raise ValueError("--flake-runs must be >= 1")
    if effective_proptest_cases < 1:
        raise ValueError("--proptest-cases must be >= 1")

    root = repo_root.resolve()
    e2e_dir = root / "e2e"
    resolved_artifact_dir = (
        artifact_dir.resolve()
        if artifact_dir is not None and artifact_dir.is_absolute()
        else (root / (artifact_dir or Path("target/soak-reports"))).resolve()
    )
    flake_artifact_dir = resolved_artifact_dir / "flake-hunter"

    all_specs: dict[str, StageSpec] = {
        "managed_soak": StageSpec(
            name="managed_soak",
            description="Managed session sustained soak test (e2e/managed_soak_e2e.mjs)",
            command=("node", "managed_soak_e2e.mjs"),
            cwd=e2e_dir,
        ),
        "durable_soak_fairness": StageSpec(
            name="durable_soak_fairness",
            description="Durable scheduler soak & fairness test (e2e/durable_soak_fairness_e2e.mjs)",
            command=("node", "durable_soak_fairness_e2e.mjs"),
            cwd=e2e_dir,
        ),
        "flake_hunter": StageSpec(
            name="flake_hunter",
            description=f"Race-prone E2E flake stress ({effective_flake_runs} runs/target)",
            command=(
                python_executable,
                FLAKE_HUNTER_SCRIPT,
                "--preset",
                "race-prone",
                "--runs",
                str(effective_flake_runs),
                "--artifact-dir",
                str(flake_artifact_dir),
            ),
            cwd=root,
        ),
        "proptest_quiescence": StageSpec(
            name="proptest_quiescence",
            description=f"Dispatch stateful quiescence property tests (PROPTEST_CASES={effective_proptest_cases})",
            command=("cargo", "test", "-p", "awaken-dispatch-execution", "stateful_quiescence"),
            cwd=root,
            env_overrides={"PROPTEST_CASES": str(effective_proptest_cases)},
        ),
        "playwright_chaos": StageSpec(
            name="playwright_chaos",
            description=f"Playwright async race chaos spec ({PLAYWRIGHT_CHAOS_SPEC})",
            command=(
                "pnpm",
                "--dir",
                "web",
                "exec",
                "playwright",
                "test",
                "e2e/async_race_chaos.spec.ts",
                "--project=chromium",
            ),
            cwd=root,
        ),
    }

    default_order = [
        "managed_soak",
        "durable_soak_fairness",
        "flake_hunter",
        "proptest_quiescence",
    ]
    if cfg.include_playwright_chaos:
        default_order.append("playwright_chaos")

    filtered = parse_stage_filter(stage_filter)
    selected_names = filtered if filtered is not None else default_order
    plan = [all_specs[name] for name in selected_names]
    meta = {
        "profile": cfg.name,
        "flake_runs": effective_flake_runs,
        "proptest_cases": effective_proptest_cases,
        "artifact_dir": str(resolved_artifact_dir),
    }
    return plan, meta


def _write_stage_log(artifact_dir: Path, spec: StageSpec, outcome: StageOutcome, status: str) -> Path:
    logs_dir = artifact_dir / "logs"
    logs_dir.mkdir(parents=True, exist_ok=True)
    log_path = logs_dir / f"{spec.name}.log"
    lines = [
        f"stage: {spec.name}",
        f"description: {spec.description}",
        f"status: {status}",
        f"exit_code: {outcome.exit_code}",
        f"timed_out: {outcome.timed_out}",
        f"duration_seconds: {outcome.duration_seconds:.4f}",
        f"peak_rss_kib: {outcome.peak_rss_kib}",
        f"cwd: {spec.cwd}",
        f"env_overrides: {json.dumps(spec.env_overrides, sort_keys=True)}",
        f"command: {shlex.join(spec.command)}",
        "",
        "=== STDOUT ===",
        outcome.stdout.rstrip("\n"),
        "",
        "=== STDERR ===",
        outcome.stderr.rstrip("\n"),
        "",
    ]
    log_path.write_text("\n".join(lines), encoding="utf-8")
    return log_path


def render_markdown_summary(report: Mapping[str, Any]) -> str:
    verdict = "PASS" if report["passed"] else "FAIL"
    peak_mib = (
        f"{report['peak_rss_kib'] / 1024.0:.1f} MiB"
        if report.get("peak_rss_kib") is not None
        else "n/a"
    )
    lines = [
        f"## Awaken Nightly Soak & Chaos Summary ({verdict})",
        "",
        f"- **Profile**: `{report['profile']}`",
        f"- **Flake runs/target**: `{report['flake_runs']}`",
        f"- **PROPTEST_CASES**: `{report['proptest_cases']}`",
        f"- **Total duration**: `{report['total_duration_seconds']:.2f}s`",
        f"- **Peak RSS**: `{peak_mib}`",
        f"- **Stages passed**: `{report['passed_count']}/{report['stage_count']}`",
        "",
        "| Stage | Status | Exit | Duration | Peak RSS |",
        "| --- | --- | --- | --- | --- |",
    ]
    for stage in report["stages"]:
        rss_str = f"{stage['peak_rss_mib']:.1f} MiB" if stage.get("peak_rss_mib") is not None else "n/a"
        exit_str = "timeout" if stage["timed_out"] else str(stage["exit_code"])
        lines.append(
            f"| `{stage['name']}` | **{stage['status']}** | `{exit_str}` "
            f"| `{stage['duration_seconds']:.2f}s` | `{rss_str}` |"
        )
    lines.append("")
    return "\n".join(lines)


def execute_soak(
    plan: Sequence[StageSpec],
    meta: Mapping[str, Any],
    *,
    stage_timeout_seconds: float = 3600.0,
    fail_fast: bool = False,
    markdown_summary_path: Path | None = None,
    runner: StageRunner = default_stage_runner,
    base_env: Mapping[str, str] | None = None,
) -> dict[str, Any]:
    artifact_dir = Path(meta["artifact_dir"])
    artifact_dir.mkdir(parents=True, exist_ok=True)

    started_at = datetime.now(timezone.utc)
    wall_start = time.monotonic()
    stage_results: list[StageResult] = []

    for spec in plan:
        outcome = runner(spec, stage_timeout_seconds, base_env)
        if outcome.timed_out:
            status = "TIMEOUT"
        elif outcome.exit_code == 0:
            status = "PASS"
        else:
            status = "FAIL"

        log_path = _write_stage_log(artifact_dir, spec, outcome, status)
        stage_results.append(
            StageResult(
                name=spec.name,
                description=spec.description,
                status=status,
                command=spec.command,
                cwd=str(spec.cwd),
                env_overrides=dict(spec.env_overrides),
                exit_code=outcome.exit_code,
                timed_out=outcome.timed_out,
                duration_seconds=outcome.duration_seconds,
                peak_rss_kib=outcome.peak_rss_kib,
                log_path=str(log_path),
            )
        )
        if fail_fast and status != "PASS":
            break

    total_wall = time.monotonic() - wall_start
    finished_at = datetime.now(timezone.utc)

    rss_values = [r.peak_rss_kib for r in stage_results if r.peak_rss_kib is not None]
    peak_rss_kib = max(rss_values) if rss_values else None
    passed_count = sum(1 for r in stage_results if r.status == "PASS")
    failed_count = sum(1 for r in stage_results if r.status != "PASS")
    all_passed = failed_count == 0 and len(stage_results) == len(plan)

    report: dict[str, Any] = {
        "profile": meta["profile"],
        "flake_runs": meta["flake_runs"],
        "proptest_cases": meta["proptest_cases"],
        "passed": all_passed,
        "started_at_utc": started_at.isoformat(),
        "finished_at_utc": finished_at.isoformat(),
        "total_duration_seconds": round(total_wall, 4),
        "peak_rss_kib": peak_rss_kib,
        "peak_rss_mib": round(peak_rss_kib / 1024.0, 2) if peak_rss_kib is not None else None,
        "stage_count": len(plan),
        "executed_count": len(stage_results),
        "passed_count": passed_count,
        "failed_count": failed_count,
        "artifact_dir": str(artifact_dir),
        "stages": [r.to_dict() for r in stage_results],
    }

    report_file = artifact_dir / "soak-report.json"
    report_file.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    report["report_path"] = str(report_file)

    markdown = render_markdown_summary(report)
    default_md = artifact_dir / "soak-summary.md"
    default_md.write_text(markdown, encoding="utf-8")
    report["markdown_summary_path"] = str(default_md)

    if markdown_summary_path is not None:
        markdown_summary_path.parent.mkdir(parents=True, exist_ok=True)
        mode = "a" if markdown_summary_path.exists() and markdown_summary_path.stat().st_size > 0 else "w"
        with markdown_summary_path.open(mode, encoding="utf-8") as handle:
            if mode == "a":
                handle.write("\n")
            handle.write(markdown)

    return report


def format_dry_run(plan: Sequence[StageSpec], meta: Mapping[str, Any]) -> str:
    lines = [
        "Awaken Soak Plan (dry-run)",
        f"  profile       : {meta['profile']}",
        f"  flake_runs    : {meta['flake_runs']}",
        f"  proptest_cases: {meta['proptest_cases']}",
        f"  artifact_dir  : {meta['artifact_dir']}",
        f"  stages ({len(plan)}):",
    ]
    for spec in plan:
        env_part = (
            " " + " ".join(f"{k}={shlex.quote(v)}" for k, v in sorted(spec.env_overrides.items()))
            if spec.env_overrides
            else ""
        )
        lines.append(f"    - {spec.name}: {spec.description}")
        lines.append(f"        cwd: {spec.cwd}")
        lines.append(f"        cmd:{env_part} {shlex.join(spec.command)}")
    return "\n".join(lines)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument(
        "--profile",
        choices=sorted(PROFILES),
        default="standard",
        help="Soak execution profile (default: standard).",
    )
    parser.add_argument(
        "--stages",
        action="append",
        default=[],
        help="Optional comma-separated or repeatable stage name filter "
        f"(available: {', '.join(ALL_STAGE_NAMES)}).",
    )
    parser.add_argument(
        "--flake-runs",
        type=int,
        default=None,
        help="Override flake_hunter iterations per target.",
    )
    parser.add_argument(
        "--proptest-cases",
        type=int,
        default=None,
        help="Override PROPTEST_CASES for stateful_quiescence.",
    )
    parser.add_argument(
        "--artifact-dir",
        type=Path,
        default=Path("target/soak-reports"),
        help="Directory for soak-report.json, logs, and summary (default: target/soak-reports).",
    )
    parser.add_argument(
        "--markdown-summary",
        type=Path,
        default=None,
        help="Write (or append) Markdown step summary to this path (e.g. $GITHUB_STEP_SUMMARY).",
    )
    parser.add_argument(
        "--stage-timeout-seconds",
        type=float,
        default=3600.0,
        help="Per-stage execution timeout in seconds (default: 3600).",
    )
    parser.add_argument(
        "--fail-fast",
        action="store_true",
        help="Stop executing remaining stages after the first failing stage.",
    )
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=DEFAULT_REPO_ROOT,
        help="Repository root directory.",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print resolved soak plan without executing stages or writing artifacts.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        dest="as_json",
        help="Emit machine-readable JSON output.",
    )
    return parser


def main(
    argv: list[str] | None = None,
    *,
    runner: StageRunner = default_stage_runner,
) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    if args.stage_timeout_seconds <= 0:
        parser.error("--stage-timeout-seconds must be > 0")

    try:
        plan, meta = build_soak_plan(
            args.profile,
            repo_root=args.repo_root,
            artifact_dir=args.artifact_dir,
            flake_runs=args.flake_runs,
            proptest_cases=args.proptest_cases,
            stage_filter=args.stages or None,
        )
    except ValueError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2

    if args.dry_run:
        if args.as_json:
            payload = {
                "dry_run": True,
                **meta,
                "stages": [spec.to_dict() for spec in plan],
            }
            print(json.dumps(payload, indent=2))
        else:
            print(format_dry_run(plan, meta))
        return 0

    report = execute_soak(
        plan,
        meta,
        stage_timeout_seconds=args.stage_timeout_seconds,
        fail_fast=args.fail_fast,
        markdown_summary_path=args.markdown_summary,
        runner=runner,
    )

    if args.as_json:
        print(json.dumps(report, indent=2))
    else:
        print(render_markdown_summary(report))
        print(f"Report written to: {report['report_path']}")
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
