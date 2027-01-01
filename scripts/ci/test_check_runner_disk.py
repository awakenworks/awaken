#!/usr/bin/env python3
"""Unit tests for scripts/ci/check_runner_disk.py."""

from __future__ import annotations

import contextlib
import io
import json
import os
import stat
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

import check_runner_disk
from _strict_unittest import main as strict_unittest_main

GIB = check_runner_disk.GIB


def _set_mtime(path: Path, timestamp: float) -> None:
    os.utime(path, (timestamp, timestamp))


class CheckRunnerDiskTests(unittest.TestCase):
    def test_ok_above_warn_watermark_does_not_reclaim(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runner = root / "runner"
            diag = runner / "_diag"
            diag.mkdir(parents=True)
            stale_log = diag / "Worker_old.log"
            stale_log.write_bytes(b"x" * 2048)
            now = 1_700_000_000.0
            _set_mtime(stale_log, now - 10 * 86400)

            code, report = check_runner_disk.check_disk(
                path=root,
                min_free_gb=40.0,
                warn_free_gb=60.0,
                reclaim_root=runner,
                stale_days=3.0,
                dry_run=False,
                usage_fn=lambda _: (80 * GIB, 200 * GIB),
                now=now,
            )
            self.assertEqual(code, 0)
            self.assertEqual(report["status"], "ok")
            self.assertFalse(report["reclaim_attempted"])
            self.assertTrue(stale_log.exists(), "must not touch files when disk is healthy")

    def test_warn_between_min_and_warn_exits_zero(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            code, report = check_runner_disk.check_disk(
                path=root,
                min_free_gb=40.0,
                warn_free_gb=60.0,
                reclaim_root=None,
                stale_days=3.0,
                dry_run=False,
                usage_fn=lambda _: (50 * GIB, 200 * GIB),
            )
            self.assertEqual(code, 0)
            self.assertEqual(report["status"], "warn")
            self.assertTrue(report["remediation"])

    def test_fail_closed_below_min_with_actionable_remediation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            code, report = check_runner_disk.check_disk(
                path=root,
                min_free_gb=40.0,
                warn_free_gb=60.0,
                reclaim_root=None,
                stale_days=3.0,
                dry_run=False,
                usage_fn=lambda _: (12 * GIB, 200 * GIB),
            )
            self.assertEqual(code, 1)
            self.assertEqual(report["status"], "fail")
            joined = "\n".join(report["remediation"])
            self.assertIn("12.0 GiB", joined)
            self.assertIn("40.0 GiB", joined)
            self.assertIn("reclaim_build_space.py", joined)

    def test_reclaim_prunes_only_stale_diag_and_dead_gate_tmp(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runner = root / "actions-runner"
            diag = runner / "_diag"
            pages = diag / "pages"
            pages.mkdir(parents=True)

            now = 1_700_000_000.0
            # Stale Worker log (5 days old) -> should delete
            old_worker = diag / "Worker_20260101.log"
            old_worker.write_bytes(b"a" * 4096)
            _set_mtime(old_worker, now - 5 * 86400)

            # Active Worker log (10 minutes old) -> MUST preserve even if stale_days=0
            active_worker = diag / "Worker_active.log"
            active_worker.write_bytes(b"b" * 1024)
            _set_mtime(active_worker, now - 600)

            # Runner_ log (10 days old) -> MUST preserve (not Worker_*.log)
            runner_log = diag / "Runner_20260101.log"
            runner_log.write_bytes(b"c" * 1024)
            _set_mtime(runner_log, now - 10 * 86400)

            # Stale page log (6 days old) -> should delete
            old_page = pages / "page-old.log"
            old_page.write_bytes(b"d" * 2048)
            _set_mtime(old_page, now - 6 * 86400)

            # Recent page log (20 minutes old) -> MUST preserve
            fresh_page = pages / "page-fresh.log"
            fresh_page.write_bytes(b"e" * 512)
            _set_mtime(fresh_page, now - 1200)

            # Symlink inside _diag pointing to precious user file -> MUST preserve both
            user_file = root / "precious.txt"
            user_file.write_text("keep", encoding="utf-8")
            link_log = diag / "Worker_symlink.log"
            link_log.symlink_to(user_file)

            # Workspace and gate-tmp fixtures
            work_repo = runner / "_work" / "awaken"
            active_checkout = work_repo / "awaken"
            active_checkout.mkdir(parents=True)
            (active_checkout / "Cargo.toml").write_text("[workspace]\n", encoding="utf-8")

            gate_tmp = work_repo / ".awaken.gate-tmp"
            dead_dir = gate_tmp / "999991"
            dead_nested = dead_dir / "ro"
            dead_nested.mkdir(parents=True)
            dead_file = dead_nested / "payload.bin"
            dead_file.write_bytes(b"z" * 8192)
            # Mark read-only to verify safe cleanup handles read-only trees
            os.chmod(dead_file, stat.S_IRUSR)
            os.chmod(dead_nested, stat.S_IRUSR | stat.S_IXUSR)

            live_dir = gate_tmp / "999992"
            live_dir.mkdir(parents=True)
            (live_dir / "alive.txt").write_text("active", encoding="utf-8")

            named_dir = gate_tmp / "keep-me"
            named_dir.mkdir(parents=True)
            (named_dir / "data.txt").write_text("non-pid", encoding="utf-8")

            # Simulated disk usage: 20 GiB before reclaim, 45 GiB after reclaim
            readings = iter([(20 * GIB, 200 * GIB), (45 * GIB, 200 * GIB)])

            try:
                code, report = check_runner_disk.check_disk(
                    path=root,
                    min_free_gb=40.0,
                    warn_free_gb=60.0,
                    reclaim_root=runner,
                    stale_days=3.0,
                    dry_run=False,
                    usage_fn=lambda _: next(readings),
                    now=now,
                    is_pid_alive=lambda pid: pid == 999992,
                )
            finally:
                # Ensure teardown succeeds if anything unexpectedly survived read-only
                if dead_nested.exists():
                    os.chmod(dead_nested, 0o755)
                if dead_file.exists():
                    os.chmod(dead_file, 0o644)

            self.assertEqual(code, 0)
            self.assertEqual(report["status"], "warn")
            self.assertTrue(report["reclaim_attempted"])
            self.assertFalse(old_worker.exists())
            self.assertFalse(old_page.exists())
            self.assertFalse(dead_dir.exists())
            # All protected files must survive untouched
            self.assertTrue(active_worker.exists())
            self.assertTrue(runner_log.exists())
            self.assertTrue(fresh_page.exists())
            self.assertTrue(user_file.exists())
            self.assertEqual(user_file.read_text(encoding="utf-8"), "keep")
            self.assertTrue(link_log.is_symlink())
            self.assertTrue(live_dir.exists())
            self.assertTrue(named_dir.exists())
            self.assertTrue((active_checkout / "Cargo.toml").exists())
            self.assertEqual(report["reclaimed_bytes"], 4096 + 2048 + 8192)
            self.assertTrue(all(item["deleted"] for item in report["reclaimed_items"]))

    def test_dry_run_reports_candidates_without_deleting(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runner = root / "runner"
            diag = runner / "_diag"
            diag.mkdir(parents=True)
            now = 1_700_000_000.0
            stale_log = diag / "Worker_old.log"
            stale_log.write_bytes(b"x" * 3000)
            _set_mtime(stale_log, now - 7 * 86400)

            code, report = check_runner_disk.check_disk(
                path=root,
                min_free_gb=40.0,
                warn_free_gb=60.0,
                reclaim_root=runner,
                stale_days=3.0,
                dry_run=True,
                usage_fn=lambda _: (15 * GIB, 100 * GIB),
                now=now,
            )
            self.assertEqual(code, 1)
            self.assertTrue(report["dry_run"])
            self.assertTrue(stale_log.exists(), "dry-run must never delete")
            self.assertEqual(len(report["reclaimed_items"]), 1)
            self.assertFalse(report["reclaimed_items"][0]["deleted"])
            self.assertEqual(report["reclaimed_bytes"], 3000)

    def test_stale_days_zero_still_protects_last_hour_active_logs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runner = root / "runner"
            diag = runner / "_diag"
            diag.mkdir(parents=True)
            now = 1_700_000_000.0
            recent_log = diag / "Worker_recent.log"
            recent_log.write_bytes(b"live")
            _set_mtime(recent_log, now - 1800)  # 30 minutes ago

            items, _ = check_runner_disk.reclaim_runner_root(
                runner, stale_days=0.0, dry_run=False, now=now
            )
            self.assertEqual(items, [])
            self.assertTrue(recent_log.exists())

    def test_cli_json_output_and_strict_arguments(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = io.StringIO()
            with mock.patch.object(
                check_runner_disk, "disk_usage_bytes", return_value=(100 * GIB, 250 * GIB)
            ), contextlib.redirect_stdout(out):
                code = check_runner_disk.main(["--path", tmp, "--json"])
            self.assertEqual(code, 0)
            payload = json.loads(out.getvalue())
            self.assertEqual(payload["status"], "ok")
            self.assertEqual(payload["free_gb"], 100.0)

        with self.assertRaises(SystemExit) as ctx, contextlib.redirect_stderr(io.StringIO()):
            check_runner_disk.main(["--min-free-g", "10"])
        self.assertEqual(ctx.exception.code, 2)

    def test_reclaim_workspace_target_prunes_target_and_old_temp_only_inside_runner_work(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runner = root / "actions-runner"
            checkout = runner / "_work" / "awaken" / "awaken"
            target = checkout / "target" / "debug"
            target.mkdir(parents=True)
            artifact = target / "huge.bin"
            artifact.write_bytes(b"t" * 16384)
            source = checkout / "Cargo.toml"
            source.write_text("[workspace]\n", encoding="utf-8")

            temp_dir = runner / "_work" / "_temp"
            temp_dir.mkdir(parents=True)
            now = 1_700_000_000.0
            old_temp = temp_dir / "old-bundle"
            old_temp.mkdir()
            (old_temp / "stale.bin").write_bytes(b"o" * 4096)
            _set_mtime(old_temp, now - 7200)
            fresh_temp = temp_dir / "active-script.sh"
            fresh_temp.write_bytes(b"#!/bin/sh\n")
            _set_mtime(fresh_temp, now - 300)

            readings = iter([
                (38 * GIB, 228 * GIB),  # before reclaim
                (38 * GIB, 228 * GIB),  # after diag/gate-tmp (still below 40)
                (72 * GIB, 228 * GIB),  # after target + old temp reclaim
            ])
            code, report = check_runner_disk.check_disk(
                path=checkout,
                min_free_gb=40.0,
                warn_free_gb=60.0,
                reclaim_root=runner,
                stale_days=3.0,
                dry_run=False,
                reclaim_workspace_target=True,
                usage_fn=lambda _: next(readings),
                now=now,
            )
            self.assertEqual(code, 0)
            self.assertEqual(report["status"], "ok")
            self.assertFalse((checkout / "target").exists())
            self.assertFalse(old_temp.exists())
            self.assertTrue(fresh_temp.exists(), "active _work/_temp entry must be preserved")
            self.assertTrue(source.exists(), "checkout sources must never be deleted")
            self.assertEqual(report["reclaimed_bytes"], 16384 + 4096)

    def test_reclaim_workspace_target_refuses_checkout_outside_runner_work(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runner = root / "actions-runner"
            (runner / "_work").mkdir(parents=True)
            dev_checkout = root / "developer-repo"
            dev_target = dev_checkout / "target"
            dev_target.mkdir(parents=True)
            (dev_target / "keep.o").write_bytes(b"keep")

            readings = iter([
                (30 * GIB, 200 * GIB),
                (30 * GIB, 200 * GIB),
                (30 * GIB, 200 * GIB),
            ])
            code, report = check_runner_disk.check_disk(
                path=dev_checkout,
                min_free_gb=40.0,
                warn_free_gb=60.0,
                reclaim_root=runner,
                stale_days=3.0,
                dry_run=False,
                reclaim_workspace_target=True,
                usage_fn=lambda _: next(readings),
            )
            self.assertEqual(code, 1)
            self.assertTrue((dev_target / "keep.o").exists(), "must never touch target outside runner _work")
            self.assertTrue(any("outside runner _work root" in msg for msg in report["skipped_items"]))

    def test_reclaim_workspace_target_skips_when_diag_reclaim_already_suffices(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runner = root / "actions-runner"
            diag = runner / "_diag"
            diag.mkdir(parents=True)
            now = 1_700_000_000.0
            old_worker = diag / "Worker_old.log"
            old_worker.write_bytes(b"x" * 2048)
            _set_mtime(old_worker, now - 5 * 86400)
            checkout = runner / "_work" / "awaken" / "awaken"
            target = checkout / "target"
            target.mkdir(parents=True)
            (target / "warm.rlib").write_bytes(b"warm")

            readings = iter([
                (35 * GIB, 200 * GIB),  # before
                (45 * GIB, 200 * GIB),  # after diag reclaim -> already >= 40 GiB
                (45 * GIB, 200 * GIB),  # final check
            ])
            code, report = check_runner_disk.check_disk(
                path=checkout,
                min_free_gb=40.0,
                warn_free_gb=60.0,
                reclaim_root=runner,
                stale_days=3.0,
                dry_run=False,
                reclaim_workspace_target=True,
                usage_fn=lambda _: next(readings),
                now=now,
            )
            self.assertEqual(code, 0)
            self.assertFalse(old_worker.exists())
            self.assertTrue((target / "warm.rlib").exists(), "must preserve warm target when diag reclaim sufficed")


if __name__ == "__main__":
    strict_unittest_main()
