#!/usr/bin/env python3
"""Domain-aware pre-push router for ``push-qualification``.

Computes changed paths since the ``origin/main`` merge-base (falling back to
``HEAD~1`` when no ``origin/main`` ref exists, and including dirty working-tree
and index paths so local uncommitted state never silently bypasses a gate).
Fails closed (executes the wrapped command) whenever:

- the base revision or git diff cannot be resolved,
- the working tree has unmerged/conflict entries, or
- any root/workspace/CI config file changed (``Cargo.toml``, ``Cargo.lock``,
  ``package.json``, ``pnpm-lock.yaml``, ``scripts/ci/**``, ``.config/**``,
  ``lefthook.yml``, etc.).

Otherwise skips domains whose paths did not change with a single
``↷ push-scope: <domain> unaffected (no matching paths in <base>..HEAD)`` line.
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
import tomllib
from dataclasses import dataclass
from pathlib import Path

from generate_hooks import glob_matches

INPUT_GLOBS: tuple[str, ...] = (
    "scripts/ci/push_scope.py",
    "scripts/ci/test_push_scope.py",
)

ROOT = Path(__file__).resolve().parents[2]
DOMAINS = ("docs", "rust", "public-api", "frontend", "sdk-smoke")


@dataclass(frozen=True)
class ScopeDecision:
    domain: str
    should_run: bool
    reason: str
    base_label: str
    matched_paths: tuple[str, ...]
    changed_count: int


def _global_fail_closed_globs() -> tuple[str, ...]:
    return (
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        "deny.toml",
        "package.json",
        "pnpm-lock.yaml",
        "pnpm-workspace.yaml",
        ".config/**",
        "lefthook.yml",
        "scripts/ci/hooks.yml",
        "scripts/ci/generate_hooks.py",
        "scripts/ci/push_scope.py",
        "scripts/ci/check-all.sh",
    )


def _domain_globs(domain: str) -> tuple[str, ...]:
    if domain == "docs":
        return (
            "docs/**",
            "README.md",
            "CONTRIBUTING.md",
            "**/README.md",
            "**/*.md",
            "**/*.mdx",
            "examples/**",
            "scripts/generate-example-docs.mjs",
            "scripts/ci/check-docs.sh",
            "scripts/ci/check_doc_*.py",
            "scripts/ci/check_links*.py",
            "scripts/ci/check_wiki*.py",
            "formal/**",
        )
    if domain == "rust":
        return (
            "crates/**",
            "fuzz/**",
            "apps/**",
            "tests/**",
            "xtask/**",
            ".cargo/**",
            "e2e/fixtures/**",
            "examples/sdk-consumer/**",
            "formal/**",
            "contracts/**",
            "scripts/ci/check-rust.sh",
            "scripts/ci/rust_test_plan.py",
            "scripts/ci/crate_test.py",
            "scripts/ci/nextest_execution.py",
            "scripts/ci/check_formal*",
            "scripts/ci/formal_*",
            "scripts/ci/_cargo_target.sh",
            "scripts/ci/_rust_*",
            "**/*.rs",
            "**/Cargo.toml",
        )
    if domain == "public-api":
        return (
            "crates/**",
            "public-api/**",
            "fuzz/**",
            ".cargo/**",
            "scripts/ci/check_public_api*",
            "scripts/ci/rust_test_plan.py",
            "scripts/ci/_cargo_target.sh",
            "**/*.rs",
            "**/Cargo.toml",
        )
    if domain == "frontend":
        return (
            "web/**",
            "packages/**",
            "apps/**",
            "examples/application/**",
            "contracts/**",
            "scripts/generate-example-docs.mjs",
            "scripts/ci/check-frontend.sh",
            "scripts/ci/check_node_dependencies.py",
            "package-lock.json",
            "yarn.lock",
            "bun.lockb",
            "tsconfig*.json",
            "eslint*",
            "biome*",
            "prettier*",
            "vite*",
        )
    if domain == "sdk-smoke":
        return (
            "e2e/package.json",
            "e2e/package-lock.json",
            "e2e/managed_agent_toolset_semantics_e2e.mjs",
            "e2e/conformance/sdk_latest_canary*.mjs",
            "packages/managed-sdk-oracle/**",
            "contracts/anthropic-managed/**",
            "crates/platform/protocols/awaken-protocol-managed/contracts/**",
            "scripts/ci/check-sdk-toolset-smoke.sh",
        )
    raise ValueError(f"unknown domain: {domain}")


def _clean_git_env(root: Path) -> dict[str, str]:
    """Use the target repository's own git metadata without outer hook overrides."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    return env


