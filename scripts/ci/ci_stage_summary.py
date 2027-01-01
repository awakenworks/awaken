#!/usr/bin/env python3
"""Render GitHub Actions job step summaries for Awaken quality stages and aggregate gate.

Appends concise Markdown tables to ``$GITHUB_STEP_SUMMARY`` (or ``--summary-file``)
covering stage receipt status, check counts, durations, slowest checks, and active
``sccache`` tier / cache hit rate when available. Pure Python 3.11+ stdlib.
"""

from __future__ import annotations

import argparse
import csv
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from dataclasses import dataclass
from pathlib import Path
from typing import Mapping

STAGE_DISPLAY_ORDER = (
    "stage-core-static.receipt.json",
    "stage-core-rust.receipt.json",
    "stage-core-reliability.receipt.json",
    "stage-core.receipt.json",
    "stage-formal-kani-1.receipt.json",
    "stage-formal-kani-2.receipt.json",
    "stage-formal-kani.receipt.json",
    "stage-formal-tla-1.receipt.json",
    "stage-formal-tla-2.receipt.json",
    "stage-formal-tla.receipt.json",
    "stage-cluster-pg.receipt.json",
    "stage-cluster-k3d.receipt.json",
    "stage-cluster.receipt.json",
    "stage-frontend.receipt.json",
    "stage-e2e.receipt.json",
    "stage-sandbox.receipt.json",
)


@dataclass(frozen=True)
class SccacheStats:
    available: bool
    compile_requests: int = 0
    cache_hits: int = 0
    cache_misses: int = 0
    cache_errors: int = 0
    hit_rate_pct: float | None = None

    def format_compact(self) -> str:
        if not self.available:
            return "n/a"
        if self.hit_rate_pct is not None:
            return (
                f"{self.hit_rate_pct:.1f}% "
                f"({self.cache_hits} hits / {self.cache_misses} misses"
                + (f", {self.cache_errors} errors" if self.cache_errors else "")
                + ")"
            )
        if self.compile_requests == 0:
            return "0 requests"
        return f"{self.cache_hits} hits / {self.cache_misses} misses"


def _md_escape(text: str) -> str:
    return text.replace("|", "\\|").replace("\n", " ").strip()


def format_duration(seconds: float) -> str:
    if seconds < 0:
        seconds = 0.0
    if seconds < 60:
        return f"{seconds:.1f}s"
    mins, rem = divmod(int(round(seconds)), 60)
    if mins < 60:
        return f"{mins}m {rem:02d}s"
    hours, mins = divmod(mins, 60)
    return f"{hours}h {mins:02d}m {rem:02d}s"


def detect_sccache_tier(env: Mapping[str, str], explicit: str = "") -> str:
    if explicit.strip():
        return explicit.strip()
    tier = (env.get("AWAKEN_SCCACHE_TIER") or "").strip()
    if tier:
        return tier
    endpoint = (env.get("SCCACHE_ENDPOINT") or "").strip()
    if endpoint:
        if "aliyuncs.com" in endpoint.lower():
            return "aliyun-oss"
        return "lan-minio"
    if (env.get("SCCACHE_DIR") or "").strip():
        return "local-disk"
    return "unconfigured"


def parse_sccache_stats(output: str) -> SccacheStats:
    if not output or not output.strip():
        return SccacheStats(available=False)

    def _find_int(pattern: str) -> int | None:
        m = re.search(pattern, output, re.MULTILINE)
        return int(m.group(1)) if m else None

    requests = _find_int(r"^\s*Compile requests\s+(\d+)\b")
    hits = _find_int(r"^\s*Cache hits\s+(\d+)\b")
    misses = _find_int(r"^\s*Cache misses\s+(\d+)\b")
    errors = _find_int(r"^\s*Cache errors\s+(\d+)\b") or 0
    rate_match = re.search(r"^\s*Cache hits rate\s+([0-9]+(?:\.[0-9]+)?)\s*%", output, re.MULTILINE)

    if requests is None and hits is None and misses is None:
        return SccacheStats(available=False)

    hits_val = hits or 0
    misses_val = misses or 0
    req_val = requests if requests is not None else (hits_val + misses_val)
    if rate_match:
        rate: float | None = float(rate_match.group(1))
    elif (hits_val + misses_val) > 0:
        rate = (hits_val * 100.0) / (hits_val + misses_val)
    else:
        rate = None

    return SccacheStats(
        available=True,
        compile_requests=req_val,
        cache_hits=hits_val,
        cache_misses=misses_val,
        cache_errors=errors,
        hit_rate_pct=rate,
    )


