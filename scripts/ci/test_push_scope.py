#!/usr/bin/env python3
"""Unit tests for scripts/ci/push_scope.py."""

from __future__ import annotations

import contextlib
import io
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import push_scope
from _strict_unittest import main as strict_unittest_main


def _clean_git_env() -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(
        GIT_CONFIG_GLOBAL=os.devnull,
        GIT_CONFIG_NOSYSTEM="1",
        GIT_TERMINAL_PROMPT="0",
    )
    return env


def _git(repo: Path, *args: str) -> str:
    result = subprocess.run(
        ["git", "-C", str(repo), *args],
        env=_clean_git_env(),
        capture_output=True,
        text=True,
        check=True,
    )
    return result.stdout.strip()


def _init_repo(repo: Path) -> None:
    repo.mkdir(parents=True, exist_ok=True)
    _git(repo, "init", "--quiet", "-b", "main")
    _git(repo, "config", "user.name", "push-scope-test")
    _git(repo, "config", "user.email", "test@example.invalid")
    _git(repo, "config", "commit.gpgsign", "false")


class PushScopeTests(unittest.TestCase):
    def test_evaluate_paths_domain_isolation(self) -> None:
        # Docs-only edit triggers only docs
        for domain, expected in (
            ("docs", True),
            ("rust", False),
            ("public-api", False),
            ("frontend", False),
            ("sdk-smoke", False),
        ):
            decision = push_scope.evaluate_paths(domain, ["docs/design/foo.md"], "abc1234567")
            self.assertEqual(decision.should_run, expected, f"docs edit -> {domain}")

        # Rust crate edit triggers rust and public-api, not docs, frontend, or sdk-smoke
        for domain, expected in (
            ("docs", False),
            ("rust", True),
            ("public-api", True),
            ("frontend", False),
            ("sdk-smoke", False),
        ):
            decision = push_scope.evaluate_paths(domain, ["crates/sdk/foo/src/lib.rs"], "abc1234567")
            self.assertEqual(decision.should_run, expected, f"rust edit -> {domain}")

        # Frontend web edit triggers only frontend
        for domain, expected in (
            ("docs", False),
            ("rust", False),
            ("public-api", False),
            ("frontend", True),
            ("sdk-smoke", False),
        ):
            decision = push_scope.evaluate_paths(domain, ["web/src/App.tsx"], "abc1234567")
            self.assertEqual(decision.should_run, expected, f"web edit -> {domain}")

        # Public API snapshot edit triggers public-api
        self.assertTrue(push_scope.evaluate_paths("public-api", ["public-api/awaken-core.txt"], "abc1234567").should_run)

    def test_global_config_changes_fail_closed_for_all_domains(self) -> None:
        global_files = (
            "Cargo.toml",
            "Cargo.lock",
            "package.json",
            "pnpm-lock.yaml",
            "scripts/ci/push_scope.py",
            "scripts/ci/hooks.yml",
            "scripts/ci/check-all.sh",
            ".config/rust-tests.toml",
            "lefthook.yml",
        )
        for changed in global_files:
            for domain in push_scope.DOMAINS:
                decision = push_scope.evaluate_paths(domain, [changed], "abc1234567")
                self.assertTrue(decision.should_run, f"{changed} must trigger {domain}")
                self.assertIn("root/workspace/CI config", decision.reason)

    def test_infra_and_workflow_changes_skip_unrelated_heavy_domains(self) -> None:
        # Runner IaC and workflow edits must not trigger heavy Rust/public-api/frontend/sdk-smoke builds
        for path in ("infra/github-runners/manifest.toml", ".github/workflows/quality.yml", "scripts/ci/check_runner_disk.py"):
            for domain in ("docs", "rust", "public-api", "frontend", "sdk-smoke"):
                decision = push_scope.evaluate_paths(domain, [path], "abc1234567")
                self.assertFalse(decision.should_run, f"{path} should not trigger {domain}")

        # Rust gate script edits still trigger rust, while skipping frontend
        self.assertTrue(push_scope.evaluate_paths("rust", ["scripts/ci/check-rust.sh"], "abc1234567").should_run)
        self.assertFalse(push_scope.evaluate_paths("frontend", ["scripts/ci/check-rust.sh"], "abc1234567").should_run)
        # Frontend gate script edits still trigger frontend, while skipping rust
        self.assertTrue(push_scope.evaluate_paths("frontend", ["scripts/ci/check-frontend.sh"], "abc1234567").should_run)
        self.assertFalse(push_scope.evaluate_paths("rust", ["scripts/ci/check-frontend.sh"], "abc1234567").should_run)

    def test_real_git_repo_merge_base_and_skip_vs_run(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            _init_repo(repo)
            (repo / "docs").mkdir()
            (repo / "web").mkdir()
            (repo / "docs" / "intro.md").write_text("# Intro\n", encoding="utf-8")
            (repo / "web" / "app.ts").write_text("export const x = 1;\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "--quiet", "-m", "initial")
            base_sha = _git(repo, "rev-parse", "HEAD")
            _git(repo, "update-ref", "refs/remotes/origin/main", base_sha)

            # Commit a docs-only change
            (repo / "docs" / "intro.md").write_text("# Updated\n", encoding="utf-8")
            _git(repo, "add", "docs/intro.md")
            _git(repo, "commit", "--quiet", "-m", "docs update")

            docs_decision = push_scope.decide(repo, "docs")
            rust_decision = push_scope.decide(repo, "rust")
            frontend_decision = push_scope.decide(repo, "frontend")
            self.assertTrue(docs_decision.should_run)
            self.assertFalse(rust_decision.should_run)
            self.assertFalse(frontend_decision.should_run)

            # Verify CLI skips rust cleanly without running child command
            marker = Path(tmp) / "ran.marker"
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                rc = push_scope.main([
                    "--root", str(repo),
                    "--domain", "rust",
                    "--",
                    sys.executable, "-c", f"import pathlib; pathlib.Path({str(marker)!r}).write_text('ran')",
                ])
            self.assertEqual(rc, 0)
            self.assertFalse(marker.exists(), "skipped domain must not run command")
            self.assertIn("↷ push-scope: rust unaffected", out.getvalue())

            # Verify CLI runs docs and preserves exact nonzero exit status
            rc = push_scope.main([
                "--root", str(repo),
                "--domain", "docs",
                "--",
                sys.executable, "-c", f"import pathlib, sys; pathlib.Path({str(marker)!r}).write_text('ran'); sys.exit(17)",
            ])
            self.assertEqual(rc, 17)
            self.assertTrue(marker.exists())

    def test_dirty_working_tree_triggers_domain(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            _init_repo(repo)
            (repo / "docs").mkdir()
            (repo / "docs" / "a.md").write_text("a\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "--quiet", "-m", "initial")
            _git(repo, "update-ref", "refs/remotes/origin/main", _git(repo, "rev-parse", "HEAD"))

            # Untracked frontend file makes frontend domain run (fail-closed on local uncertainty)
            (repo / "web").mkdir()
            (repo / "web" / "new.tsx").write_text("export {};\n", encoding="utf-8")
            self.assertTrue(push_scope.decide(repo, "frontend").should_run)
            self.assertFalse(push_scope.decide(repo, "rust").should_run)

    def test_head_tilde_1_fallback_and_unresolvable_fail_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            _init_repo(repo)
            (repo / "docs").mkdir()
            (repo / "docs" / "a.md").write_text("v1\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "--quiet", "-m", "root")

            # Root commit only and no origin/main -> cannot resolve HEAD~1 -> fail closed
            root_only = push_scope.decide(repo, "frontend")
            self.assertTrue(root_only.should_run)
            self.assertIn("fail-closed", root_only.reason)

            # Add second commit touching only docs -> HEAD~1 fallback works
            (repo / "docs" / "a.md").write_text("v2\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "--quiet", "-m", "docs")
            self.assertTrue(push_scope.decide(repo, "docs").should_run)
            self.assertFalse(push_scope.decide(repo, "frontend").should_run)

    def test_non_git_directory_fails_closed_and_explain_mode(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                rc = push_scope.main(["--root", tmp, "--domain", "rust", "--explain"])
            self.assertEqual(rc, 0)
            self.assertIn("RUN", out.getvalue())
            self.assertIn("fail-closed", out.getvalue())

    def test_public_api_narrows_to_snapshotted_crate_closure_and_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            _init_repo(repo)
            # Layout:
            # - sdk-api (api_snapshot = true) -> depends on sdk-shared (renamed dep)
            # - sdk-shared (no api_snapshot) -> depends on target-dep (target cfg dep)
            # - target-dep (no api_snapshot)
            # - internal-app (no api_snapshot, depends on sdk-api, NOT depended on by sdk-api)
            crates = {
                "crates/sdk/api": (
                    '[package]\nname = "sdk-api"\nversion = "0.1.0"\n'
                    '[package.metadata.awaken]\nproduct = "sdk"\napi_snapshot = true\n'
                    '[dependencies]\nshared = { package = "sdk-shared", path = "../shared" }\n'
                ),
                "crates/sdk/shared": (
                    '[package]\nname = "sdk-shared"\nversion = "0.1.0"\n'
                    '[target.\'cfg(unix)\'.dependencies]\ntarget-dep = { path = "../target-dep" }\n'
                ),
                "crates/sdk/target-dep": (
                    '[package]\nname = "target-dep"\nversion = "0.1.0"\n'
                ),
                "crates/apps/internal-app": (
                    '[package]\nname = "internal-app"\nversion = "0.1.0"\n'
                    '[dependencies]\nsdk-api = { path = "../../sdk/api" }\n'
                ),
                "crates/sdk/examples-unpub": (
                    '[package]\nname = "sdk-examples-unpub"\nversion = "0.1.0"\npublish = false\n'
                    '[package.metadata.awaken]\nproduct = "sdk"\n'
                ),
            }
            for rel, manifest in crates.items():
                (repo / rel / "src").mkdir(parents=True)
                (repo / rel / "Cargo.toml").write_text(manifest, encoding="utf-8")
                (repo / rel / "src" / "lib.rs").write_text("pub fn v() -> u32 { 1 }\n", encoding="utf-8")
            (repo / "public-api").mkdir()
            (repo / "public-api" / "sdk-api.txt").write_text("pub fn sdk_api::v() -> u32\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "--quiet", "-m", "initial workspace")
            _git(repo, "update-ref", "refs/remotes/origin/main", _git(repo, "rev-parse", "HEAD"))

            # 1. Pure internal crate .rs edit: skips public-api, still runs rust
            internal_edit = ["crates/apps/internal-app/src/lib.rs"]
            api_dec = push_scope.evaluate_paths("public-api", internal_edit, "abc1234", root=repo)
            rust_dec = push_scope.evaluate_paths("rust", internal_edit, "abc1234", root=repo)
            self.assertFalse(api_dec.should_run, api_dec.reason)
            self.assertIn("outside public-api snapshot closure", api_dec.reason)
            self.assertTrue(rust_dec.should_run)

            # 2. Snapshotted crate .rs edit: runs public-api
            sdk_dec = push_scope.evaluate_paths("public-api", ["crates/sdk/api/src/lib.rs"], "abc1234", root=repo)
            self.assertTrue(sdk_dec.should_run)
            self.assertIn("sdk-api", sdk_dec.reason)

            # 3. Direct & transitive upstream dependencies of snapshotted crate: runs public-api
            for upstream_path, expected_crate in (
                ("crates/sdk/shared/src/lib.rs", "sdk-shared"),
                ("crates/sdk/target-dep/src/lib.rs", "target-dep"),
            ):
                dec = push_scope.evaluate_paths("public-api", [upstream_path], "abc1234", root=repo)
                self.assertTrue(dec.should_run, upstream_path)
                self.assertIn(expected_crate, dec.reason)

            # 4. Fail-closed cases: Cargo.toml, Cargo.lock, snapshot txt, non-.rs asset, unowned crate path
            for fail_closed_path in (
                "crates/apps/internal-app/Cargo.toml",
                "Cargo.toml",
                "Cargo.lock",
                "public-api/sdk-api.txt",
                "crates/apps/internal-app/assets/schema.json",
                "crates/ghost/src/lib.rs",
            ):
                dec = push_scope.evaluate_paths("public-api", [fail_closed_path], "abc1234", root=repo)
                self.assertTrue(dec.should_run, f"must fail closed for {fail_closed_path}")

            # 5. Real git commit touching internal-app -> decide() skips public-api and runs rust
            (repo / "crates/apps/internal-app/src/lib.rs").write_text("pub fn v() -> u32 { 2 }\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "--quiet", "-m", "edit internal app")
            self.assertFalse(push_scope.decide(repo, "public-api").should_run)
            self.assertTrue(push_scope.decide(repo, "rust").should_run)

            # 6. Orphan snapshot file fails closed even for internal crate edit
            orphan = repo / "public-api" / "orphan-crate.txt"
            orphan.write_text("pub mod orphan\n", encoding="utf-8")
            self.assertTrue(
                push_scope.evaluate_paths("public-api", internal_edit, "abc1234", root=repo).should_run
            )
            orphan.unlink()

            # 7. Unselected publishable SDK crate fails closed
            unselected = repo / "crates/sdk/unselected"
            (unselected / "src").mkdir(parents=True)
            (unselected / "Cargo.toml").write_text(
                '[package]\nname = "sdk-unselected"\nversion = "0.1.0"\n'
                '[package.metadata.awaken]\nproduct = "sdk"\n',
                encoding="utf-8",
            )
            self.assertTrue(
                push_scope.evaluate_paths("public-api", internal_edit, "abc1234", root=repo).should_run
            )

    def test_sdk_smoke_domain_triggers_isolation_and_fail_closed(self) -> None:
        # TS & Python SDK dependency, canary, toolset, oracle, and smoke-script paths trigger sdk-smoke.
        for path in (
            "e2e/package.json",
            "e2e/package-lock.json",
            "e2e/managed_agent_toolset_semantics_e2e.mjs",
            "e2e/conformance/sdk_latest_canary.mjs",
            "e2e/conformance/sdk_latest_canary_lib.mjs",
            "e2e/conformance/sdk_latest_canary.test.mjs",
            "packages/managed-sdk-oracle/package.json",
            "packages/managed-sdk-oracle/src/cli.mjs",
            "packages/managed-sdk-oracle/python/oracle.py",
            "packages/managed-sdk-oracle/python/requirements.lock",
            "packages/managed-sdk-oracle/config/python-anchors.json",
            "contracts/anthropic-managed/python-upstream-oracle.generated.json",
            "crates/platform/protocols/awaken-protocol-managed/contracts/sdk-support.generated.json",
            "scripts/ci/check-sdk-toolset-smoke.sh",
        ):
            decision = push_scope.evaluate_paths("sdk-smoke", [path], "abc1234567")
            self.assertTrue(decision.should_run, f"{path} must trigger sdk-smoke")
            self.assertIn("sdk-smoke", decision.reason)

        # Unrelated docs, Rust, web, E2E, and gate-script edits skip sdk-smoke.
        for path in (
            "docs/design/foo.md",
            "crates/sdk/foo/src/lib.rs",
            "crates/platform/protocols/awaken-protocol-managed/src/lib.rs",
            "web/src/App.tsx",
            "e2e/managed_e2e.mjs",
            "scripts/ci/check-rust.sh",
            "scripts/ci/check-frontend.sh",
            "scripts/ci/check-docs.sh",
        ):
            decision = push_scope.evaluate_paths("sdk-smoke", [path], "abc1234567")
            self.assertFalse(decision.should_run, f"{path} must skip sdk-smoke")

        # Global config edits fail closed for sdk-smoke too.
        for global_path in (
            "package.json",
            "pnpm-lock.yaml",
            "pnpm-workspace.yaml",
            "lefthook.yml",
            "scripts/ci/hooks.yml",
            "scripts/ci/push_scope.py",
        ):
            decision = push_scope.evaluate_paths("sdk-smoke", [global_path], "abc1234567")
            self.assertTrue(decision.should_run, f"{global_path} must fail closed for sdk-smoke")
            self.assertIn("root/workspace/CI config", decision.reason)

        # Real git repo merge-base check: e2e/package-lock.json runs sdk-smoke, skips docs/rust/frontend.
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            _init_repo(repo)
            (repo / "e2e").mkdir()
            (repo / "docs").mkdir()
            (repo / "e2e" / "package-lock.json").write_text('{"lockfileVersion": 3}\n', encoding="utf-8")
            (repo / "docs" / "intro.md").write_text("# Intro\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "--quiet", "-m", "initial")
            _git(repo, "update-ref", "refs/remotes/origin/main", _git(repo, "rev-parse", "HEAD"))

            (repo / "e2e" / "package-lock.json").write_text('{"lockfileVersion": 3, "name": "e2e"}\n', encoding="utf-8")
            _git(repo, "add", "e2e/package-lock.json")
            _git(repo, "commit", "--quiet", "-m", "bump e2e sdk lock")

            self.assertTrue(push_scope.decide(repo, "sdk-smoke").should_run)
            self.assertFalse(push_scope.decide(repo, "docs").should_run)
            self.assertFalse(push_scope.decide(repo, "rust").should_run)
            self.assertFalse(push_scope.decide(repo, "frontend").should_run)

            # Reset to docs-only commit and verify CLI skips sdk-smoke cleanly.
            _git(repo, "reset", "--hard", "--quiet", "refs/remotes/origin/main")
            (repo / "docs" / "intro.md").write_text("# Updated\n", encoding="utf-8")
            _git(repo, "add", "docs/intro.md")
            _git(repo, "commit", "--quiet", "-m", "docs only")

            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                rc = push_scope.main([
                    "--root", str(repo),
                    "--domain", "sdk-smoke",
                    "--",
                    sys.executable, "-c", "import sys; sys.exit(9)",
                ])
            self.assertEqual(rc, 0)
            self.assertIn("↷ push-scope: sdk-smoke unaffected", out.getvalue())

    def test_strict_arguments_refuse_unknown_and_abbreviated(self) -> None:
        for bad in (["--awaken-gate-argument-probe"], ["--domai", "rust"], ["--domain", "rust"]):
            with self.subTest(bad=bad), self.assertRaises(SystemExit) as ctx, contextlib.redirect_stderr(io.StringIO()):
                push_scope.main(bad)
            self.assertEqual(ctx.exception.code, 2)


if __name__ == "__main__":
    strict_unittest_main()