def _run_git(root: Path, *args: str) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(
        ["git", "-C", str(root), *args],
        env=_clean_git_env(root),
        capture_output=True,
        check=False,
    )


def resolve_base(root: Path, explicit_base: str | None = None) -> tuple[str | None, str, str | None]:
    """Return ``(commit_sha, short_label, error_reason)``."""
    if explicit_base is not None:
        probe = _run_git(root, "rev-parse", "--verify", "--end-of-options", f"{explicit_base}^{{commit}}")
        if probe.returncode != 0:
            return None, explicit_base, f"cannot resolve explicit base {explicit_base!r}"
        sha = probe.stdout.decode("utf-8", errors="replace").strip()
        return sha, sha[:10], None

    merge_base = _run_git(root, "merge-base", "HEAD", "refs/remotes/origin/main")
    if merge_base.returncode == 0:
        sha = merge_base.stdout.decode("utf-8", errors="replace").strip()
        if sha:
            return sha, f"origin/main({sha[:10]})", None

    # Fallback to HEAD~1 when origin/main is absent (e.g., local-only repo)
    parent = _run_git(root, "rev-parse", "--verify", "HEAD~1^{commit}")
    if parent.returncode == 0:
        sha = parent.stdout.decode("utf-8", errors="replace").strip()
        if sha:
            return sha, f"HEAD~1({sha[:10]})", None

    return None, "unresolved", "cannot resolve origin/main merge-base or HEAD~1"


def collect_changed_paths(root: Path, base_sha: str) -> tuple[list[str] | None, str | None]:
    """Return sorted changed paths across ``base..HEAD`` plus dirty index/worktree."""
    unmerged = _run_git(root, "ls-files", "--unmerged", "-z")
    if unmerged.returncode != 0:
        return None, "git ls-files --unmerged failed"
    if unmerged.stdout:
        return None, "working tree has unmerged conflict entries"

    queries = (
        ("diff", "--no-renames", "--name-only", "-z", f"{base_sha}..HEAD", "--"),
        ("diff", "--cached", "--no-renames", "--name-only", "-z", "HEAD", "--"),
        ("diff", "--no-renames", "--name-only", "-z", "--"),
        ("ls-files", "--others", "--exclude-standard", "-z"),
    )
    paths: set[str] = set()
    for query in queries:
        result = _run_git(root, *query)
        if result.returncode != 0:
            return None, f"git {' '.join(query[:2])} failed (exit {result.returncode})"
        for raw in result.stdout.split(b"\0"):
            if raw:
                paths.add(os.fsdecode(raw))
    return sorted(paths), None


def _extract_workspace_deps(data: dict[str, object]) -> set[str]:
    """Collect declared normal and build dependency package names (all targets)."""
    deps: set[str] = set()

    def _collect(table: object) -> None:
        if not isinstance(table, dict):
            return
        for alias, spec in table.items():
            if not isinstance(alias, str):
                continue
            if isinstance(spec, dict) and isinstance(spec.get("package"), str):
                deps.add(spec["package"])
            else:
                deps.add(alias)

    for section in ("dependencies", "build-dependencies"):
        _collect(data.get(section))
    target_table = data.get("target")
    if isinstance(target_table, dict):
        for cfg_table in target_table.values():
            if isinstance(cfg_table, dict):
                for section in ("dependencies", "build-dependencies"):
                    _collect(cfg_table.get(section))
    return deps


