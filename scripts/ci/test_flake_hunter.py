#!/usr/bin/env python3
"""Unit tests for scripts/ci/flake_hunter.py."""

from __future__ import annotations

import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from typing import Mapping, Sequence

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parents[1]

sys.path.insert(0, str(SCRIPT_DIR))
import flake_hunter as fh  # noqa: E402


class FlakeHunterUnitTests(unittest.TestCase):
    def _create_fixture_repo(self, root: Path, *, with_local_tsx: bool = True) -> None:
        e2e_dir = root / "e2e"
        e2e_dir.mkdir(parents=True)
        for rel in fh.PRESETS["race-prone"]:
            target = root / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text("// fixture test\n", encoding="utf-8")
        if with_local_tsx:
            tsx_bin = e2e_dir / "node_modules" / ".bin" / "tsx"
            tsx_bin.parent.mkdir(parents=True, exist_ok=True)
            tsx_bin.write_text("#!/usr/bin/env sh\nexit 0\n", encoding="utf-8")
            tsx_bin.chmod(0o755)

    def test_preset_race_prone_resolves_all_four_targets(self) -> None:
        targets = fh.resolve_targets("race-prone", [])
        self.assertEqual(
            targets,
            [
                "e2e/v1_release_candidate_coverage_e2e.mjs",
                "e2e/credential_materialization_worker_e2e.ts",
                "e2e/managed_concurrency_e2e.mjs",
                "e2e/managed_native_acp_runtime_matrix_e2e.mjs",
            ],
        )
        # Deduplicates overlap between preset and explicit --target.
        deduped = fh.resolve_targets("race-prone", ["e2e/managed_concurrency_e2e.mjs", "e2e/custom_e2e.mjs"])
        self.assertEqual(len(deduped), 5)
        self.assertEqual(deduped[-1], "e2e/custom_e2e.mjs")

        with self.assertRaises(ValueError):
            fh.resolve_targets("nonexistent-preset", [])
        with self.assertRaises(ValueError):
            fh.resolve_targets(None, [])

    def test_mjs_and_ts_runner_command_selection(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self._create_fixture_repo(root, with_local_tsx=True)

            mjs_plan = fh.build_target_plan("e2e/managed_concurrency_e2e.mjs", root)
            self.assertEqual(mjs_plan.command, ("node", "managed_concurrency_e2e.mjs"))
            self.assertEqual(mjs_plan.cwd, (root / "e2e").resolve())

            ts_plan = fh.build_target_plan("e2e/credential_materialization_worker_e2e.ts", root)
            self.assertEqual(
                ts_plan.command,
                ("./node_modules/.bin/tsx", "credential_materialization_worker_e2e.ts"),
            )
            self.assertEqual(ts_plan.cwd, (root / "e2e").resolve())

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self._create_fixture_repo(root, with_local_tsx=False)

            ts_fallback = fh.build_target_plan("e2e/credential_materialization_worker_e2e.ts", root)
            self.assertEqual(
                ts_fallback.command,
                ("npx", "tsx", "credential_materialization_worker_e2e.ts"),
            )

    def test_pass_flake_timeout_accounting_and_percentiles(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self._create_fixture_repo(root)
            plan = fh.build_target_plan("e2e/managed_concurrency_e2e.mjs", root)

            outcomes = [
                fh.CommandOutcome(0, False, 1.0, "ok-1", ""),
                fh.CommandOutcome(1, False, 2.0, "out-2", "assertion failed"),
                fh.CommandOutcome(0, False, 3.0, "ok-3", ""),
                fh.CommandOutcome(None, True, 5.0, "partial", "timed out"),
                fh.CommandOutcome(0, False, 4.0, "ok-5", ""),
            ]
            call_idx = 0

            def fake_runner(
                _cmd: Sequence[str],
                _cwd: Path,
                _timeout: float,
                _env: Mapping[str, str] | None,
            ) -> fh.CommandOutcome:
                nonlocal call_idx
                res = outcomes[call_idx]
                call_idx += 1
                return res

            artifact_dir = root / "artifacts"
            summary = fh.execute_hunt(
                [plan],
                runs=5,
                parallel=1,
                timeout_seconds=10.0,
                artifact_dir=artifact_dir,
                runner=fake_runner,
            )

            self.assertFalse(summary["passed"])
            self.assertEqual(summary["total_executed"], 5)
            self.assertEqual(summary["total_passed"], 3)
            self.assertEqual(summary["total_failed"], 2)
            self.assertEqual(summary["total_timed_out"], 1)
            self.assertAlmostEqual(summary["overall_flake_rate"], 0.4, places=4)

            target_entry = summary["targets"][0]
            stats = target_entry["durations_seconds"]
            self.assertEqual(stats["min"], 1.0)
            self.assertEqual(stats["p50"], 3.0)
            self.assertEqual(stats["max"], 5.0)
            self.assertAlmostEqual(stats["p95"], 4.8, places=4)

            # Verify artifacts: summary.json + 2 failure logs (fail + timeout).
            summary_path = artifact_dir / "summary.json"
            self.assertTrue(summary_path.is_file())
            written_summary = json.loads(summary_path.read_text(encoding="utf-8"))
            self.assertEqual(written_summary["total_failed"], 2)

            self.assertEqual(len(target_entry["failure_logs"]), 2)
            fail_log = Path(target_entry["failure_logs"][0]).read_text(encoding="utf-8")
            self.assertIn("assertion failed", fail_log)
            self.assertIn("status: FAIL", fail_log)
            timeout_log = Path(target_entry["failure_logs"][1]).read_text(encoding="utf-8")
            self.assertIn("timed_out: True", timeout_log)
            self.assertIn("status: TIMEOUT", timeout_log)

    def test_stop_on_first_failure_halts_remaining_runs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self._create_fixture_repo(root)
            plan = fh.build_target_plan("e2e/managed_concurrency_e2e.mjs", root)

            calls = 0

            def fake_runner(
                _cmd: Sequence[str],
                _cwd: Path,
                _timeout: float,
                _env: Mapping[str, str] | None,
            ) -> fh.CommandOutcome:
                nonlocal calls
                calls += 1
                if calls == 2:
                    return fh.CommandOutcome(1, False, 0.5, "", "boom")
                return fh.CommandOutcome(0, False, 0.2, "ok", "")

            summary = fh.execute_hunt(
                [plan],
                runs=10,
                parallel=1,
                stop_on_first_failure=True,
                runner=fake_runner,
            )
            self.assertFalse(summary["passed"])
            self.assertTrue(summary["stopped_early"])
            self.assertEqual(calls, 2)
            self.assertEqual(summary["total_executed"], 2)
            self.assertEqual(summary["total_passed"], 1)
            self.assertEqual(summary["total_failed"], 1)

    def test_all_pass_parallel_returns_zero(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self._create_fixture_repo(root)
            artifact_dir = root / "out"

            def fake_runner(
                _cmd: Sequence[str],
                _cwd: Path,
                _timeout: float,
                _env: Mapping[str, str] | None,
            ) -> fh.CommandOutcome:
                return fh.CommandOutcome(0, False, 0.05, "ok", "")

            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = fh.main(
                    [
                        "--repo-root",
                        str(root),
                        "--preset",
                        "race-prone",
                        "--runs",
                        "3",
                        "--parallel",
                        "2",
                        "--artifact-dir",
                        str(artifact_dir),
                        "--json",
                    ],
                    runner=fake_runner,
                )
            self.assertEqual(rc, 0)
            payload = json.loads(buf.getvalue())
            self.assertTrue(payload["passed"])
            self.assertEqual(payload["total_executed"], 12)
            self.assertEqual(payload["total_failed"], 0)
            self.assertTrue((artifact_dir / "summary.json").is_file())
            self.assertFalse((artifact_dir / "failures").exists())

    def test_dry_run_prints_plan_without_invoking_runner(self) -> None:
        called = False

        def fail_if_called(
            _cmd: Sequence[str],
            _cwd: Path,
            _timeout: float,
            _env: Mapping[str, str] | None,
        ) -> fh.CommandOutcome:
            nonlocal called
            called = True
            return fh.CommandOutcome(0, False, 0.0, "", "")

        buf = io.StringIO()
        with redirect_stdout(buf):
            rc = fh.main(
                [
                    "--repo-root",
                    str(REPO_ROOT),
                    "--preset",
                    "race-prone",
                    "--runs",
                    "7",
                    "--dry-run",
                ],
                runner=fail_if_called,
            )
        self.assertEqual(rc, 0)
        self.assertFalse(called)
        output = buf.getvalue()
        self.assertIn("Flake Hunter Plan (dry-run)", output)
        self.assertIn("runs_per_target      : 7", output)
        self.assertIn("e2e/v1_release_candidate_coverage_e2e.mjs", output)
        self.assertIn("e2e/credential_materialization_worker_e2e.ts", output)


if __name__ == "__main__":
    unittest.main(verbosity=2)
