#!/usr/bin/env python3
"""Repeatable stress runner for race-prone Awaken E2E tests.

Executes one or more E2E test scripts (or a named preset) for N iterations with
optional concurrency, bounded per-run timeouts, failure log capture, and JSON
summary reporting. Exits 0 only when 100% of requested iterations pass.

Pure Python 3.12+ standard library.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import dataclasses
import json
import math
import os
import re
import shlex
import subprocess
import sys
import threading
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Callable, Mapping, Sequence

DEFAULT_REPO_ROOT = Path(__file__).resolve().parents[2]

PRESETS: dict[str, tuple[str, ...]] = {
    "race-prone": (
        "e2e/v1_release_candidate_coverage_e2e.mjs",
        "e2e/credential_materialization_worker_e2e.ts",
        "e2e/managed_concurrency_e2e.mjs",
        "e2e/managed_native_acp_runtime_matrix_e2e.mjs",
    ),
}

JS_EXTENSIONS = frozenset({"mjs", "js", "cjs"})
TS_EXTENSIONS = frozenset({"ts", "mts"})


@dataclasses.dataclass(frozen=True)
class TargetPlan:
    target: str
    resolved_path: Path
    command: tuple[str, ...]
    cwd: Path

    def to_dict(self) -> dict[str, Any]:
        return {
            "target": self.target,
            "resolved_path": str(self.resolved_path),
            "command": list(self.command),
            "cwd": str(self.cwd),
        }


@dataclasses.dataclass(frozen=True)
class CommandOutcome:
    exit_code: int | None
    timed_out: bool
    duration_seconds: float
    stdout: str
    stderr: str


@dataclasses.dataclass(frozen=True)
class IterationResult:
    target: str
    iteration: int
    status: str  # PASS | FAIL | TIMEOUT
    exit_code: int | None
    timed_out: bool
    duration_seconds: float
    stdout: str = ""
    stderr: str = ""
    log_path: str | None = None

    def to_dict(self) -> dict[str, Any]:
        data: dict[str, Any] = {
            "iteration": self.iteration,
            "status": self.status,
            "exit_code": self.exit_code,
            "timed_out": self.timed_out,
            "duration_seconds": round(self.duration_seconds, 4),
        }
        if self.log_path:
            data["log_path"] = self.log_path
        return data


CommandRunner = Callable[[Sequence[str], Path, float, Mapping[str, str] | None], CommandOutcome]


def _decode_stream(data: bytes | str | None) -> str:
    if data is None:
        return ""
    if isinstance(data, bytes):
        return data.decode("utf-8", errors="replace")
    return data


def default_command_runner(
    command: Sequence[str],
    cwd: Path,
    timeout_seconds: float,
    env: Mapping[str, str] | None = None,
) -> CommandOutcome:
    started = time.monotonic()
    try:
        proc = subprocess.run(
            list(command),
            cwd=str(cwd),
            capture_output=True,
            text=True,
            timeout=timeout_seconds,
            check=False,
            env=dict(env) if env is not None else None,
        )
        elapsed = time.monotonic() - started
        return CommandOutcome(
            exit_code=proc.returncode,
            timed_out=False,
            duration_seconds=elapsed,
            stdout=proc.stdout or "",
            stderr=proc.stderr or "",
        )
    except subprocess.TimeoutExpired as exc:
        elapsed = time.monotonic() - started
        return CommandOutcome(
            exit_code=None,
            timed_out=True,
            duration_seconds=elapsed,
            stdout=_decode_stream(exc.stdout),
            stderr=_decode_stream(exc.stderr),
        )


def _find_local_tsx(cwd: Path, repo_root: Path) -> Path | None:
    bin_names = ("tsx.cmd", "tsx") if os.name == "nt" else ("tsx",)
    search_roots = (cwd, repo_root / "e2e", repo_root)
    seen: set[Path] = set()
    for base in search_roots:
        resolved_base = base.resolve(strict=False)
        if resolved_base in seen:
            continue
        seen.add(resolved_base)
        for bin_name in bin_names:
            candidate = resolved_base / "node_modules" / ".bin" / bin_name
            if candidate.is_file() and (os.name == "nt" or os.access(candidate, os.X_OK)):
                return candidate
    return None


def resolve_targets(
    preset: str | None,
    explicit_targets: Sequence[str],
) -> list[str]:
    ordered: list[str] = []
    seen: set[str] = set()

    if preset is not None:
        if preset not in PRESETS:
            available = ", ".join(sorted(PRESETS))
            raise ValueError(f"Unknown preset '{preset}' (available: {available})")
        for item in PRESETS[preset]:
            if item not in seen:
                ordered.append(item)
                seen.add(item)

    for raw in explicit_targets:
        cleaned = raw.strip()
        if not cleaned:
            continue
        if cleaned not in seen:
            ordered.append(cleaned)
            seen.add(cleaned)

    if not ordered:
        raise ValueError("Specify at least one target via --preset or --target")
    return ordered


def build_target_plan(
    target: str,
    repo_root: Path,
    *,
    require_exists: bool = True,
) -> TargetPlan:
    root = repo_root.resolve()
    raw_path = Path(target)
    resolved = raw_path.resolve() if raw_path.is_absolute() else (root / raw_path).resolve()

    if require_exists and not resolved.is_file():
        raise FileNotFoundError(f"Target test file not found: {target} (resolved: {resolved})")

    e2e_dir = (root / "e2e").resolve()
    try:
        rel_e2e = resolved.relative_to(e2e_dir)
        cwd = e2e_dir
        script_arg = rel_e2e.as_posix()
    except ValueError:
        cwd = root
        try:
            script_arg = resolved.relative_to(root).as_posix()
        except ValueError:
            script_arg = str(resolved)

    suffix = resolved.suffix.lower()
    ext = suffix.lstrip(".")
    if ext in JS_EXTENSIONS:
        command: tuple[str, ...] = ("node", script_arg)
    elif ext in TS_EXTENSIONS:
        local_tsx = _find_local_tsx(cwd, root)
        if local_tsx is not None:
            try:
                tsx_cmd = f"./{local_tsx.relative_to(cwd).as_posix()}"
            except ValueError:
                tsx_cmd = str(local_tsx)
            command = (tsx_cmd, script_arg)
        else:
            command = ("npx", "tsx", script_arg)
    else:
        supported = sorted(f".{item}" for item in (JS_EXTENSIONS | TS_EXTENSIONS))
        raise ValueError(
            f"Unsupported target extension '{suffix}' for '{target}' "
            f"(supported: {supported})"
        )

    display_target = target
    try:
        display_target = resolved.relative_to(root).as_posix()
    except ValueError:
        pass

    return TargetPlan(
        target=display_target,
        resolved_path=resolved,
        command=command,
        cwd=cwd,
    )


def percentile(sorted_values: Sequence[float], fraction: float) -> float:
    if not sorted_values:
        raise ValueError("percentile requires a non-empty sequence")
    if len(sorted_values) == 1:
        return sorted_values[0]
    pos = (len(sorted_values) - 1) * fraction
    lower = math.floor(pos)
    upper = math.ceil(pos)
    if lower == upper:
        return sorted_values[lower]
    weight = pos - lower
    return sorted_values[lower] * (1.0 - weight) + sorted_values[upper] * weight


def compute_duration_stats(durations: Sequence[float]) -> dict[str, float | None]:
    if not durations:
        return {"min": None, "p50": None, "p95": None, "max": None, "mean": None}
    ordered = sorted(durations)
    return {
        "min": round(ordered[0], 4),
        "p50": round(percentile(ordered, 0.50), 4),
        "p95": round(percentile(ordered, 0.95), 4),
        "max": round(ordered[-1], 4),
        "mean": round(sum(ordered) / len(ordered), 4),
    }


def _safe_filename(target: str) -> str:
    return re.sub(r"[^A-Za-z0-9_.-]+", "_", target).strip("_") or "target"


def write_failure_log(
    artifact_dir: Path,
    plan: TargetPlan,
    result: IterationResult,
) -> Path:
    failures_dir = artifact_dir / "failures"
    failures_dir.mkdir(parents=True, exist_ok=True)
    log_file = failures_dir / f"{_safe_filename(plan.target)}__run_{result.iteration:03d}.log"
    header = [
        f"target: {plan.target}",
        f"iteration: {result.iteration}",
        f"status: {result.status}",
        f"exit_code: {result.exit_code}",
        f"timed_out: {result.timed_out}",
        f"duration_seconds: {result.duration_seconds:.4f}",
        f"cwd: {plan.cwd}",
        f"command: {shlex.join(plan.command)}",
        "",
        "=== STDOUT ===",
        result.stdout.rstrip("\n"),
        "",
        "=== STDERR ===",
        result.stderr.rstrip("\n"),
        "",
    ]
    log_file.write_text("\n".join(header), encoding="utf-8")
    return log_file


def execute_hunt(
    plans: Sequence[TargetPlan],
    *,
    runs: int = 30,
    parallel: int = 1,
    timeout_seconds: float = 300.0,
    stop_on_first_failure: bool = False,
    artifact_dir: Path | None = None,
    runner: CommandRunner = default_command_runner,
    env: Mapping[str, str] | None = None,
) -> dict[str, Any]:
    if runs < 1:
        raise ValueError("--runs must be >= 1")
    if parallel < 1:
        raise ValueError("--parallel must be >= 1")
    if timeout_seconds <= 0:
        raise ValueError("--timeout-seconds must be > 0")

    started_at = datetime.now(timezone.utc)
    wall_start = time.monotonic()

    results_by_target: dict[str, list[IterationResult]] = {plan.target: [] for plan in plans}
    lock = threading.Lock()
    stop_event = threading.Event()

    def run_work_item(plan: TargetPlan, iteration: int) -> IterationResult | None:
        if stop_on_first_failure and stop_event.is_set():
            return None
        outcome = runner(plan.command, plan.cwd, timeout_seconds, env)
        if outcome.timed_out:
            status = "TIMEOUT"
        elif outcome.exit_code == 0:
            status = "PASS"
        else:
            status = "FAIL"

        log_path: str | None = None
        prelim = IterationResult(
            target=plan.target,
            iteration=iteration,
            status=status,
            exit_code=outcome.exit_code,
            timed_out=outcome.timed_out,
            duration_seconds=outcome.duration_seconds,
            stdout=outcome.stdout,
            stderr=outcome.stderr,
        )
        if status != "PASS":
            if artifact_dir is not None:
                written = write_failure_log(artifact_dir, plan, prelim)
                log_path = str(written)
            if stop_on_first_failure:
                stop_event.set()

        final_result = dataclasses.replace(prelim, log_path=log_path)
        with lock:
            results_by_target[plan.target].append(final_result)
        return final_result

    work_items = [(plan, idx) for plan in plans for idx in range(1, runs + 1)]

    if parallel == 1:
        for plan, idx in work_items:
            if stop_on_first_failure and stop_event.is_set():
                break
            run_work_item(plan, idx)
    else:
        with concurrent.futures.ThreadPoolExecutor(max_workers=parallel) as executor:
            futures: list[concurrent.futures.Future[IterationResult | None]] = []
            for plan, idx in work_items:
                if stop_on_first_failure and stop_event.is_set():
                    break
                futures.append(executor.submit(run_work_item, plan, idx))
            for fut in concurrent.futures.as_completed(futures):
                fut.result()
                if stop_on_first_failure and stop_event.is_set():
                    for pending in futures:
                        pending.cancel()

    total_wall = time.monotonic() - wall_start
    finished_at = datetime.now(timezone.utc)

    target_summaries: list[dict[str, Any]] = []
    total_executed = 0
    total_passed = 0
    total_failed = 0
    total_timed_out = 0
    all_durations: list[float] = []

    for plan in plans:
        iters = sorted(results_by_target[plan.target], key=lambda item: item.iteration)
        executed = len(iters)
        passed = sum(1 for item in iters if item.status == "PASS")
        timed_out = sum(1 for item in iters if item.status == "TIMEOUT")
        failed = sum(1 for item in iters if item.status != "PASS")
        durations = [item.duration_seconds for item in iters]
        flake_rate = round(failed / executed, 6) if executed > 0 else 0.0
        failure_logs = [item.log_path for item in iters if item.log_path]

        total_executed += executed
        total_passed += passed
        total_failed += failed
        total_timed_out += timed_out
        all_durations.extend(durations)

        target_summaries.append(
            {
                "target": plan.target,
                "command": list(plan.command),
                "cwd": str(plan.cwd),
                "runs_requested": runs,
                "executed": executed,
                "passed": passed,
                "failed": failed,
                "timed_out": timed_out,
                "flake_rate": flake_rate,
                "durations_seconds": compute_duration_stats(durations),
                "failure_logs": failure_logs,
                "iterations": [item.to_dict() for item in iters],
            }
        )

    total_requested = len(plans) * runs
    overall_flake_rate = round(total_failed / total_executed, 6) if total_executed > 0 else 0.0
    all_passed = (
        total_failed == 0
        and total_timed_out == 0
        and total_executed == total_requested
    )

    summary: dict[str, Any] = {
        "passed": all_passed,
        "started_at_utc": started_at.isoformat(),
        "finished_at_utc": finished_at.isoformat(),
        "wall_duration_seconds": round(total_wall, 4),
        "runs_requested": runs,
        "parallel": parallel,
        "timeout_seconds": timeout_seconds,
        "stop_on_first_failure": stop_on_first_failure,
        "stopped_early": stop_event.is_set(),
        "total_requested": total_requested,
        "total_executed": total_executed,
        "total_passed": total_passed,
        "total_failed": total_failed,
        "total_timed_out": total_timed_out,
        "overall_flake_rate": overall_flake_rate,
        "durations_seconds": compute_duration_stats(all_durations),
        "targets": target_summaries,
    }

    if artifact_dir is not None:
        artifact_dir.mkdir(parents=True, exist_ok=True)
        summary_file = artifact_dir / "summary.json"
        summary_file.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
        summary["summary_path"] = str(summary_file)

    return summary


def format_dry_run(
    plans: Sequence[TargetPlan],
    *,
    preset: str | None,
    runs: int,
    parallel: int,
    timeout_seconds: float,
    stop_on_first_failure: bool,
    artifact_dir: Path | None,
) -> str:
    lines = [
        "Flake Hunter Plan (dry-run)",
        f"  preset               : {preset or 'none'}",
        f"  runs_per_target      : {runs}",
        f"  parallel             : {parallel}",
        f"  timeout_seconds      : {timeout_seconds}",
        f"  stop_on_first_failure: {stop_on_first_failure}",
        f"  artifact_dir         : {artifact_dir if artifact_dir is not None else 'none'}",
        f"  total_iterations     : {len(plans) * runs}",
        "  targets:",
    ]
    for plan in plans:
        lines.append(f"    - {plan.target}")
        lines.append(f"        cwd: {plan.cwd}")
        lines.append(f"        cmd: {shlex.join(plan.command)}")
    return "\n".join(lines)


def format_summary(summary: Mapping[str, Any]) -> str:
    verdict = "PASS" if summary["passed"] else "FAIL"
    lines = [
        f"Flake Hunter Result: {verdict}",
        f"  executed : {summary['total_executed']}/{summary['total_requested']} "
        f"(passed={summary['total_passed']}, failed={summary['total_failed']}, "
        f"timed_out={summary['total_timed_out']}, flake_rate={summary['overall_flake_rate']:.2%})",
        f"  wall_time: {summary['wall_duration_seconds']:.2f}s",
    ]
    if summary.get("summary_path"):
        lines.append(f"  summary  : {summary['summary_path']}")
    for entry in summary["targets"]:
        stats = entry["durations_seconds"]
        dur_text = (
            f"min={stats['min']:.2f}s p50={stats['p50']:.2f}s "
            f"p95={stats['p95']:.2f}s max={stats['max']:.2f}s"
            if stats["min"] is not None
            else "no runs"
        )
        status_tag = "PASS" if entry["failed"] == 0 and entry["executed"] == entry["runs_requested"] else "FAIL"
        lines.append(
            f"  [{status_tag}] {entry['target']}: "
            f"{entry['passed']}/{entry['executed']} passed "
            f"(failed={entry['failed']}, timeout={entry['timed_out']}, "
            f"flake={entry['flake_rate']:.2%}) [{dur_text}]"
        )
        for log_path in entry["failure_logs"]:
            lines.append(f"         failure log: {log_path}")
    return "\n".join(lines)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description=__doc__,
        allow_abbrev=False,
    )
    parser.add_argument(
        "--preset",
        choices=sorted(PRESETS),
        help="Built-in target preset to stress test (e.g. race-prone).",
    )
    parser.add_argument(
        "--target",
        action="append",
        default=[],
        help="Explicit E2E test file path (repeatable; .mjs -> node, .ts -> tsx).",
    )
    parser.add_argument(
        "--runs",
        type=int,
        default=30,
        help="Iterations to run per target (default: 30).",
    )
    parser.add_argument(
        "--parallel",
        type=int,
        default=1,
        help="Maximum concurrent test iterations (default: 1).",
    )
    parser.add_argument(
        "--timeout-seconds",
        type=float,
        default=300.0,
        help="Per-iteration timeout in seconds (default: 300).",
    )
    parser.add_argument(
        "--stop-on-first-failure",
        action="store_true",
        help="Stop launching remaining iterations after the first failure or timeout.",
    )
    parser.add_argument(
        "--artifact-dir",
        type=Path,
        default=None,
        help="Directory to write summary.json and per-failure stdout/stderr logs.",
    )
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=DEFAULT_REPO_ROOT,
        help="Repository root directory (defaults to the checkout containing this script).",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print the resolved execution plan without executing any tests.",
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
    runner: CommandRunner = default_command_runner,
) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    if args.runs < 1:
        parser.error("--runs must be >= 1")
    if args.parallel < 1:
        parser.error("--parallel must be >= 1")
    if args.timeout_seconds <= 0:
        parser.error("--timeout-seconds must be > 0")

    try:
        targets = resolve_targets(args.preset, args.target)
        plans = [build_target_plan(t, args.repo_root) for t in targets]
    except (ValueError, FileNotFoundError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2

    if args.dry_run:
        if args.as_json:
            payload = {
                "dry_run": True,
                "preset": args.preset,
                "runs_per_target": args.runs,
                "parallel": args.parallel,
                "timeout_seconds": args.timeout_seconds,
                "stop_on_first_failure": args.stop_on_first_failure,
                "artifact_dir": str(args.artifact_dir) if args.artifact_dir is not None else None,
                "targets": [plan.to_dict() for plan in plans],
            }
            print(json.dumps(payload, indent=2))
        else:
            print(
                format_dry_run(
                    plans,
                    preset=args.preset,
                    runs=args.runs,
                    parallel=args.parallel,
                    timeout_seconds=args.timeout_seconds,
                    stop_on_first_failure=args.stop_on_first_failure,
                    artifact_dir=args.artifact_dir,
                )
            )
        return 0

    summary = execute_hunt(
        plans,
        runs=args.runs,
        parallel=args.parallel,
        timeout_seconds=args.timeout_seconds,
        stop_on_first_failure=args.stop_on_first_failure,
        artifact_dir=args.artifact_dir,
        runner=runner,
    )

    if args.as_json:
        print(json.dumps(summary, indent=2))
    else:
        print(format_summary(summary))
    return 0 if summary["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