def _public_api_crate_closure(root: Path) -> tuple[dict[str, str], set[str]] | None:
    """Return ``(crate_rel_dir -> package_name, closure_packages)`` or ``None`` to fail closed.

    ``closure_packages`` contains every crate declaring
    ``[package.metadata.awaken] api_snapshot = true`` (plus any crate matching a
    committed ``public-api/<crate>.txt`` snapshot) and every transitive workspace
    dependency reachable from them through normal or build dependencies.
    """
    crates_dir = root / "crates"
    if not crates_dir.is_dir():
        return None

    dir_to_pkg: dict[str, str] = {}
    pkg_to_dir: dict[str, str] = {}
    pkg_deps: dict[str, set[str]] = {}
    snapshotted: set[str] = set()

    for dirpath, dirnames, filenames in os.walk(crates_dir):
        dirnames[:] = sorted(d for d in dirnames if d != "target" and not d.startswith("."))
        if "Cargo.toml" not in filenames:
            continue
        manifest = Path(dirpath) / "Cargo.toml"
        try:
            data = tomllib.loads(manifest.read_text(encoding="utf-8"))
        except (OSError, tomllib.TOMLDecodeError):
            return None
        package = data.get("package")
        if not isinstance(package, dict):
            return None
        name = package.get("name")
        if not isinstance(name, str) or not name:
            return None
        rel_dir = manifest.parent.relative_to(root).as_posix()
        dir_to_pkg[rel_dir] = name
        pkg_to_dir[name] = rel_dir
        pkg_deps[name] = _extract_workspace_deps(data)

        metadata = package.get("metadata")
        awaken = metadata.get("awaken") if isinstance(metadata, dict) else None
        is_snapshot = isinstance(awaken, dict) and awaken.get("api_snapshot") is True
        if is_snapshot:
            snapshotted.add(name)
        elif (
            isinstance(awaken, dict)
            and awaken.get("product") == "sdk"
            and package.get("publish") not in (False, [])
        ):
            # Publishable SDK member without api_snapshot must fail closed so
            # public_api_selection.py enforces snapshot selection.
            return None

    if not dir_to_pkg:
        return None

    snapshot_dir = root / "public-api"
    if snapshot_dir.is_dir():
        try:
            for entry in sorted(snapshot_dir.iterdir()):
                if entry.is_file() and entry.suffix == ".txt":
                    stem = entry.stem
                    if stem not in pkg_to_dir:
                        # Orphan snapshot file: fail closed so check_public_api.sh rejects it.
                        return None
                    snapshotted.add(stem)
        except OSError:
            return None

    if not snapshotted:
        return None

    closure = set(snapshotted)
    stack = list(snapshotted)
    while stack:
        current = stack.pop()
        for dep in pkg_deps.get(current, ()):
            if dep in pkg_to_dir and dep not in closure:
                closure.add(dep)
                stack.append(dep)

    return dir_to_pkg, closure


def _owning_crate(path: str, dir_to_pkg: dict[str, str]) -> str | None:
    """Return the package owning ``path`` by longest matching crate directory prefix."""
    best_len = -1
    owner: str | None = None
    for rel_dir, pkg in dir_to_pkg.items():
        prefix = f"{rel_dir}/"
        if path.startswith(prefix) and len(prefix) > best_len:
            best_len = len(prefix)
            owner = pkg
    return owner


def evaluate_paths(
    domain: str,
    changed_paths: list[str],
    base_label: str,
    *,
    root: Path | None = None,
) -> ScopeDecision:
    """Pure classification of changed paths for ``domain``."""
    global_globs = _global_fail_closed_globs()
    global_hits = tuple(
        path for path in changed_paths if any(glob_matches(pat, path) for pat in global_globs)
    )
    if global_hits:
        return ScopeDecision(
            domain=domain,
            should_run=True,
            reason=f"root/workspace/CI config changed ({global_hits[0]})",
            base_label=base_label,
            matched_paths=global_hits,
            changed_count=len(changed_paths),
        )

    domain_globs = _domain_globs(domain)
    domain_hits = tuple(
        path for path in changed_paths if any(glob_matches(pat, path) for pat in domain_globs)
    )
    if domain_hits:
        if domain == "public-api" and root is not None and all(
            path.startswith("crates/") and path.endswith(".rs") for path in domain_hits
        ):
            resolved = _public_api_crate_closure(root)
            if resolved is None:
                return ScopeDecision(
                    domain=domain,
                    should_run=True,
                    reason="fail-closed: public-api crate closure unavailable",
                    base_label=base_label,
                    matched_paths=domain_hits,
                    changed_count=len(changed_paths),
                )
            dir_to_pkg, closure = resolved
            touched_crates: set[str] = set()
            for path in domain_hits:
                owner = _owning_crate(path, dir_to_pkg)
                if owner is None:
                    return ScopeDecision(
                        domain=domain,
                        should_run=True,
                        reason=f"fail-closed: unowned crate path ({path})",
                        base_label=base_label,
                        matched_paths=domain_hits,
                        changed_count=len(changed_paths),
                    )
                touched_crates.add(owner)
            affected_crates = sorted(crate for crate in touched_crates if crate in closure)
            if affected_crates:
                listed = ", ".join(affected_crates[:5])
                return ScopeDecision(
                    domain=domain,
                    should_run=True,
                    reason=f"changed crate(s) in public-api snapshot closure ({listed})",
                    base_label=base_label,
                    matched_paths=domain_hits,
                    changed_count=len(changed_paths),
                )
            listed = ", ".join(sorted(touched_crates)[:5])
            return ScopeDecision(
                domain=domain,
                should_run=False,
                reason=f"changed crate(s) ({listed}) outside public-api snapshot closure in {base_label}..HEAD",
                base_label=base_label,
                matched_paths=(),
                changed_count=len(changed_paths),
            )

        return ScopeDecision(
            domain=domain,
            should_run=True,
            reason=f"{len(domain_hits)} path(s) match domain '{domain}' ({domain_hits[0]})",
            base_label=base_label,
            matched_paths=domain_hits,
            changed_count=len(changed_paths),
        )

    return ScopeDecision(
        domain=domain,
        should_run=False,
        reason=f"no matching paths in {base_label}..HEAD",
        base_label=base_label,
        matched_paths=(),
        changed_count=len(changed_paths),
    )


