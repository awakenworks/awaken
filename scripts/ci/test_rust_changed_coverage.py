#!/usr/bin/env python3
"""Focused tests for the early shift-left changed Rust line coverage runner."""
from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from _strict_unittest import main


@unittest.skipIf(os.name == "nt", "Bash orchestration is qualified in the Linux gate")
class RustChangedCoverageTests(unittest.TestCase):
    def exercise(
        self,
        case: str,
        arguments: list[str] | None = None,
        *,
        extra_env: dict[str, str] | None = None,
    ) -> tuple[int, list[dict], str, str]:
        root = Path(__file__).resolve().parents[2]
        with tempfile.TemporaryDirectory() as temporary:
            fixture = Path(temporary)
            scripts = fixture / "scripts/ci"
            scripts.mkdir(parents=True)
            for name in ("rust-changed-coverage.sh", "_provider_environment.sh"):
                shutil.copyfile(root / "scripts/ci" / name, scripts / name)
            binary = fixture / "bin"
            binary.mkdir()
            target = fixture / "cov-target"
            driver = binary / "driver"
            driver.write_text(
                f"#!{os.sys.executable}\n"
                + r"""
import json, os, pathlib, sys
name = pathlib.Path(sys.argv[0]).name
args = sys.argv[1:]
with open(os.environ['CALLS'], 'a', encoding='utf-8') as output:
    output.write(json.dumps({
        'name': name,
        'args': args,
        'target': os.environ.get('CARGO_TARGET_DIR'),
        'build': os.environ.get('CARGO_BUILD_BUILD_DIR'),
    }) + '\n')
case = os.environ['CASE']
if name == 'python3':
    if args == ['-c', 'import sys']:
        raise SystemExit(0)
    script = pathlib.Path(args[0]).name
    if script == 'check_changed_e2e_line_coverage.py':
        if '--print-rust-ignore-filename-regex' in args:
            print('rust-ignored')
        elif '--list-changed-packages' in args:
            if case in ('empty', 'test-only', 'test-only-many'):
                pass
            elif case == 'many':
                for idx in range(25):
                    print(f'awaken-crate-{idx:02d}')
            elif case == 'with-companion':
                print('awaken-cli')
                print('awaken-session-store')
            else:
                print('awaken-session-store')
                print('awaken-runtime-contract')
        elif '--list-changed-test-packages' in args:
            if case == 'test-only':
                print('awaken-session-store')
            elif case == 'test-only-many':
                for idx in range(25):
                    print(f'awaken-test-crate-{idx:02d}')
        else:
            if case == 'checker-fails':
                raise SystemExit(1)
elif name == 'cargo':
    if args[:2] == ['llvm-cov', 'nextest']:
        if case == 'cargo-fails':
            raise SystemExit(29)
        out = pathlib.Path(args[args.index('--output-path') + 1])
        out.write_text('DA:1,1\n', encoding='utf-8')
    elif args[:2] == ['nextest', 'run']:
        if case == 'cargo-fails':
            raise SystemExit(29)
""",
                encoding="utf-8",
            )
            driver.chmod(0o755)
            for name in ("cargo", "python3"):
                (binary / name).symlink_to(driver)
            environment = dict(
                os.environ,
                PATH=f"{binary}:{os.environ['PATH']}",
                AWAKEN_RUST_COVERAGE_TARGET_DIR=str(target),
                CASE=case,
                CALLS=str(fixture / "calls"),
            )
            if extra_env:
                environment.update(extra_env)
            result = subprocess.run(
                ["bash", "scripts/ci/rust-changed-coverage.sh", *(arguments or [])],
                cwd=fixture,
                env=environment,
                capture_output=True,
                text=True,
                timeout=15,
            )
            calls = (
                [
                    json.loads(line)
                    for line in (fixture / "calls").read_text(encoding="utf-8").splitlines()
                ]
                if (fixture / "calls").exists()
                else []
            )
            return result.returncode, calls, result.stdout, result.stderr

    def test_unknown_or_extra_arguments_refuse_before_any_work(self) -> None:
        for argv in (["--unknown"], ["--quick", "--full"]):
            with self.subTest(argv=argv):
                status, calls, _, stderr = self.exercise("passing", argv)
                self.assertEqual(status, 2)
                self.assertEqual(calls, [])
                self.assertIn("usage: scripts/ci/rust-changed-coverage.sh", stderr)

    def test_empty_rust_delta_exits_zero_without_invoking_cargo(self) -> None:
        status, calls, stdout, _ = self.exercise("empty", ["--quick"])
        self.assertEqual(status, 0)
        self.assertIn("no changed production Rust lines to measure", stdout)
        self.assertFalse(any(c["name"] == "cargo" for c in calls))

    def test_test_only_rust_delta_runs_nextest_without_llvm_cov(self) -> None:
        status, calls, stdout, _ = self.exercise("test-only", ["--quick"])
        self.assertEqual(status, 0)
        self.assertIn("changed Rust test-only crate(s)", stdout)
        cargo_calls = [c for c in calls if c["name"] == "cargo"]
        self.assertEqual(len(cargo_calls), 1)
        self.assertEqual(
            cargo_calls[0]["args"],
            ["nextest", "run", "--locked", "-p", "awaken-session-store"],
        )

        status_cap, calls_cap, stdout_cap, _ = self.exercise("test-only-many", ["--quick"])
        self.assertEqual(status_cap, 0)
        self.assertIn("exceed --quick cap", stdout_cap)
        self.assertFalse(any(c["name"] == "cargo" for c in calls_cap))

    def test_quick_mode_runs_changed_packages_and_enforces_dual_thresholds(self) -> None:
        status, calls, _, _ = self.exercise(
            "passing", ["--quick"], extra_env={"AWAKEN_COVERAGE_BASE": "abc123"}
        )
        self.assertEqual(status, 0)
        cargo_calls = [c for c in calls if c["name"] == "cargo"]
        self.assertEqual(len(cargo_calls), 1)
        cov_args = cargo_calls[0]["args"]
        self.assertEqual(cov_args[:3], ["llvm-cov", "nextest", "--locked"])
        self.assertEqual(
            [cov_args[i + 1] for i, v in enumerate(cov_args) if v == "-p"],
            ["awaken-session-store", "awaken-runtime-contract"],
        )
        self.assertEqual(cargo_calls[0]["target"], cargo_calls[0]["build"])
        checker = [
            c
            for c in calls
            if c["name"] == "python3"
            and c["args"][0].endswith("check_changed_e2e_line_coverage.py")
            and "--lcov-path" in c["args"]
        ]
        self.assertEqual(len(checker), 1)
        args = checker[0]["args"]
        self.assertEqual(args[args.index("--base") + 1], "abc123")
        self.assertEqual(args[args.index("--minimum") + 1], "0.70")
        self.assertEqual(args[args.index("--warn-below") + 1], "0.90")
        self.assertEqual(args[args.index("--min-changed-lines") + 1], "30")

    def test_quick_cap_defers_giant_diffs_while_full_mode_executes_all(self) -> None:
        status_q, calls_q, stdout_q, _ = self.exercise("many", ["--quick"])
        self.assertEqual(status_q, 0)
        self.assertIn("exceed --quick cap", stdout_q)
        self.assertFalse(any(c["name"] == "cargo" for c in calls_q))

        status_f, calls_f, _, _ = self.exercise("many", ["--full"])
        self.assertEqual(status_f, 0)
        cargo_calls = [c for c in calls_f if c["name"] == "cargo"]
        self.assertEqual(len(cargo_calls), 1)
        self.assertEqual(cargo_calls[0]["args"].count("-p"), 25)

    def test_companion_crates_build_awaken_sandbox_and_cli_features(self) -> None:
        status, calls, _, _ = self.exercise("with-companion", ["--quick"])
        self.assertEqual(status, 0)
        cargo_calls = [c for c in calls if c["name"] == "cargo"]
        self.assertEqual(len(cargo_calls), 2)
        self.assertEqual(
            cargo_calls[0]["args"],
            [
                "build",
                "--locked",
                "--quiet",
                "--features",
                "awaken-sandbox/hand",
                "-p",
                "awaken-sandbox",
                "--bin",
                "awaken-sandbox",
            ],
        )
        self.assertIn("awaken-cli/container-k8s", cargo_calls[1]["args"])

    def test_failures_propagate_nonzero(self) -> None:
        for case, expected in (("cargo-fails", 29), ("checker-fails", 1)):
            with self.subTest(case=case):
                status, _, _, _ = self.exercise(case, ["--quick"])
                self.assertEqual(status, expected)


if __name__ == "__main__":
    main()
