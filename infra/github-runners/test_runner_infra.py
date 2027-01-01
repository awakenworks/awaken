#!/usr/bin/env python3
"""Offline unit tests for Awaken's declarative GitHub Actions runner IaC."""

from __future__ import annotations

import configparser
import io
import json
import os
import plistlib
import subprocess
import sys
import tempfile
import time
import unittest
import xml.etree.ElementTree as ET
from collections import namedtuple
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

INFRA_DIR = Path(__file__).resolve().parent
REPO_ROOT = INFRA_DIR.parent.parent

sys.path.insert(0, str(INFRA_DIR))
import runner_doctor as doctor  # noqa: E402
import runner_health as health  # noqa: E402


class RunnerInfraManifestTests(unittest.TestCase):
    def test_manifest_schema_and_templates_exist(self) -> None:
        manifest = doctor.load_manifest(INFRA_DIR / "manifest.toml")
        errors = doctor.validate_manifest(manifest, base_dir=INFRA_DIR)
        self.assertEqual(errors, [], f"Manifest validation errors: {errors}")

    def test_canonical_label_contract_matches_all_five_profiles(self) -> None:
        manifest = doctor.load_manifest(INFRA_DIR / "manifest.toml")
        profiles = manifest["profiles"]
        self.assertEqual(
            profiles["linux-native-heavy"]["labels"],
            [
                "self-hosted",
                "linux",
                "x64",
                "awaken-full-gate",
                "awaken-heavy",
                "cap-base",
                "cap-podman",
                "cap-cluster",
                "cap-formal",
            ],
        )
        self.assertEqual(
            profiles["linux-wsl2"]["labels"],
            [
                "self-hosted",
                "linux",
                "x64",
                "awaken-full-gate",
                "awaken-wsl2",
                "cap-base",
                "cap-podman",
                "cap-formal",
            ],
        )
        self.assertEqual(
            profiles["linux-base"]["labels"],
            ["self-hosted", "linux", "x64", "awaken-full-gate", "cap-base"],
        )
        self.assertEqual(
            profiles["macos-arm64"]["labels"],
            ["self-hosted", "macos", "arm64", "awaken-mac", "cap-mac"],
        )
        self.assertEqual(
            profiles["windows-x64"]["labels"],
            ["self-hosted", "windows", "x64", "awaken-win", "cap-win"],
        )

    def test_linux_base_profile_excludes_podman_docker_formal_and_k3d(self) -> None:
        manifest = doctor.load_manifest(INFRA_DIR / "manifest.toml")
        base_prof = manifest["profiles"]["linux-base"]
        req = set(base_prof["required_tools"])
        for heavy_tool in ("podman", "docker", "docker-buildx", "kani", "tla2tools", "tlapm", "k3d"):
            self.assertNotIn(heavy_tool, req)
        for base_tool in ("cargo", "rustup", "cargo-nextest", "node", "system-node", "pnpm", "python3", "sccache", "bwrap"):
            self.assertIn(base_tool, req)
        self.assertEqual(doctor.resolve_profile_name("base"), "linux-base")

        # Audit on linux-base must not include podman user linger or wsl2 checks.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "home"
            (home / ".cargo").mkdir(parents=True)
            (home / ".cargo" / "config.toml").write_text(
                '[build]\nrustc-wrapper = "sccache"\nincremental = false\njobs = 8\n'
                "[net]\nretry = 5\n[http]\ntimeout = 120\n",
                encoding="utf-8",
            )
            report = doctor.run_audit(
                manifest,
                "base",
                runner_dir=root / "srv" / "runner",
                work_folder=root / "srv" / "work",
                home_dir=home,
                base_dir=INFRA_DIR,
            )
            check_names = {c["name"] for c in report["checks"]}
            self.assertNotIn("linux_user_linger", check_names)
            self.assertNotIn("wsl2_python_toolcache", check_names)
            self.assertNotIn("wsl2_root_mount_shared", check_names)

    def test_shell_scripts_pass_bash_syntax_check(self) -> None:
        errors = doctor.validate_shell_scripts(base_dir=INFRA_DIR)
        self.assertEqual(errors, [], f"Shell syntax errors: {errors}")

    def test_all_infra_files_pass_secret_scanner(self) -> None:
        sys.path.insert(0, str(REPO_ROOT / "scripts" / "ci"))
        import check_secrets  # noqa: E402

        findings: list[str] = []
        for path in sorted(INFRA_DIR.rglob("*")):
            if not path.is_file() or "__pycache__" in path.parts:
                continue
            text = path.read_text(encoding="utf-8")
            for hit in check_secrets.scan_text(text, path.suffix):
                findings.append(f"{path.relative_to(INFRA_DIR)}:{hit}")
        self.assertEqual(findings, [], f"Secret scanner findings: {findings}")