def decide(root: Path, domain: str, explicit_base: str | None = None) -> ScopeDecision:
    """Resolve git diff state and decide whether ``domain`` must run (fail-closed)."""
    base_sha, base_label, base_err = resolve_base(root, explicit_base)
    if base_err is not None or base_sha is None:
        return ScopeDecision(
            domain=domain,
            should_run=True,
            reason=f"fail-closed: {base_err or 'unresolved base'}",
            base_label=base_label,
            matched_paths=(),
            changed_count=0,
        )

    changed, diff_err = collect_changed_paths(root, base_sha)
    if diff_err is not None or changed is None:
        return ScopeDecision(
            domain=domain,
            should_run=True,
            reason=f"fail-closed: {diff_err or 'diff unavailable'}",
            base_label=base_label,
            matched_paths=(),
            changed_count=0,
        )

    return evaluate_paths(domain, changed, base_label, root=root)


def _run_self_test() -> int:
    import unittest
    import test_push_scope

    suite = unittest.defaultTestLoader.loadTestsFromModule(test_push_scope)
    result = unittest.TextTestRunner(verbosity=1).run(suite)
    return 0 if result.wasSuccessful() else 1


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="push_scope.py",
        usage=f"%(prog)s [--domain {{{','.join(DOMAINS)}}}] [--base REV] [--root PATH] [--explain] [--self-test] [-- COMMAND ...]",
        description=__doc__,
        allow_abbrev=False,
    )
    parser.add_argument(
        "--domain",
        choices=DOMAINS,
        help="Push qualification domain to evaluate",
    )
    parser.add_argument(
        "--base",
        default=None,
        help="Explicit base commit/ref (defaults to origin/main merge-base, then HEAD~1)",
    )
    parser.add_argument(
        "--root",
        type=Path,
        default=ROOT,
        help="Repository root directory",
    )
    parser.add_argument(
        "--explain",
        action="store_true",
        help="Print the routing decision without executing any command",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run the push_scope unit test suite",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    raw = list(sys.argv[1:] if argv is None else argv)
    if "--" in raw:
        sep = raw.index("--")
        own_argv, child_cmd = raw[:sep], raw[sep + 1:]
    else:
        own_argv, child_cmd = raw, []

    parser = build_parser()
    args = parser.parse_args(own_argv)

    if args.self_test:
        if child_cmd or args.domain or args.explain:
            parser.error("--self-test is a standalone mode")
        return _run_self_test()

    if not args.domain:
        parser.error("--domain is required unless --self-test is passed")
    if not args.explain and not child_cmd:
        parser.error("provide either --explain or -- <command...>")

    decision = decide(args.root, args.domain, args.base)
    if args.explain:
        action = "RUN" if decision.should_run else "SKIP"
        print(
            f"push-scope: {action} domain={decision.domain} base={decision.base_label} "
            f"changed={decision.changed_count} reason={decision.reason}"
        )
        for path in decision.matched_paths[:20]:
            print(f"  matched: {path}")
        return 0

    if not decision.should_run:
        print(f"↷ push-scope: {decision.domain} unaffected ({decision.reason})")
        return 0

    completed = subprocess.run(child_cmd, cwd=args.root, check=False)
    return completed.returncode


if __name__ == "__main__":
    raise SystemExit(main())
