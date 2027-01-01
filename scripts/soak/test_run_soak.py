#!/usr/bin/env python3
"""Unit tests for scripts/soak/run_soak.py."""

from __future__ import annotations

import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from typing import Mapping

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parents[1]

sys.path.insert(0, str(SCRIPT_DIR))
import run_soak as soak  # noqa: E402


class RunSoakUnitTests(unittest.TestCase):
    def test_profile_plans_match_quick_standard_extended_contracts(self) -> None:
        quick_plan, quick_meta = soak.build_soak_plan("quick", repo_root=REPO_ROOT)
        self.assertEqual(
            [s.name for s in quick_plan],
            ["managed_soak", "durable_soak_fairness", "flake_hunter", "proptest_quiescence"],
        )
        self.assertEqual(quick_meta["flake_runs"], 5)
        self.assertEqual(quick_meta["proptest_cases"], 256)
        proptest_q = next(s for s in quick_plan if s.name == "proptest_quiescence")
        self.assertEqual(proptest_q.env_overrides["PROPTEST_CASES"], "256")
        self.assertIn("stateful_quiescence", proptest_q.command)

        std_plan, std_meta = soak.build_soak_plan("standard", repo_root=REPO_ROOT)
        self.assertEqual(
            [s.name for s in std_plan],
            [
                "managed_soak",
                "durable_soak_fairness",
                "flake_hunter",
                "proptest_quiescence",
                "playwright_chaos",
            ],
        )
        self.assertEqual(std_meta["flake_runs"], 20)
        self.assertEqual(std_meta["proptest_cases"], 1000)
        flake_std = next(s for s in std_plan if s.name == "flake_hunter")
        self.assertIn("race-prone", flake_std.command)
        self.assertIn("20", flake_std.command)
        pw_std = next(s for s in std_plan if s.name == "playwright_chaos")
        self.assertIn("e2e/async_race_chaos.spec.ts", pw_std.command)

        ext_plan, ext_meta = soak.build_soak_plan("extended", repo_root=REPO_ROOT)
        self.assertEqual(len(ext_plan), 5)
        self.assertEqual(ext_meta["flake_runs"], 40)
        self.assertEqual(ext_meta["proptest_cases"], 2000)

    def test_stage_filter_and_overrides(self) -> None:
        plan, meta = soak.build_soak_plan(
            "quick",
            repo_root=REPO_ROOT,
            flake_runs=12,
            proptest_cases=512,
            stage_filter=["flake_hunter,playwright_chaos", "proptest_quiescence"],
        )
        self.assertEqual(
            [s.name for s in plan],
            ["flake_hunter", "playwright_chaos", "proptest_quiescence"],
        )
        self.assertEqual(meta["flake_runs"], 12)
        self.assertEqual(meta["proptest_cases"], 512)
        flake_stage = plan[0]
        self.assertIn("12", flake_stage.command)
        self.assertEqual(plan[2].env_overrides["PROPTEST_CASES"], "512")

        with self.assertRaises(ValueError):
            soak.build_soak_plan("standard", repo_root=REPO_ROOT, stage_filter=["unknown_stage"])

    def test_dry_run_skips_execution_and_reports_plan(self) -> None:
        invoked = False

        def fail_if_invoked(
            _spec: soak.StageSpec,
            _timeout: float,
            _env: Mapping[str, str] | None,
        ) -> soak.StageOutcome:
            nonlocal invoked
            invoked = True
            return soak.StageOutcome(0, False, 0.1, 1024, "", "")

        buf = io.StringIO()
        with redirect_stdout(buf):
            rc = soak.main(
                ["--repo-root", str(REPO_ROOT), "--profile", "standard", "--dry-run"],
                runner=fail_if_invoked,
            )
        self.assertEqual(rc, 0)
        self.assertFalse(invoked)
        output = buf.getvalue()
        self.assertIn("Awaken Soak Plan (dry-run)", output)
        self.assertIn("managed_soak", output)
        self.assertIn("playwright_chaos", output)

    def test_execute_soak_writes_json_report_markdown_summary_and_logs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            artifact_dir = root / "reports"
            md_summary = root / "github_step_summary.md"
            md_summary.write_text("# Existing Header\n", encoding="utf-8")

            rss_map = {
                "managed_soak": 40960,
                "durable_soak_fairness": 81920,
                "flake_hunter": 65536,
                "proptest_quiescence": 32768,
            }

            def fake_runner(
                spec: soak.StageSpec,
                _timeout: float,
                _env: Mapping[str, str] | None,
            ) -> soak.StageOutcome:
                return soak.StageOutcome(
                    exit_code=0,
                    timed_out=False,
                    duration_seconds=1.25,
                    peak_rss_kib=rss_map[spec.name],
                    stdout=f"ok {spec.name}\n",
                    stderr="",
                )

            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = soak.main(
                    [
                        "--repo-root",
                        str(REPO_ROOT),
                        "--profile",
                        "quick",
                        "--artifact-dir",
                        str(artifact_dir),
                        "--markdown-summary",
                        str(md_summary),
                        "--json",
                    ],
                    runner=fake_runner,
                )

            self.assertEqual(rc, 0)
            payload = json.loads(buf.getvalue())
            self.assertTrue(payload["passed"])
            self.assertEqual(payload["passed_count"], 4)
            self.assertEqual(payload["failed_count"], 0)
            self.assertEqual(payload["peak_rss_kib"], 81920)
            self.assertAlmostEqual(payload["peak_rss_mib"], 80.0, places=2)

            report_file = artifact_dir / "soak-report.json"
            self.assertTrue(report_file.is_file())
            saved = json.loads(report_file.read_text(encoding="utf-8"))
            self.assertEqual(saved["profile"], "quick")
            self.assertEqual(len(saved["stages"]), 4)
            for stage in saved["stages"]:
                self.assertTrue(Path(stage["log_path"]).is_file())

            summary_text = md_summary.read_text(encoding="utf-8")
            self.assertIn("# Existing Header", summary_text)
            self.assertIn("Awaken Nightly Soak & Chaos Summary (PASS)", summary_text)
            self.assertIn("| `durable_soak_fairness` | **PASS** |", summary_text)

    def test_execute_soak_partial_failure_and_timeout_continue_and_return_nonzero(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            artifact_dir = Path(tmp) / "reports"
            seen: list[str] = []

            def fake_runner(
                spec: soak.StageSpec,
                _timeout: float,
                _env: Mapping[str, str] | None,
            ) -> soak.StageOutcome:
                seen.append(spec.name)
                if spec.name == "durable_soak_fairness":
                    return soak.StageOutcome(1, False, 2.0, 12288, "", "fairness failure")
                if spec.name == "flake_hunter":
                    return soak.StageOutcome(None, True, 300.0, 24576, "", "stage timed out")
                return soak.StageOutcome(0, False, 1.0, 10240, "ok", "")

            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = soak.main(
                    [
                        "--repo-root",
                        str(REPO_ROOT),
                        "--profile",
                        "quick",
                        "--artifact-dir",
                        str(artifact_dir),
                        "--json",
                    ],
                    runner=fake_runner,
                )

            self.assertEqual(rc, 1)
            self.assertEqual(
                seen,
                ["managed_soak", "durable_soak_fairness", "flake_hunter", "proptest_quiescence"],
            )
            payload = json.loads(buf.getvalue())
            self.assertFalse(payload["passed"])
            self.assertEqual(payload["passed_count"], 2)
            self.assertEqual(payload["failed_count"], 2)
            by_name = {s["name"]: s for s in payload["stages"]}
            self.assertEqual(by_name["durable_soak_fairness"]["status"], "FAIL")
            self.assertEqual(by_name["flake_hunter"]["status"], "TIMEOUT")
            self.assertIsNone(by_name["flake_hunter"]["exit_code"])

    def test_sample_process_tree_rss_current_process(self) -> None:
        if Path("/proc").is_dir():
            pid = __import__("os").getpid()
            rss = soak.sample_process_tree_rss_kib(pid)
            self.assertIsNotNone(rss)
            self.assertGreater(rss, 0)
            fd_and_pids = soak.sample_process_tree_fd_and_pid_counts(pid)
            self.assertIsNotNone(fd_and_pids)
            total_fds, proc_count = fd_and_pids
            self.assertGreater(total_fds, 0)
            self.assertGreaterEqual(proc_count, 1)


if __name__ == "__main__":
    unittest.main(verbosity=2)