class RunnerDoctorCheckTests(unittest.TestCase):
    def setUp(self) -> None:
        self.manifest = doctor.load_manifest(INFRA_DIR / "manifest.toml")

    def test_work_folder_rejects_inside_home_and_ancestor_cargo_config(self) -> None:
        policy = self.manifest["profiles"]["linux-wsl2"]["work_folder_policy"]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_home = root / "home" / "runner"
            (fake_home / ".cargo").mkdir(parents=True)
            (fake_home / ".cargo" / "config.toml").write_text("[net]\nretry = 5\n", encoding="utf-8")

            bad_work = fake_home / "actions-runner" / "_work"
            bad_work.mkdir(parents=True)
            res_bad = doctor.check_work_folder_policy(bad_work, fake_home, policy)
            self.assertEqual(res_bad.status, "FAIL")
            self.assertIn("inside HOME", res_bad.detail)
            self.assertIn("ancestor Cargo config", res_bad.detail)

            good_work = root / "srv" / "awaken-runner" / "_work"
            good_work.mkdir(parents=True)
            res_good = doctor.check_work_folder_policy(good_work, fake_home, policy)
            self.assertEqual(res_good.status, "PASS")

    def test_runner_json_crlf_detection(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            runner_dir = Path(tmp)
            payload = {"agentName": "wsl2-test", "workFolder": "_work"}

            crlf_bytes = (json.dumps(payload, indent=2).replace("\n", "\r\n") + "\r\n").encode("utf-8")
            (runner_dir / ".runner").write_bytes(crlf_bytes)
            res_bad = doctor.check_runner_json(runner_dir)
            self.assertEqual(res_bad.status, "FAIL")
            self.assertIn("CRLF", res_bad.detail)

            lf_bom_bytes = b"\xef\xbb\xbf" + (json.dumps(payload, indent=2) + "\n").encode("utf-8")
            (runner_dir / ".runner").write_bytes(lf_bom_bytes)
            res_good = doctor.check_runner_json(runner_dir, expected_work_folder=runner_dir / "_work")
            self.assertEqual(res_good.status, "PASS")

    def test_cargo_pip_and_git_config_drift_checks(self) -> None:
        prof = self.manifest["profiles"]["linux-wsl2"]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cargo_cfg = root / "config.toml"
            cargo_cfg.write_text(
                '[build]\nrustc-wrapper = "/usr/local/bin/sccache"\nincremental = false\njobs = 6\n'
                "[net]\nretry = 5\ngit-fetch-with-cli = true\n"
                "[http]\ntimeout = 120\n",
                encoding="utf-8",
            )
            self.assertEqual(doctor.check_cargo_config(cargo_cfg, prof["cargo_config"]).status, "PASS")

            cargo_cfg.write_text("[build]\nincremental = true\n[net]\nretry = 2\n", encoding="utf-8")
            self.assertEqual(doctor.check_cargo_config(cargo_cfg, prof["cargo_config"]).status, "WARN")

            pip_cfg = root / "pip.conf"
            pip_cfg.write_text(
                "[global]\nindex-url = https://pypi.tuna.tsinghua.edu.cn/simple\ntimeout = 60\nretries = 5\n",
                encoding="utf-8",
            )
            self.assertEqual(doctor.check_pip_config(pip_cfg, prof["pip_config"]).status, "PASS")

            git_cfg = root / ".gitconfig"
            git_cfg.write_text(
                "[http]\n\tversion = HTTP/1.1\n\tpostBuffer = 524288000\n\tlowSpeedTime = 120\n",
                encoding="utf-8",
            )
            self.assertEqual(doctor.check_git_config(prof["git_config"], git_config_path=git_cfg).status, "PASS")

            win_prof = self.manifest["profiles"]["windows-x64"]
            self.assertEqual(doctor.check_git_config(win_prof["git_config"], git_config_path=git_cfg).status, "WARN")
            git_cfg.write_text(
                "[core]\n\tlongpaths = true\n\tautocrlf = false\n"
                "[http]\n\tversion = HTTP/1.1\n\tpostBuffer = 524288000\n\tlowSpeedTime = 120\n",
                encoding="utf-8",
            )
            self.assertEqual(doctor.check_git_config(win_prof["git_config"], git_config_path=git_cfg).status, "PASS")

    def test_wsl2_python_toolcache_symlink_and_ctypes_check(self) -> None:
        wsl_cfg = self.manifest["profiles"]["linux-wsl2"]["wsl2_specific"]
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / "_work"
            res_missing = doctor.check_wsl2_python_toolcache(work, wsl_cfg)
            self.assertEqual(res_missing.status, "FAIL")

            bin_dir = work / "_tool" / "Python" / "3.12.3" / "x64" / "bin"
            bin_dir.mkdir(parents=True)
            os.symlink(sys.executable, bin_dir / "python3")
            (work / "_tool" / "Python" / "3.12.3" / "x64.complete").write_text("", encoding="utf-8")

            res_ok = doctor.check_wsl2_python_toolcache(work, wsl_cfg)
            self.assertEqual(res_ok.status, "PASS", res_ok.detail)

    def test_reclaim_prunes_stale_only_and_honors_dry_run(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            runner_dir = Path(tmp) / "runner"
            work_dir = Path(tmp) / "work"
            diag = runner_dir / "_diag"
            temp_root = work_dir / "_temp"
            diag.mkdir(parents=True)
            temp_root.mkdir(parents=True)

            now = time.time()
            old_diag = diag / "Worker_old.log"
            new_diag = diag / "Worker_new.log"
            old_temp = temp_root / "stale-dir"
            new_temp = temp_root / "active-dir"
            old_diag.write_text("old log payload", encoding="utf-8")
            new_diag.write_text("fresh log payload", encoding="utf-8")
            old_temp.mkdir()
            (old_temp / "blob.bin").write_bytes(b"0" * 128)
            new_temp.mkdir()
            (new_temp / "keep.bin").write_bytes(b"1" * 64)

            ten_days_ago = now - (10 * 86400)
            os.utime(old_diag, (ten_days_ago, ten_days_ago))
            os.utime(old_temp, (ten_days_ago, ten_days_ago))

            dry = doctor.reclaim_runner_space(runner_dir, work_dir, 7, 2, dry_run=True, now=now)
            self.assertEqual(dry["removed_count"], 2)
            self.assertTrue(old_diag.exists())
            self.assertTrue(old_temp.exists())

            applied = doctor.reclaim_runner_space(runner_dir, work_dir, 7, 2, dry_run=False, now=now)
            self.assertEqual(applied["removed_count"], 2)
            self.assertFalse(old_diag.exists())
            self.assertFalse(old_temp.exists())
            self.assertTrue(new_diag.exists())
            self.assertTrue(new_temp.exists())

    def test_github_label_conformance_evaluation(self) -> None:
        expected = self.manifest["profiles"]["linux-native-heavy"]["labels"]
        good_payload = {
            "runners": [
                {
                    "name": "linux-awaken-full-gate",
                    "labels": [{"name": lbl} for lbl in expected],
                }
            ]
        }
        res_ok = doctor.evaluate_github_runner_labels(good_payload, expected, "linux-awaken-full-gate")
        self.assertEqual(res_ok.status, "PASS")

        bad_payload = {
            "runners": [
                {
                    "name": "linux-awaken-full-gate",
                    "labels": [{"name": "self-hosted"}, {"name": "linux"}, {"name": "x64"}],
                }
            ]
        }
        res_bad = doctor.evaluate_github_runner_labels(bad_payload, expected, "linux-awaken-full-gate")
        self.assertEqual(res_bad.status, "FAIL")
        self.assertIn("awaken-heavy", res_bad.detail)

    def test_macos_pmset_sleep_prevention_check(self) -> None:
        pass_sleep_zero = doctor.parse_macos_pmset_sleep(
            "Currently in use:\n disksleep 0\n sleep                0 (sleep prevented by powerd)\n"
        )
        self.assertEqual(pass_sleep_zero.status, "PASS")

        pass_disabled = doctor.parse_macos_pmset_sleep(
            "Currently in use:\n sleep                10\n SleepDisabled        1\n"
        )
        self.assertEqual(pass_disabled.status, "PASS")

        warn_enabled = doctor.parse_macos_pmset_sleep(
            "Currently in use:\n sleep                15\n SleepDisabled        0\n"
        )
        self.assertEqual(warn_enabled.status, "WARN")
        self.assertIn("sleep=15", warn_enabled.detail)
        self.assertIn("pmset -c sleep 0", warn_enabled.remediation)

        warn_missing = doctor.parse_macos_pmset_sleep("System-wide power settings:\n")
        self.assertEqual(warn_missing.status, "WARN")


class PreflightSmokeTests(unittest.TestCase):
    def setUp(self) -> None:
        self.manifest = doctor.load_manifest(INFRA_DIR / "manifest.toml")
        self.disk_usage_type = namedtuple("usage", ["total", "used", "free"])

    def _gib(self, amount: float):
        free_bytes = int(amount * (1024**3))
        total_bytes = max(free_bytes * 2, 100 * (1024**3))
        return self.disk_usage_type(total=total_bytes, used=total_bytes - free_bytes, free=free_bytes)

    def test_preflight_smoke_passes_when_all_probes_healthy(self) -> None:
        def fake_run(cmd, **_kwargs):
            if cmd[0] == "git":
                return subprocess.CompletedProcess(
                    cmd, 0, stdout="deadbeef1234567890abcdef\tHEAD\n", stderr=""
                )
            if cmd[0].endswith("docker") and cmd[1] == "info":
                return subprocess.CompletedProcess(cmd, 0, stdout="Server Version: 27.0\n", stderr="")
            if cmd[0].endswith("k3d") and cmd[1] == "version":
                return subprocess.CompletedProcess(cmd, 0, stdout="k3d version v5.7.4\n", stderr="")
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        def fake_which(name: str) -> str | None:
            return f"/usr/bin/{name}" if name in ("git", "docker", "k3d") else None

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            report = doctor.run_preflight_smoke(
                self.manifest,
                repo_url="https://github.com/awakenworks/awaken",
                min_free_gib=20.0,
                workspace_dir=root,
                temp_dir=root,
                home_dir=root,
                require_container=True,
                require_k3d=True,
                env={},
                which_fn=fake_which,
                run_fn=fake_run,
                disk_usage_fn=lambda _p: self._gib(64.0),
                sccache_probe=lambda _u, _t: (False, "offline"),
            )

        self.assertTrue(report["passed"], report)
        self.assertEqual(report["failed_count"], 0)
        by_name = {c["name"]: c for c in report["checks"]}
        self.assertEqual(by_name["github_https_reachability"]["status"], "PASS")
        self.assertEqual(by_name["disk_headroom"]["status"], "PASS")
        self.assertIn("local-disk", by_name["sccache_backend"]["detail"])
        self.assertEqual(by_name["container_engine"]["status"], "PASS")
        self.assertEqual(by_name["container_images"]["status"], "PASS")
        self.assertEqual(by_name["k3d"]["status"], "PASS")

    def test_preflight_smoke_fails_when_required_sandbox_base_image_missing(self) -> None:
        required_images = doctor.load_required_container_images()
        self.assertGreaterEqual(len(required_images), 5)
        missing_image = required_images[0]

        def fake_run(cmd, **_kwargs):
            if cmd[0] == "git":
                return subprocess.CompletedProcess(
                    cmd, 0, stdout="deadbeef1234567890abcdef\tHEAD\n", stderr=""
                )
            if cmd[0].endswith("docker") and cmd[1] == "info":
                return subprocess.CompletedProcess(cmd, 0, stdout="Server Version: 27.0\n", stderr="")
            if cmd[0].endswith("docker") and cmd[1:3] == ["image", "inspect"]:
                rc = 1 if cmd[3] == missing_image else 0
                return subprocess.CompletedProcess(cmd, rc, stdout="", stderr="No such image")
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        def fake_which(name: str) -> str | None:
            return f"/usr/bin/{name}" if name in ("git", "docker") else None

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            report = doctor.run_preflight_smoke(
                self.manifest,
                repo_url="https://github.com/awakenworks/awaken",
                min_free_gib=20.0,
                workspace_dir=root,
                temp_dir=root,
                home_dir=root,
                require_container=True,
                require_k3d=False,
                env={},
                which_fn=fake_which,
                run_fn=fake_run,
                disk_usage_fn=lambda _p: self._gib(64.0),
                sccache_probe=lambda _u, _t: (False, "offline"),
            )

        self.assertFalse(report["passed"])
        by_name = {c["name"]: c for c in report["checks"]}
        self.assertEqual(by_name["container_images"]["status"], "FAIL")
        self.assertIn(missing_image, by_name["container_images"]["detail"])
        self.assertIn(f"docker pull {missing_image}", by_name["container_images"]["remediation"])

    def test_preflight_smoke_github_connection_reset_surfaces_proxy_remediation(self) -> None:
        def fake_run(cmd, **_kwargs):
            if cmd[0] == "git":
                return subprocess.CompletedProcess(
                    cmd,
                    128,
                    stdout="",
                    stderr="fatal: unable to access 'https://github.com/awakenworks/awaken/': Recv failure: Connection reset by peer",
                )
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            report = doctor.run_preflight_smoke(
                self.manifest,
                workspace_dir=root,
                temp_dir=root,
                home_dir=root,
                env={},
                which_fn=lambda name: f"/usr/bin/{name}" if name == "git" else None,
                run_fn=fake_run,
                disk_usage_fn=lambda _p: self._gib(50.0),
                sccache_probe=lambda _u, _t: (False, "offline"),
            )

        self.assertFalse(report["passed"])
        self.assertEqual(report["failed_count"], 1)
        by_name = {c["name"]: c for c in report["checks"]}
        gh_chk = by_name["github_https_reachability"]
        self.assertEqual(gh_chk["status"], "FAIL")
        self.assertIn("Connection reset by peer", gh_chk["detail"])
        self.assertIn("HTTPS_PROXY", gh_chk["remediation"])
        self.assertIn("http.version HTTP/1.1", gh_chk["remediation"])
        self.assertEqual(by_name["container_engine"]["status"], "SKIP")
        self.assertEqual(by_name["k3d"]["status"], "SKIP")

    def test_preflight_smoke_low_disk_failure(self) -> None:
        def fake_run(cmd, **_kwargs):
            return subprocess.CompletedProcess(cmd, 0, stdout="abcdef123456\tHEAD\n", stderr="")

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            ws = root / "ws"
            tmp_dir = root / "tmp"
            ws.mkdir()
            tmp_dir.mkdir()

            def fake_disk_usage(path: Path):
                if path == ws.resolve():
                    return self._gib(8.5)
                return self._gib(45.0)

            report = doctor.run_preflight_smoke(
                self.manifest,
                min_free_gib=20.0,
                workspace_dir=ws,
                temp_dir=tmp_dir,
                home_dir=root,
                env={},
                which_fn=lambda name: f"/usr/bin/{name}" if name == "git" else None,
                run_fn=fake_run,
                disk_usage_fn=fake_disk_usage,
                sccache_probe=lambda _u, _t: (False, "offline"),
            )

        self.assertFalse(report["passed"])
        by_name = {c["name"]: c for c in report["checks"]}
        disk_chk = by_name["disk_headroom"]
        self.assertEqual(disk_chk["status"], "FAIL")
        self.assertIn("8.5 GiB free", disk_chk["detail"])
        self.assertIn("reclaim", disk_chk["remediation"])

    def test_preflight_smoke_cli_json_output_and_exit_code(self) -> None:
        fake_report = {
            "mode": "preflight-smoke",
            "profile": None,
            "repo_url": "https://github.com/awakenworks/awaken",
            "workspace_dir": "/tmp/ws",
            "temp_dir": "/tmp",
            "min_free_gib": 25.0,
            "require_container": False,
            "require_k3d": False,
            "passed": True,
            "failed_count": 0,
            "warn_count": 0,
            "checks": [
                {"name": "github_https_reachability", "status": "PASS", "detail": "HEAD reachable"},
                {"name": "disk_headroom", "status": "PASS", "detail": "workspace=80.0 GiB"},
            ],
        }
        buf = io.StringIO()
        with mock.patch.object(doctor, "run_preflight_smoke", return_value=fake_report), redirect_stdout(buf):
            rc = doctor.main(["--preflight-smoke", "--min-free-gib", "25", "--json"])
        self.assertEqual(rc, 0)
        parsed = json.loads(buf.getvalue())
        self.assertEqual(parsed["mode"], "preflight-smoke")
        self.assertTrue(parsed["passed"])
        self.assertEqual(parsed["min_free_gib"], 25.0)

        failing_report = {**fake_report, "passed": False, "failed_count": 1}
        buf_fail = io.StringIO()
        with mock.patch.object(doctor, "run_preflight_smoke", return_value=failing_report), redirect_stdout(buf_fail):
            rc_fail = doctor.main(["--preflight-smoke", "--json"])
        self.assertEqual(rc_fail, 1)
        self.assertFalse(json.loads(buf_fail.getvalue())["passed"])


class ProvisionDryRunTests(unittest.TestCase):
    def test_provision_linux_dry_run_all_profiles_and_home_rejection(self) -> None:
        script = INFRA_DIR / "provision-linux.sh"
        with tempfile.TemporaryDirectory() as tmp:
            outside_runner = Path(tmp) / "srv" / "runner"
            outside_work = Path(tmp) / "srv" / "work"

            for profile in ("native-heavy", "wsl2", "base"):
                proc = subprocess.run(
                    [
                        "bash",
                        str(script),
                        "--profile",
                        profile,
                        "--runner-dir",
                        str(outside_runner),
                        "--work-folder",
                        str(outside_work),
                        "--proxy",
                        "http://127.0.0.1:10808",
                        "--sccache-endpoint",
                        "http://192.168.96.16:9000",
                        "--dry-run",
                    ],
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertIn("[dry-run] would ensure file:", proc.stdout)
                if profile == "base":
                    self.assertIn("skipping rootless podman wrapper", proc.stdout)
                else:
                    self.assertIn("rootless podman", proc.stdout)

            # WSL2 must refuse work_folder inside $HOME.
            bad_home_work = Path.home() / "bad-wsl2-work"
            proc_bad = subprocess.run(
                [
                    "bash",
                    str(script),
                    "--profile",
                    "wsl2",
                    "--runner-dir",
                    str(outside_runner),
                    "--work-folder",
                    str(bad_home_work),
                    "--dry-run",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(proc_bad.returncode, 0)
            self.assertIn("inside HOME", proc_bad.stderr)

    def test_provision_macos_dry_run(self) -> None:
        script = INFRA_DIR / "provision-macos.sh"
        with tempfile.TemporaryDirectory() as tmp:
            proc = subprocess.run(
                [
                    "bash",
                    str(script),
                    "--runner-dir",
                    str(Path(tmp) / "runner"),
                    "--work-folder",
                    str(Path(tmp) / "work"),
                    "--min-free-gb",
                    "35",
                    "--dry-run",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("com.awaken.runner-disk-guard.plist", proc.stdout)

    def test_provision_aliyun_oss_dry_run_and_validation(self) -> None:
        script = INFRA_DIR / "sccache-server" / "provision-aliyun-oss.sh"
        proc_syntax = subprocess.run(
            ["bash", "-n", str(script)],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc_syntax.returncode, 0, proc_syntax.stderr)

        proc = subprocess.run(
            [
                "bash",
                str(script),
                "--bucket",
                "awaken-sccache-hk",
                "--region",
                "cn-hongkong",
                "--expire-days",
                "14",
                "--dry-run",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("oss://awaken-sccache-hk", proc.stdout)
        self.assertIn("aliyun oss lifecycle", proc.stdout)
        self.assertIn("AwakenSccacheRW-awaken-sccache-hk", proc.stdout)
        self.assertIn("AwakenSccacheRO-awaken-sccache-hk", proc.stdout)

        proc_bad = subprocess.run(
            ["bash", str(script), "--bucket", "INVALID_BUCKET", "--dry-run"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertNotEqual(proc_bad.returncode, 0)

    def test_select_sccache_backend_self_test(self) -> None:
        selector = INFRA_DIR / "select_sccache_backend.py"
        proc = subprocess.run(
            [sys.executable, str(selector), "--self-test"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)

    def test_podman_wrapper_disables_http_proxy_for_build_with_loopback_proxy(self) -> None:
        import re
        import socket

        provision_src = (INFRA_DIR / "provision-linux.sh").read_text(encoding="utf-8")
        match = re.search(r"cat <<'WRAP'\n(.*?)\nWRAP\n", provision_src, re.DOTALL)
        self.assertIsNotNone(match, "WRAP heredoc not found in provision-linux.sh")
        wrapper_src = match.group(1) + "\n"

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            wrapper = root / "podman"
            wrapper.write_text(wrapper_src, encoding="utf-8")
            wrapper.chmod(0o755)

            syn = subprocess.run(["bash", "-n", str(wrapper)], capture_output=True, text=True, check=False)
            self.assertEqual(syn.returncode, 0, syn.stderr)

            fake_real = root / "real-podman"
            fake_real.write_text(
                "#!/usr/bin/env bash\n"
                'printf "HTTP_PROXY=%s\\n" "${HTTP_PROXY:-}"\n'
                'printf "ARGS:"\n'
                'for a in "$@"; do printf " [%s]" "$a"; done\n'
                'printf "\\n"\n',
                encoding="utf-8",
            )
            fake_real.chmod(0o755)

            # Bind an ephemeral local TCP listener to simulate host loopback proxy (e.g. v2rayN).
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
                listener.bind(("127.0.0.1", 0))
                listener.listen(5)
                proxy_port = listener.getsockname()[1]

                base_env = {
                    "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                    "AWAKEN_PODMAN_REAL_BIN": str(fake_real),
                    "AWAKEN_PODMAN_PROXY_PORT": str(proxy_port),
                }

                # 1. `podman build ...` with injected loopback proxy -> injects `--http-proxy=false` right after `build`
                #    while keeping HTTP_PROXY set for host podman image pulls.
                res_build = subprocess.run(
                    [str(wrapper), "build", "-t", "img:test", "."],
                    env=base_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res_build.returncode, 0, res_build.stderr)
                self.assertIn(f"HTTP_PROXY=http://127.0.0.1:{proxy_port}", res_build.stdout)
                self.assertIn("ARGS: [build] [--http-proxy=false] [-t] [img:test] [.]", res_build.stdout)

                # 2. Explicit `--http-proxy=true` or `--http-proxy` override is preserved untouched.
                for override in ("--http-proxy=true", "--http-proxy"):
                    res_override = subprocess.run(
                        [str(wrapper), "build", override, "-t", "img:test", "."],
                        env=base_env,
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    self.assertEqual(res_override.returncode, 0, res_override.stderr)
                    self.assertNotIn("[--http-proxy=false]", res_override.stdout)
                    self.assertIn(f"[{override}]", res_override.stdout)

                # 3. Non-`build` commands (`pull`, `run`) keep host proxy without `--http-proxy=false`.
                res_pull = subprocess.run(
                    [str(wrapper), "pull", "alpine:latest"],
                    env=base_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res_pull.returncode, 0, res_pull.stderr)
                self.assertIn(f"HTTP_PROXY=http://127.0.0.1:{proxy_port}", res_pull.stdout)
                self.assertIn("ARGS: [pull] [alpine:latest]", res_pull.stdout)

                # 4. Inherited non-loopback proxy -> does NOT inject `--http-proxy=false`.
                res_remote_proxy = subprocess.run(
                    [str(wrapper), "build", "-t", "img:test", "."],
                    env={**base_env, "HTTPS_PROXY": "http://10.0.0.5:3128"},
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res_remote_proxy.returncode, 0, res_remote_proxy.stderr)
                self.assertIn("ARGS: [build] [-t] [img:test] [.]", res_remote_proxy.stdout)

                # 5. Inherited loopback proxy (`localhost`) -> DOES inject `--http-proxy=false`.
                res_inherited_lb = subprocess.run(
                    [str(wrapper), "build", "-t", "img:test", "."],
                    env={**base_env, "HTTPS_PROXY": "http://localhost:8080"},
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res_inherited_lb.returncode, 0, res_inherited_lb.stderr)
                self.assertIn("ARGS: [build] [--http-proxy=false] [-t] [img:test] [.]", res_inherited_lb.stdout)

    def test_add_node_self_test_and_sync_labels_dry_run(self) -> None:
        add_node = INFRA_DIR / "add-node.sh"
        self.assertTrue(os.access(add_node, os.X_OK), "add-node.sh must be executable")
        proc = subprocess.run(
            [str(add_node), "--self-test"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn("add-node.sh self-test passed", proc.stdout)

        # Verify custom --repo override and canonical label list in --sync-labels-only --dry-run
        proc_sync = subprocess.run(
            [
                str(add_node),
                "--sync-labels-only",
                "--profile",
                "native-heavy",
                "--runner-id",
                "99",
                "--repo",
                "example-org/example-repo",
                "--dry-run",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc_sync.returncode, 0, proc_sync.stderr)
        self.assertIn("repos/example-org/example-repo/actions/runners/99/labels", proc_sync.stdout)
        for cap in ("cap-base", "cap-podman", "cap-cluster", "cap-formal", "awaken-heavy"):
            self.assertIn(f"labels[]={cap}", proc_sync.stdout)


def _age_tree(path: Path, timestamp: float) -> None:
    for root, dirs, files in os.walk(path, topdown=False, followlinks=False):
        root_p = Path(root)
        for name in files:
            p = root_p / name
            if not p.is_symlink():
                os.utime(p, (timestamp, timestamp))
        for name in dirs:
            p = root_p / name
            if not p.is_symlink():
                os.utime(p, (timestamp, timestamp))
    if not path.is_symlink():
        os.utime(path, (timestamp, timestamp))


class RunnerHealthTests(unittest.TestCase):
    def setUp(self) -> None:
        self.manifest = health.load_manifest(INFRA_DIR / "manifest.toml")
        self.gib = health.GIB

    def test_all_four_runner_environments_and_manifest_profiles_produce_valid_json(self) -> None:
        expected_platforms = {
            "linux-native-heavy": ("linux-bare-metal", "linux_cargo_intermediates"),
            "linux-base": ("linux-bare-metal", "linux_stale_temp"),
            "linux-wsl2": ("linux-wsl2", "wsl2_vhdx_and_storage"),
            "macos-arm64": ("macos-arm64", "macos_build_caches"),
            "windows-x64": ("windows-x64", "windows_temp_and_cargo_cache"),
        }
        seen_platforms: set[str] = set()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for profile_name, (platform_kind, expected_diag) in expected_platforms.items():
                runner_root = root / profile_name / "runner"
                (runner_root / "_work").mkdir(parents=True)
                code, report = health.run_health_check(
                    self.manifest,
                    profile_name,
                    path=runner_root,
                    runner_root=runner_root,
                    home_dir=root / profile_name / "home",
                    apply=False,
                    usage_fn=lambda _p: (120 * self.gib, 250 * self.gib),
                    liveness_probe=lambda p, k, _r, _cfg: health.CheckResult(
                        "runner_liveness", "PASS", f"mock active {p}/{k}"
                    ),
                    env={"TMPDIR": str(root / "tmp"), "TEMP": str(root / "tmp")},
                    which_fn=lambda _name: None,
                )
                self.assertEqual(code, 0, report)
                parsed = json.loads(json.dumps(report))
                self.assertEqual(parsed["profile"], profile_name)
                self.assertEqual(parsed["platform_kind"], platform_kind)
                self.assertEqual(parsed["status"], "ok")
                self.assertEqual(parsed["mode"], "dry-run")
                self.assertEqual(parsed["labels"], self.manifest["profiles"][profile_name]["labels"])
                diag_names = {d["name"] for d in parsed["diagnostics"]}
                self.assertIn(expected_diag, diag_names)
                seen_platforms.add(platform_kind)

        self.assertEqual(seen_platforms, {"linux-bare-metal", "linux-wsl2", "macos-arm64", "windows-x64"})
        self.assertEqual(health.resolve_profile_name("linux-bare-metal", self.manifest), "linux-native-heavy")
        self.assertEqual(health.resolve_profile_name("wsl2", self.manifest), "linux-wsl2")
        self.assertEqual(health.detect_host_profile(self.manifest, host_platform="darwin"), "macos-arm64")
        self.assertEqual(health.detect_host_profile(self.manifest, host_platform="win32"), "windows-x64")
        self.assertEqual(
            health.detect_host_profile(self.manifest, host_platform="linux", proc_version="Linux microsoft-standard-WSL2"),
            "linux-wsl2",
        )
        # Fallback to 40/60 GiB when a manifest omits explicit thresholds.
        self.assertEqual(health.resolve_thresholds({"fleet": {}}, {}), (40.0, 60.0))

    def test_dry_run_reports_reclaimable_bytes_without_deleting_anything(self) -> None:
        now = 1_750_000_000.0
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runner = root / "actions-runner"
            diag = runner / "_diag"
            pages = diag / "pages"
            pages.mkdir(parents=True)
            temp_dir = runner / "_work" / "_temp"
            temp_dir.mkdir(parents=True)
            checkout = runner / "_work" / "awaken" / "awaken"
            target = checkout / "target" / "debug"
            target.mkdir(parents=True)

            old_worker = diag / "Worker_old.log"
            old_worker.write_bytes(b"w" * 4096)
            os.utime(old_worker, (now - 10 * 86400, now - 10 * 86400))

            old_page = pages / "old_page.log"
            old_page.write_bytes(b"p" * 2048)
            os.utime(old_page, (now - 10 * 86400, now - 10 * 86400))

            old_temp = temp_dir / "stale-job"
            old_temp.mkdir()
            (old_temp / "junk.bin").write_bytes(b"t" * 1024)
            _age_tree(old_temp, now - 7200)

            target_blob = target / "artifact.bin"
            target_blob.write_bytes(b"a" * 8192)
            _age_tree(checkout / "target", now - 7200)

            code, report = health.run_health_check(
                self.manifest,
                "linux-base",
                path=checkout,
                runner_root=runner,
                home_dir=root / "home",
                apply=False,
                usage_fn=lambda _p: (35 * self.gib, 200 * self.gib),
                now=now,
                liveness_probe=lambda *_args: health.CheckResult("runner_liveness", "PASS", "mock active"),
                env={"TMPDIR": str(root / "tmp")},
                which_fn=lambda _n: None,
            )
            self.assertEqual(code, 0)
            self.assertEqual(report["status"], "warn")
            self.assertTrue(report["reclaim"]["dry_run"])
            self.assertTrue(report["reclaim"]["triggered"])
            self.assertEqual(report["reclaim"]["reclaimable_bytes"], 4096 + 2048 + 1024 + 8192)
            self.assertEqual(report["reclaim"]["reclaimed_bytes"], 0)
            self.assertTrue(all(not item["deleted"] for item in report["reclaim"]["items"]))
            for surviving in (old_worker, old_page, old_temp, target_blob):
                self.assertTrue(surviving.exists(), f"--dry-run must never delete {surviving}")

    def test_apply_prunes_stale_and_enforces_symlinks_active_grace_and_containment(self) -> None:
        now = 1_750_000_000.0
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runner = root / "actions-runner"
            diag = runner / "_diag"
            diag.mkdir(parents=True)
            temp_dir = runner / "_work" / "_temp"
            temp_dir.mkdir(parents=True)

            # 1. Stale vs active (<1h) vs symlink inside _diag
            stale_worker = diag / "Worker_stale.log"
            stale_worker.write_bytes(b"s" * 4096)
            os.utime(stale_worker, (now - 10 * 86400, now - 10 * 86400))

            active_worker = diag / "Worker_active.log"
            active_worker.write_bytes(b"a" * 512)
            os.utime(active_worker, (now - 600, now - 600))

            precious_file = root / "precious.txt"
            precious_file.write_text("do-not-delete", encoding="utf-8")
            diag_symlink = diag / "Worker_link.log"
            diag_symlink.symlink_to(precious_file)

            # 2. Stale vs active (<1h) vs symlink inside _work/_temp
            stale_temp = temp_dir / "old-temp"
            stale_temp.mkdir()
            (stale_temp / "old.bin").write_bytes(b"o" * 2048)
            _age_tree(stale_temp, now - 7200)

            fresh_temp = temp_dir / "fresh-temp"
            fresh_temp.write_bytes(b"fresh")
            os.utime(fresh_temp, (now - 300, now - 300))

            temp_symlink = temp_dir / "link-temp"
            temp_symlink.symlink_to(precious_file)

            # 3. Stale runner-contained target/, active (<1h) runner target/, and symlink target/
            stale_checkout = runner / "_work" / "awaken" / "stale-repo"
            (stale_checkout / "target" / "debug").mkdir(parents=True)
            (stale_checkout / "target" / "debug" / "big.rlib").write_bytes(b"b" * 16384)
            (stale_checkout / "Cargo.toml").write_text("[workspace]\n", encoding="utf-8")
            _age_tree(stale_checkout / "target", now - 7200)

            active_checkout = runner / "_work" / "awaken" / "active-repo"
            (active_checkout / "target" / "debug").mkdir(parents=True)
            active_obj = active_checkout / "target" / "debug" / "live.rlib"
            active_obj.write_bytes(b"l" * 1024)
            _age_tree(active_checkout / "target", now - 7200)
            os.utime(active_obj, (now - 120, now - 120))  # nested file modified 2m ago

            precious_dir = root / "precious-target"
            precious_dir.mkdir()
            (precious_dir / "keep.txt").write_text("safe", encoding="utf-8")
            sym_checkout = runner / "_work" / "awaken" / "sym-repo"
            sym_checkout.mkdir(parents=True)
            (sym_checkout / "target").symlink_to(precious_dir)

            # 4. Path outside <runner_root>/_work with its own target/
            outside_repo = root / "developer-checkout"
            (outside_repo / "target").mkdir(parents=True)
            outside_obj = outside_repo / "target" / "keep.o"
            outside_obj.write_bytes(b"outside")
            _age_tree(outside_repo / "target", now - 10 * 86400)

            # Above warn threshold -> --apply must NOT touch anything.
            code_ok, rep_ok = health.run_health_check(
                self.manifest,
                "linux-base",
                path=outside_repo,
                runner_root=runner,
                home_dir=root / "home",
                apply=True,
                usage_fn=lambda _p: (90 * self.gib, 200 * self.gib),
                now=now,
                liveness_probe=lambda *_args: health.CheckResult("runner_liveness", "PASS", "mock active"),
                env={"TMPDIR": str(root / "tmp")},
                which_fn=lambda _n: None,
            )
            self.assertEqual(code_ok, 0)
            self.assertFalse(rep_ok["reclaim"]["attempted"])
            self.assertTrue(stale_worker.exists())

            # Below warn threshold -> --apply prunes stale runner artifacts only.
            readings = iter([
                (35 * self.gib, 200 * self.gib),  # before
                (38 * self.gib, 200 * self.gib),  # after tier 1 (still < 50 GiB warn)
                (65 * self.gib, 200 * self.gib),  # after pruning stale_checkout/target
            ])
            code_apply, rep_apply = health.run_health_check(
                self.manifest,
                "linux-base",
                path=outside_repo,
                runner_root=runner,
                home_dir=root / "home",
                apply=True,
                usage_fn=lambda _p: next(readings),
                now=now,
                liveness_probe=lambda *_args: health.CheckResult("runner_liveness", "PASS", "mock active"),
                env={"TMPDIR": str(root / "tmp")},
                which_fn=lambda _n: None,
            )
            self.assertEqual(code_apply, 0)
            self.assertEqual(rep_apply["status"], "ok")
            self.assertTrue(rep_apply["reclaim"]["attempted"])
            self.assertEqual(rep_apply["reclaim"]["reclaimed_bytes"], 4096 + 2048 + 16384)
            # Pruned stale runner items
            self.assertFalse(stale_worker.exists())
            self.assertFalse(stale_temp.exists())
            self.assertFalse((stale_checkout / "target").exists())
            self.assertTrue((stale_checkout / "Cargo.toml").exists())
            # Preserved active (<1h), symlinks, and outside-work paths
            self.assertTrue(active_worker.exists())
            self.assertTrue(fresh_temp.exists())
            self.assertTrue(active_obj.exists())
            self.assertTrue(diag_symlink.is_symlink())
            self.assertTrue(temp_symlink.is_symlink())
            self.assertTrue((sym_checkout / "target").is_symlink())
            self.assertEqual(precious_file.read_text(encoding="utf-8"), "do-not-delete")
            self.assertEqual((precious_dir / "keep.txt").read_text(encoding="utf-8"), "safe")
            self.assertTrue(outside_obj.exists())
            self.assertTrue(any("outside runner _work root" in msg for msg in rep_apply["reclaim"]["skipped_items"]))

    def test_apply_preserves_warm_target_when_tier1_reclaim_restores_warn_headroom(self) -> None:
        now = 1_750_000_000.0
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runner = root / "actions-runner"
            diag = runner / "_diag"
            diag.mkdir(parents=True)
            old_worker = diag / "Worker_old.log"
            old_worker.write_bytes(b"w" * 2048)
            os.utime(old_worker, (now - 10 * 86400, now - 10 * 86400))

            checkout = runner / "_work" / "awaken" / "awaken"
            (checkout / "target").mkdir(parents=True)
            warm_obj = checkout / "target" / "warm.rlib"
            warm_obj.write_bytes(b"warm")
            _age_tree(checkout / "target", now - 7200)

            readings = iter([
                (35 * self.gib, 200 * self.gib),  # before reclaim (< 50 GiB warn)
                (55 * self.gib, 200 * self.gib),  # after tier 1 (>= 50 GiB warn -> keep warm target)
            ])
            code, report = health.run_health_check(
                self.manifest,
                "linux-base",
                path=checkout,
                runner_root=runner,
                home_dir=root / "home",
                apply=True,
                usage_fn=lambda _p: next(readings),
                now=now,
                liveness_probe=lambda *_a: health.CheckResult("runner_liveness", "PASS", "mock active"),
                env={"TMPDIR": str(root / "tmp")},
                which_fn=lambda _n: None,
            )
            self.assertEqual(code, 0)
            self.assertEqual(report["status"], "ok")
            self.assertFalse(old_worker.exists())
            self.assertTrue(warm_obj.exists(), "must preserve warm target when Tier 1 restored headroom")

    def test_liveness_probes_exit_codes_and_strict_cli_parsing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runner = root / "runner"
            runner.mkdir()
            (runner / ".runner").write_text('{"agentName": "r1", "workFolder": "_work"}\n', encoding="utf-8")

            # Mocked liveness per OS: Windows running service -> PASS; registered dead macOS -> FAIL.
            win_prof = self.manifest["profiles"]["windows-x64"]
            win_ok = health.probe_runner_liveness(
                "windows-x64",
                "windows-x64",
                runner,
                win_prof,
                host_platform="win32",
                which_fn=lambda name: "powershell.exe" if name == "powershell" else None,
                run_fn=lambda cmd, **_kw: subprocess.CompletedProcess(cmd, 0, stdout="actions.runner.awaken.win\n", stderr=""),
            )
            self.assertEqual(win_ok.status, "PASS")

            mac_prof = self.manifest["profiles"]["macos-arm64"]
            mac_dead = health.probe_runner_liveness(
                "macos-arm64",
                "macos-arm64",
                runner,
                mac_prof,
                host_platform="darwin",
                which_fn=lambda name: "/bin/launchctl" if name == "launchctl" else None,
                run_fn=lambda cmd, **_kw: subprocess.CompletedProcess(cmd, 0, stdout="-\t0\tcom.apple.Finder\n", stderr=""),
            )
            self.assertEqual(mac_dead.status, "FAIL")

            # Warning exit code: 0 by default, 2 with --fail-on-warn; below-min -> 1.
            isolated_env = {"TMPDIR": str(root / "tmp")}
            rc_warn_0, _ = health.run_health_check(
                self.manifest,
                "linux-base",
                path=runner,
                runner_root=runner,
                home_dir=root / "home",
                fail_on_warn=False,
                usage_fn=lambda _p: (40 * self.gib, 200 * self.gib),
                liveness_probe=lambda *_a: health.CheckResult("runner_liveness", "PASS", "ok"),
                env=isolated_env,
                which_fn=lambda _n: None,
            )
            rc_warn_2, _ = health.run_health_check(
                self.manifest,
                "linux-base",
                path=runner,
                runner_root=runner,
                home_dir=root / "home",
                fail_on_warn=True,
                usage_fn=lambda _p: (40 * self.gib, 200 * self.gib),
                liveness_probe=lambda *_a: health.CheckResult("runner_liveness", "PASS", "ok"),
                env=isolated_env,
                which_fn=lambda _n: None,
            )
            rc_fail_1, _ = health.run_health_check(
                self.manifest,
                "linux-base",
                path=runner,
                runner_root=runner,
                home_dir=root / "home",
                usage_fn=lambda _p: (10 * self.gib, 200 * self.gib),
                liveness_probe=lambda *_a: health.CheckResult("runner_liveness", "PASS", "ok"),
                env=isolated_env,
                which_fn=lambda _n: None,
            )
            self.assertEqual((rc_warn_0, rc_warn_2, rc_fail_1), (0, 2, 1))

            # CLI JSON output + allow_abbrev=False + mutually exclusive --dry-run/--apply
            out = io.StringIO()
            with mock.patch.object(
                health.runner_disk, "disk_usage_bytes", return_value=(120 * self.gib, 250 * self.gib)
            ), mock.patch.object(
                health, "probe_runner_liveness", return_value=health.CheckResult("runner_liveness", "PASS", "ok")
            ), redirect_stdout(out):
                cli_rc = health.main(["--profile", "linux-base", "--path", tmp, "--dry-run", "--json"])
            self.assertEqual(cli_rc, 0)
            self.assertEqual(json.loads(out.getvalue())["profile"], "linux-base")

            for bad_argv in (["--min-free-g", "10"], ["--dry-run", "--apply"], ["--min-free-gb", "-1"]):
                with self.assertRaises(SystemExit) as ctx, redirect_stderr(io.StringIO()):
                    health.main(bad_argv)
                self.assertEqual(ctx.exception.code, 2)

    def test_scheduled_maintenance_templates_exist_and_parse_cleanly(self) -> None:
        templates_dir = INFRA_DIR / "templates"

        # 1 & 2. Linux bare-metal & WSL2 systemd service + daily timer
        svc_path = templates_dir / "awaken-runner-health.service"
        timer_path = templates_dir / "awaken-runner-health.timer"
        self.assertTrue(svc_path.is_file(), f"missing {svc_path}")
        self.assertTrue(timer_path.is_file(), f"missing {timer_path}")

        svc_parser = configparser.ConfigParser(interpolation=None, strict=True)
        svc_parser.read_string(svc_path.read_text(encoding="utf-8"))
        self.assertTrue(svc_parser.has_section("Unit"))
        self.assertTrue(svc_parser.has_section("Service"))
        self.assertIn("runner_health.py --apply", svc_parser.get("Service", "ExecStart"))

        timer_parser = configparser.ConfigParser(interpolation=None, strict=True)
        timer_parser.read_string(timer_path.read_text(encoding="utf-8"))
        self.assertEqual(timer_parser.get("Timer", "Unit"), "awaken-runner-health.service")
        self.assertEqual(timer_parser.get("Timer", "OnCalendar"), "daily")

        # 3. macOS arm64 launchd daily plist (valid XML + plistlib)
        plist_path = templates_dir / "com.awaken.runner-health.plist"
        self.assertTrue(plist_path.is_file(), f"missing {plist_path}")
        plist_bytes = plist_path.read_bytes()
        ET.fromstring(plist_bytes)
        plist_data = plistlib.loads(plist_bytes)
        self.assertEqual(plist_data["Label"], "com.awaken.runner-health")
        self.assertIn("StartCalendarInterval", plist_data)
        prog_args = plist_data["ProgramArguments"]
        self.assertTrue(any(a.endswith("runner_health.py") for a in prog_args))
        self.assertIn("--apply", prog_args)
        self.assertIn("macos-arm64", prog_args)

        # 4. Windows x64 Task Scheduler PowerShell installer
        ps1_path = templates_dir / "install-runner-health-task.ps1"
        self.assertTrue(ps1_path.is_file(), f"missing {ps1_path}")
        ps1_text = ps1_path.read_text(encoding="utf-8")
        self.assertIn("runner_health.py", ps1_text)
        self.assertIn("--apply", ps1_text)
        self.assertIn("runner_health.py --apply", ps1_text)
        self.assertIn("New-ScheduledTaskTrigger -Daily", ps1_text)
        self.assertIn("windows-x64", ps1_text)


if __name__ == "__main__":
    unittest.main(verbosity=2)