def probe_sccache_stats(timeout_seconds: float = 5.0) -> SccacheStats:
    if shutil.which("sccache") is None:
        return SccacheStats(available=False)
    try:
        proc = subprocess.run(
            ["sccache", "--show-stats"],
            capture_output=True,
            text=True,
            timeout=timeout_seconds,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return SccacheStats(available=False)
    if proc.returncode != 0:
        return SccacheStats(available=False)
    return parse_sccache_stats(proc.stdout)


def load_timing_rows(path: Path | None) -> list[dict[str, str]]:
    if path is None or not path.is_file():
        return []
    with path.open(encoding="utf-8-sig", newline="") as handle:
        return list(csv.DictReader(handle, delimiter="\t"))


def _summarize_rows(rows: list[dict[str, str]]) -> dict[str, object]:
    total_duration = 0.0
    passed = 0
    failed = 0
    slowest: list[tuple[float, str, str, str]] = []
    for row in rows:
        try:
            dur = float(row.get("duration_seconds") or 0.0)
        except ValueError:
            dur = 0.0
        total_duration += max(0.0, dur)
        status = (row.get("status") or "").strip()
        if status == "passed":
            passed += 1
        else:
            failed += 1
        slowest.append((dur, row.get("group", ""), row.get("check", ""), status))
    slowest.sort(key=lambda item: item[0], reverse=True)
    return {
        "count": len(rows),
        "passed": passed,
        "failed": failed,
        "duration": total_duration,
        "slowest": slowest,
    }


def _status_badge(status: str) -> str:
    norm = status.strip().lower()
    if norm in ("passed", "success"):
        return f"PASS (`{norm}`)"
    if norm in ("failed", "failure"):
        return f"FAIL (`{norm}`)"
    if norm == "cancelled":
        return "CANCELLED"
    return _md_escape(status or "unknown")


def render_stage_summary(
    stage: str,
    *,
    receipt_path: Path | None = None,
    timings_path: Path | None = None,
    job_status: str = "",
    sccache_tier: str = "",
    sccache_stats: SccacheStats | None = None,
    root: Path | None = None,
) -> str:
    receipt: dict[str, object] | None = None
    if receipt_path is not None and receipt_path.is_file():
        try:
            loaded = json.loads(receipt_path.read_text(encoding="utf-8"))
            if isinstance(loaded, dict):
                receipt = loaded
        except (OSError, json.JSONDecodeError):
            receipt = None

    resolved_timings = timings_path
    if (resolved_timings is None or not resolved_timings.is_file()) and receipt is not None:
        raw_tf = receipt.get("timing_file")
        if isinstance(raw_tf, str) and raw_tf:
            cand = Path(raw_tf)
            if not cand.is_absolute() and root is not None:
                cand = root / cand
            resolved_timings = cand

    rows = load_timing_rows(resolved_timings)
    stats = _summarize_rows(rows)

    receipt_status = str(receipt.get("status", "")) if receipt else ""
    effective_status = receipt_status or job_status or ("passed" if rows and stats["failed"] == 0 else "missing-receipt")

    groups_label = "n/a"
    if receipt and isinstance(receipt.get("groups"), list):
        groups_label = ", ".join(str(g) for g in receipt["groups"])
        scope = receipt.get("formal_scope")
        if isinstance(scope, str) and scope:
            groups_label = f"{groups_label} (`{scope}`)"

    checks_cell = f"{stats['passed']}/{stats['count']} passed" if stats["count"] else "0 recorded"
    if stats["failed"]:
        checks_cell += f" ({stats['failed']} failed)"

    tier_text = sccache_tier or "unconfigured"
    hit_text = sccache_stats.format_compact() if sccache_stats is not None else "n/a"

    lines = [
        f"### Stage Summary: `{_md_escape(stage)}`",
        "",
        "| Metric | Value |",
        "| --- | --- |",
        f"| Status | {_status_badge(effective_status)} |",
        f"| Groups | {groups_label} |",
        f"| Checks | {checks_cell} |",
        f"| Recorded Check Duration | {format_duration(float(stats['duration']))} |",
        f"| sccache Tier | `{_md_escape(tier_text)}` |",
        f"| sccache Hit Rate | {_md_escape(hit_text)} |",
    ]

    slowest = stats["slowest"]
    assert isinstance(slowest, list)
    if slowest:
        lines.extend([
            "",
            "| Top Slowest Checks | Group | Status | Duration |",
            "| --- | --- | --- | --- |",
        ])
        for dur, grp, chk, st in slowest[:5]:
            lines.append(
                f"| `{_md_escape(chk)}` | `{_md_escape(grp)}` | `{_md_escape(st)}` | {format_duration(dur)} |"
            )

    return "\n".join(lines) + "\n"


def discover_stage_receipts(receipt_dir: Path) -> list[Path]:
    if not receipt_dir.is_dir():
        return []
    found = {
        p.name: p
        for p in receipt_dir.iterdir()
        if p.is_file() and p.name.startswith("stage-") and p.name.endswith(".receipt.json")
    }
    ordered: list[Path] = []
    for name in STAGE_DISPLAY_ORDER:
        if name in found:
            ordered.append(found.pop(name))
    for name in sorted(found):
        ordered.append(found[name])
    return ordered


def render_aggregate_summary(
    receipt_paths: list[Path],
    *,
    merged_timings_path: Path | None = None,
    job_status: str = "",
    root: Path | None = None,
) -> str:
    lines = [
        "## Quality Gate Aggregate Summary",
        "",
        "| Stage | Groups / Scope | Status | Checks | Duration | Slowest Check |",
        "| --- | --- | --- | --- | --- | --- |",
    ]

    total_checks = 0
    total_duration = 0.0
    passed_stages = 0

    for rpath in receipt_paths:
        stage_label = rpath.name.removeprefix("stage-").removesuffix(".receipt.json")
        if not rpath.is_file():
            lines.append(f"| `{_md_escape(stage_label)}` | n/a | FAIL (`missing`) | 0 | 0.0s | n/a |")
            continue
        try:
            data = json.loads(rpath.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            lines.append(f"| `{_md_escape(stage_label)}` | n/a | FAIL (`invalid-json`) | 0 | 0.0s | n/a |")
            continue

        status = str(data.get("status", "unknown"))
        if status == "passed":
            passed_stages += 1
        groups = data.get("groups") or []
        groups_str = ", ".join(str(g) for g in groups) if isinstance(groups, list) else str(groups)
        scope = data.get("formal_scope")
        if isinstance(scope, str) and scope:
            groups_str = f"{groups_str} (`{scope}`)"

        tf_raw = data.get("timing_file")
        tf_path: Path | None = None
        if isinstance(tf_raw, str) and tf_raw:
            cand = Path(tf_raw)
            if not cand.is_absolute() and root is not None:
                cand = root / cand
            tf_path = cand
        rows = load_timing_rows(tf_path)
        stats = _summarize_rows(rows)
        cnt = int(stats["count"])
        dur = float(stats["duration"])
        total_checks += cnt
        total_duration += dur
        slowest = stats["slowest"]
        assert isinstance(slowest, list)
        slow_cell = f"`{_md_escape(slowest[0][2])}` ({format_duration(slowest[0][0])})" if slowest else "n/a"
        lines.append(
            f"| `{_md_escape(stage_label)}` | {groups_str} | {_status_badge(status)} | "
            f"{stats['passed']}/{cnt} | {format_duration(dur)} | {slow_cell} |"
        )

    merged_rows = load_timing_rows(merged_timings_path)
    if merged_rows and total_checks == 0:
        mstats = _summarize_rows(merged_rows)
        total_checks = int(mstats["count"])
        total_duration = float(mstats["duration"])

    overall_status = job_status or ("passed" if receipt_paths and passed_stages == len(receipt_paths) else "incomplete")
    lines.append(
        f"| **Total ({passed_stages}/{len(receipt_paths)} stages)** | all canonical groups | "
        f"{_status_badge(overall_status)} | **{total_checks}** | **{format_duration(total_duration)}** | — |"
    )
    return "\n".join(lines) + "\n"


def append_summary(markdown: str, summary_path: Path | None, *, also_stdout: bool = False) -> None:
    if summary_path is not None:
        summary_path.parent.mkdir(parents=True, exist_ok=True)
        with summary_path.open("a", encoding="utf-8", newline="\n") as handle:
            handle.write("\n" + markdown)
    if also_stdout or summary_path is None:
        sys.stdout.write(markdown)


class _SummaryTests(unittest.TestCase):
    def test_parse_sccache_stats_normal_and_empty(self) -> None:
        sample = """
Compile requests                     42
Compile requests executed            40
Cache hits                           30
Cache hits (Rust)                    30
Cache misses                         10
Cache misses (Rust)                  10
Cache hits rate                   75.00 %
Cache timeouts                        0
Cache errors                          1
"""
        parsed = parse_sccache_stats(sample)
        self.assertTrue(parsed.available)
        self.assertEqual(parsed.compile_requests, 42)
        self.assertEqual(parsed.cache_hits, 30)
        self.assertEqual(parsed.cache_misses, 10)
        self.assertEqual(parsed.cache_errors, 1)
        self.assertAlmostEqual(parsed.hit_rate_pct or 0.0, 75.0)
        self.assertIn("75.0%", parsed.format_compact())
        self.assertIn("1 errors", parsed.format_compact())

        empty = parse_sccache_stats("")
        self.assertFalse(empty.available)
        self.assertEqual(empty.format_compact(), "n/a")

    def test_detect_sccache_tier_precedence(self) -> None:
        self.assertEqual(detect_sccache_tier({"AWAKEN_SCCACHE_TIER": "lan-minio"}), "lan-minio")
        self.assertEqual(
            detect_sccache_tier({"SCCACHE_ENDPOINT": "https://oss-cn-hongkong.aliyuncs.com"}),
            "aliyun-oss",
        )
        self.assertEqual(
            detect_sccache_tier({"SCCACHE_ENDPOINT": "http://192.0.2.16:9000"}),
            "lan-minio",
        )
        self.assertEqual(detect_sccache_tier({"SCCACHE_DIR": "/tmp/sccache"}), "local-disk")
        self.assertEqual(detect_sccache_tier({}), "unconfigured")

    def test_stage_and_aggregate_summary_rendering_and_cli(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            timings_dir = root / "target" / "test-timings"
            timings_dir.mkdir(parents=True)

            stages = [
                ("core", ["static", "rust"], None, [("static", "fmt", "passed", "4.2"), ("rust", "nextest", "passed", "125.0")]),
                ("formal-kani", ["formal"], "kani", [("formal", "kani-harnesses", "passed", "300.5")]),
                ("formal-tla-1", ["formal"], "tla-1", [("formal", "tlc-models-1", "passed", "110.0")]),
                ("formal-tla-2", ["formal"], "tla-2", [("formal", "tlc-models-2", "passed", "100.0")]),
                ("cluster", ["postgres", "kubernetes", "k3d"], None, [("k3d", "distributed", "passed", "180.0")]),
                ("frontend", ["frontend"], None, [("frontend", "browser-e2e", "passed", "95.0")]),
                ("e2e", ["e2e", "sandbox"], None, [("e2e", "deterministic", "passed", "110.0"), ("sandbox", "podman", "passed", "40.0")]),
            ]
            for name, groups, scope, rows in stages:
                tsv = timings_dir / f"check-all-{name}.tsv"
                lines = ["group\tcheck\tstatus\tduration_seconds\texit_code\tfailure_kind"]
                for grp, chk, st, dur in rows:
                    lines.append(f"{grp}\t{chk}\t{st}\t{dur}\t0\tnone")
                tsv.write_text("\n".join(lines) + "\n", encoding="utf-8")
                receipt: dict[str, object] = {
                    "schema_version": 1,
                    "revision": "a" * 40,
                    "groups": groups,
                    "status": "passed",
                    "timing_file": str(tsv.relative_to(root)),
                }
                if scope:
                    receipt["formal_scope"] = scope
                (timings_dir / f"stage-{name}.receipt.json").write_text(
                    json.dumps(receipt) + "\n", encoding="utf-8"
                )

            stage_md = render_stage_summary(
                "quality_core",
                receipt_path=timings_dir / "stage-core.receipt.json",
                job_status="success",
                sccache_tier="lan-minio",
                sccache_stats=SccacheStats(available=True, compile_requests=20, cache_hits=16, cache_misses=4, hit_rate_pct=80.0),
                root=root,
            )
            self.assertIn("### Stage Summary: `quality_core`", stage_md)
            self.assertIn("2/2 passed", stage_md)
            self.assertIn("`lan-minio`", stage_md)
            self.assertIn("80.0%", stage_md)
            self.assertIn("`nextest`", stage_md)

            # Missing receipt still renders cleanly using job_status and fallback timings.
            missing_md = render_stage_summary(
                "quality_e2e",
                receipt_path=timings_dir / "absent.receipt.json",
                timings_path=timings_dir / "check-all-e2e.tsv",
                job_status="failure",
                sccache_tier="local-disk",
                sccache_stats=SccacheStats(available=False),
            )
            self.assertIn("FAIL (`failure`)", missing_md)
            self.assertIn("2/2 passed", missing_md)

            # Aggregate summary discovers all 7 stages in canonical order.
            discovered = discover_stage_receipts(timings_dir)
            self.assertEqual(len(discovered), 7)
            self.assertEqual(discovered[0].name, "stage-core.receipt.json")
            self.assertEqual(discovered[-1].name, "stage-e2e.receipt.json")

            agg_md = render_aggregate_summary(discovered, job_status="success", root=root)
            self.assertIn("## Quality Gate Aggregate Summary", agg_md)
            self.assertIn("Total (7/7 stages)", agg_md)
            self.assertIn("formal (`kani`)", agg_md)
            self.assertIn("formal (`tla-1`)", agg_md)
            self.assertIn("formal (`tla-2`)", agg_md)
            self.assertIn("e2e, sandbox", agg_md)
            self.assertIn("**9**", agg_md)

            # CLI writes to --summary-file cleanly.
            summary_out = root / "step-summary.md"
            rc = main([
                "--aggregate",
                "--receipt-dir", str(timings_dir),
                "--root", str(root),
                "--job-status", "success",
                "--summary-file", str(summary_out),
            ])
            self.assertEqual(rc, 0)
            written = summary_out.read_text(encoding="utf-8")
            self.assertIn("Quality Gate Aggregate Summary", written)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="ci_stage_summary.py",
        description=__doc__,
        allow_abbrev=False,
    )
    parser.add_argument("--self-test", action="store_true", help="Run built-in unit tests.")
    parser.add_argument("--stage", default="", help="Render a single stage summary card with this stage name.")
    parser.add_argument("--aggregate", action="store_true", help="Render a consolidated multi-stage aggregate summary.")
    parser.add_argument("--receipt", action="append", default=[], type=Path, help="Stage receipt JSON path.")
    parser.add_argument("--receipt-dir", type=Path, default=None, help="Directory containing stage-*.receipt.json files.")
    parser.add_argument("--timings", type=Path, default=None, help="Fallback check-all TSV path for --stage.")
    parser.add_argument("--merged-timings", type=Path, default=None, help="Merged check-all.tsv path for --aggregate.")
    parser.add_argument("--job-status", default="", help="GitHub Actions job status (e.g. success, failure, cancelled).")
    parser.add_argument("--sccache-tier", default="", help="Override detected sccache backend tier.")
    parser.add_argument("--no-sccache-probe", action="store_true", help="Skip invoking `sccache --show-stats`.")
    parser.add_argument("--root", type=Path, default=Path("."), help="Repository root for relative timing_file paths.")
    parser.add_argument("--summary-file", type=Path, default=None, help="Markdown summary file (defaults to $GITHUB_STEP_SUMMARY).")
    parser.add_argument("--stdout", action="store_true", help="Also print rendered Markdown to stdout.")
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(_SummaryTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    if bool(args.stage) == bool(args.aggregate):
        parser.error("specify exactly one of --stage <name> or --aggregate (or --self-test)")

    summary_target = args.summary_file
    if summary_target is None:
        env_summary = (os.environ.get("GITHUB_STEP_SUMMARY") or "").strip()
        if env_summary:
            summary_target = Path(env_summary)

    if args.stage:
        receipt_path = args.receipt[0] if args.receipt else None
        tier = detect_sccache_tier(os.environ, explicit=args.sccache_tier)
        sc_stats = SccacheStats(available=False) if args.no_sccache_probe else probe_sccache_stats()
        md = render_stage_summary(
            args.stage,
            receipt_path=receipt_path,
            timings_path=args.timings,
            job_status=args.job_status,
            sccache_tier=tier,
            sccache_stats=sc_stats,
            root=args.root,
        )
    else:
        receipts = list(args.receipt)
        if args.receipt_dir is not None:
            receipts.extend(discover_stage_receipts(args.receipt_dir))
        md = render_aggregate_summary(
            receipts,
            merged_timings_path=args.merged_timings,
            job_status=args.job_status,
            root=args.root,
        )

    append_summary(md, summary_target, also_stdout=args.stdout)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
