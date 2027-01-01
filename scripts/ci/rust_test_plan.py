#!/usr/bin/env python3
"""Derive local affected tests from the actual Cargo graph; never bless a full gate."""
from __future__ import annotations

import argparse
from collections import deque
import contextlib
import hashlib
import io
import json
import os
import re
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import tomllib
import unittest
from unittest import mock
import formal_sources
import crate_test
import generate_hooks
from _crate_boundary_workspace import crate_manifests

ROOT = Path(__file__).resolve().parents[2]
PROFILE = ROOT / ".config/rust-tests.toml"
# Rust build inputs (R): what Cargo reads to resolve and compile the graph.
# The gate's own scripts (G) are not declared here: generate_hooks.py derives
# them from what check-rust.sh actually runs, so a docs or unrelated CI-script
# change never starts the Rust gate, and a gate-script change runs only the
# steps that execute it (gate_plan below).
INPUT_GLOBS = ('Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml', 'deny.toml', '.cargo/**', '.config/**',
               'crates/**', 'fuzz/**', 'apps/**', 'tests/**', 'xtask/**', 'e2e/fixtures/**')
GATE = "check-rust.sh"
# The selector itself: a change here can alter what every other path selects,
# so it never narrows its own run. Their Python imports and the helpers the
# gate sources for every step count as the selector too.
SELECTOR = ("rust_test_plan.py", "crate_test.py", "generate_hooks.py", GATE)


def workspace_features() -> str:
    features, _ = crate_test.load_profile(PROFILE)
    return ",".join(features)


TEST_SUPPORT = "test-support"


def _enables_test_support(features: dict, feature: str) -> bool:
    pending, seen = [feature], set()
    while pending:
        current = pending.pop()
        if current == TEST_SUPPORT:
            return True
        if current in seen:
            continue
        seen.add(current)
        for value in features.get(current, []):
            if value.split("/")[-1] == TEST_SUPPORT:
                return True
            if value in features:
                pending.append(value)
    return False


def _implicit_features(manifest: dict) -> list[str]:
    """Optional dependencies that Cargo exposes as features (no `dep:` use)."""
    named = {value[4:] for values in manifest.get("features", {}).values()
             for value in values if value.startswith("dep:")}
    tables = [manifest.get("dependencies", {})]
    tables += [target.get("dependencies", {}) for target in manifest.get("target", {}).values()]
    return sorted({name for table in tables for name, value in table.items()
                   if isinstance(value, dict) and value.get("optional") and name not in named})


def production_selection(manifests: list[Path] | None = None) -> list[str]:
    """Cargo arguments for the one production lint over every product crate.

    Every crate except `layer = "tooling"` is selected with every feature except
    test-support (and any feature reaching it); tooling crates are excluded
    because enabling test-support is their job. The crate-boundary checker holds
    the converse statically (product_test_support_violations): no other crate
    enables test-support through a normal dependency, a default, another feature
    or a tooling dependency. With resolver 2, `--lib --bins` resolves no dev
    dependency, so this graph is the production graph of each product root.
    """
    excluded: list[str] = []
    features: list[str] = []
    for path in crate_manifests() if manifests is None else manifests:
        manifest = tomllib.loads(path.read_text(encoding="utf-8"))
        name = manifest["package"]["name"]
        if manifest["package"].get("metadata", {}).get("awaken", {}).get("layer") == "tooling":
            excluded.append(name)
            continue
        table = manifest.get("features", {})
        for feature in sorted(set(table) | set(_implicit_features(manifest))):
            if feature != "default" and not _enables_test_support(table, feature):
                features.append(f"{name}/{feature}")
    return [f"--exclude={name}" for name in sorted(excluded)] + ["--features", ",".join(features)]


def affected_packages(metadata: dict, changed: list[str], root: Path = ROOT) -> tuple[list[str], str]:
    packages = {p["id"]: p for p in crate_test._members(metadata).values()}
    members = set(packages)
    nodes = metadata["resolve"]["nodes"]
    owners = sorted(((Path(p["manifest_path"]).parent.relative_to(root).as_posix(), identity) for identity, p in packages.items()), reverse=True)
    selected: set[str] = set()
    for path in changed:
        if path.startswith("docs/") and path.endswith(".md"):
            continue
        if Path(path).name == "Cargo.toml":
            # Changed features/membership/edges cannot be inferred from only
            # the new graph, even when this manifest still has a current owner.
            return sorted(p["name"] for p in packages.values()), "manifest input: " + path
        owner = next((identity for directory, identity in owners if path == directory or path.startswith(directory + "/")), None)
        if owner is None:
            return sorted(p["name"] for p in packages.values()), "global or unowned input: " + path
        selected.add(owner)
    if not selected:
        return [], "no changed Rust ownership boundary; this is not a full-gate result"
    reverse: dict[str, set[str]] = {identity: set() for identity in members}
    for node in nodes:
        if node["id"] in members:
            for dependency in node["deps"]:
                if dependency["pkg"] in members:
                    reverse[dependency["pkg"]].add(node["id"])
    pending = deque(selected)
    while pending:
        for consumer in reverse[pending.popleft()] - selected:
            selected.add(consumer)
            pending.append(consumer)
    return sorted(packages[identity]["name"] for identity in selected), "changed owners and transitive consumers, including test dependencies"


# 1-hop reverse-dependency fast unit test planning (Mechanism G).
# Bounds pre-push and PR-fast unit execution to changed workspace crates plus
# their direct 1-hop reverse dependents, keeping latency bounded while catching
# cross-crate behavioral regressions before full CI.
REVDEP_DEFAULT_MAX_PACKAGES = 25
REVDEP_FAST_UNIT_FILTER = "not test(/(?i)postgres|k3d|bwrap|soak/)"


def _has_lib_target(package: dict) -> bool:
    """Whether a Cargo metadata package declares a unit-testable library target."""
    targets = package.get("targets")
    if targets is None:
        return True
    return any(
        target.get("test", True)
        and any(kind in ("lib", "rlib", "proc-macro") for kind in target.get("kind", ()))
        for target in targets
    )


def _relevant_rust_paths(changed: list[str]) -> list[str]:
    """Deduplicated changed paths that belong to Rust build inputs (excluding docs)."""
    rust = rust_inputs()
    return sorted({
        path for path in changed
        if path
        and not (path.startswith("docs/") and path.endswith(".md"))
        and any(generate_hooks.glob_matches(glob, path) for glob in rust)
    })


def revdep_unit_command(selected_packages: list[str], *, locked: bool = True) -> list[str]:
    """Bounded cargo-nextest command for 1-hop reverse-dependency fast unit tests."""
    if not selected_packages:
        return []
    command = ["cargo", "nextest", "run"]
    if locked:
        command.append("--locked")
    command.extend(("--lib", "--no-tests=pass"))
    for package in selected_packages:
        command.extend(("-p", package))
    command.extend(("-E", REVDEP_FAST_UNIT_FILTER))
    return command


def _empty_revdep_plan(*, max_packages: int, status: str, reason: str,
                       changed_crates: list[str] | None = None,
                       reverse_dependents: list[str] | None = None,
                       excluded_packages: list[str] | None = None,
                       global_inputs: list[str] | None = None) -> dict:
    return {
        "schema_version": 1,
        "kind": "revdep-fast-unit",
        "status": status,
        "reason": reason,
        "changed_crates": changed_crates or [],
        "reverse_dependents": reverse_dependents or [],
        "selected_packages": [],
        "excluded_packages": excluded_packages or [],
        "omitted_packages": [],
        "global_inputs": global_inputs or [],
        "capped": False,
        "max_packages": max_packages,
        "filter": REVDEP_FAST_UNIT_FILTER,
        "command": [],
    }


def revdep_unit_plan(
    metadata: dict,
    changed: list[str],
    root: Path = ROOT,
    *,
    max_packages: int = REVDEP_DEFAULT_MAX_PACKAGES,
) -> dict:
    """Compute changed_crates U direct_1hop_reverse_dependents(changed_crates) for fast --lib unit tests.

    Derived dynamically from Cargo workspace metadata across all workspace crates:
    - Non-Rust inputs produce an empty set (status="none").
    - Global/unowned Rust inputs alone (e.g. Cargo.lock without member edits)
      defer cleanly to --full (status="deferred").
    - Pure binary-only crates without a library unit-test target are excluded
      from `--lib` execution and recorded in `excluded_packages`.
    - Fan-out is capped deterministically at `max_packages` with priority:
      changed crates first, then direct normal/build 1-hop dependents, then
      direct dev-only 1-hop dependents (each sorted lexicographically).
    """
    if max_packages < 1:
        raise ValueError(f"max_packages must be >= 1, got {max_packages}")
    packages = {p["id"]: p for p in crate_test._members(metadata).values()}
    members = set(packages)
    nodes = metadata["resolve"]["nodes"]
    relevant = _relevant_rust_paths(changed)
    if not relevant:
        return _empty_revdep_plan(
            max_packages=max_packages,
            status="none",
            reason="no Rust crate input changed",
        )
    owners = sorted(
        ((Path(p["manifest_path"]).parent.relative_to(root).as_posix(), identity)
         for identity, p in packages.items()),
        reverse=True,
    )
    changed_ids: set[str] = set()
    global_inputs: list[str] = []
    for path in relevant:
        owner = next(
            (identity for directory, identity in owners
             if path == directory or path.startswith(directory + "/")),
            None,
        )
        if owner is None:
            global_inputs.append(path)
        else:
            changed_ids.add(owner)
    if not changed_ids:
        return _empty_revdep_plan(
            max_packages=max_packages,
            status="deferred",
            reason=f"workspace-wide or unowned Rust input ({global_inputs[0]}); deferred to --full",
            global_inputs=global_inputs,
        )

    reverse_normal: dict[str, set[str]] = {identity: set() for identity in members}
    reverse_dev: dict[str, set[str]] = {identity: set() for identity in members}
    for node in nodes:
        node_id = node["id"]
        if node_id not in members:
            continue
        for dependency in node["deps"]:
            dep_id = dependency["pkg"]
            if dep_id not in members or dep_id == node_id:
                continue
            dep_kinds = dependency.get("dep_kinds")
            if not dep_kinds or any(kind.get("kind") in (None, "build") for kind in dep_kinds):
                reverse_normal[dep_id].add(node_id)
            else:
                reverse_dev[dep_id].add(node_id)

    direct_normal_ids: set[str] = set()
    direct_dev_ids: set[str] = set()
    for changed_id in changed_ids:
        direct_normal_ids.update(reverse_normal[changed_id])
        direct_dev_ids.update(reverse_dev[changed_id])
    direct_normal_ids -= changed_ids
    direct_dev_ids -= changed_ids | direct_normal_ids

    changed_names = sorted(packages[identity]["name"] for identity in changed_ids)
    all_revdep_names = sorted(packages[identity]["name"] for identity in (direct_normal_ids | direct_dev_ids))

    changed_testable: list[str] = []
    normal_revdep_testable: list[str] = []
    dev_revdep_testable: list[str] = []
    excluded_set: set[str] = set()

    for bucket_ids, target_list in (
        (changed_ids, changed_testable),
        (direct_normal_ids, normal_revdep_testable),
        (direct_dev_ids, dev_revdep_testable),
    ):
        for identity in sorted(bucket_ids, key=lambda pid: packages[pid]["name"]):
            name = packages[identity]["name"]
            if _has_lib_target(packages[identity]):
                target_list.append(name)
            else:
                excluded_set.add(name)

    excluded_names = sorted(excluded_set)
    ordered_candidates = list(dict.fromkeys([
        *changed_testable,
        *normal_revdep_testable,
        *dev_revdep_testable,
    ]))
    if not ordered_candidates:
        return _empty_revdep_plan(
            max_packages=max_packages,
            status="none",
            reason=(
                "no library unit-test target in changed/1-hop crates "
                f"(excluded binary-only: {', '.join(excluded_names)})"
            ),
            changed_crates=changed_names,
            reverse_dependents=all_revdep_names,
            excluded_packages=excluded_names,
            global_inputs=global_inputs,
        )

    capped = len(ordered_candidates) > max_packages
    selected_packages = sorted(ordered_candidates[:max_packages])
    omitted_packages = sorted(ordered_candidates[max_packages:])
    status = "capped" if capped else "selected"
    if capped:
        reason = (
            f"changed crates plus 1-hop reverse dependents capped at "
            f"{len(selected_packages)}/{len(ordered_candidates)} "
            f"({len(omitted_packages)} deferred to --full)"
        )
    else:
        suffix = f"; excluded {len(excluded_names)} binary-only" if excluded_names else ""
        reason = (
            f"changed crates and direct 1-hop reverse dependents "
            f"({len(selected_packages)} package(s){suffix})"
        )
    return {
        "schema_version": 1,
        "kind": "revdep-fast-unit",
        "status": status,
        "reason": reason,
        "changed_crates": changed_names,
        "reverse_dependents": all_revdep_names,
        "selected_packages": selected_packages,
        "excluded_packages": excluded_names,
        "omitted_packages": omitted_packages,
        "global_inputs": global_inputs,
        "capped": capped,
        "max_packages": max_packages,
        "filter": REVDEP_FAST_UNIT_FILTER,
        "command": revdep_unit_command(selected_packages),
    }


def format_revdep_unit_lines(plan: dict) -> str:
    """Render a 1-hop revdep unit-test plan as LF-delimited key=value + package lines."""
    lines = [
        f"status={plan['status']}",
        f"reason={plan['reason']}",
        f"changed_count={len(plan['changed_crates'])}",
        f"revdep_count={len(plan['reverse_dependents'])}",
        f"selected_count={len(plan['selected_packages'])}",
        f"capped={'true' if plan['capped'] else 'false'}",
        f"max_packages={plan['max_packages']}",
        f"omitted_count={len(plan['omitted_packages'])}",
        f"excluded_count={len(plan['excluded_packages'])}",
        f"filter={plan['filter']}",
    ]
    for name in plan["changed_crates"]:
        lines.append(f"changed={name}")
    for name in plan["excluded_packages"]:
        lines.append(f"excluded={name}")
    for name in plan["omitted_packages"]:
        lines.append(f"omitted={name}")
    for name in plan["selected_packages"]:
        lines.append(name)
    return "\n".join(lines) + "\n"


def _resolve_revdep_max_packages(flag_value: int | None,
                                 env: dict[str, str] | os._Environ[str] | None = None) -> int:
    if flag_value is not None:
        if flag_value < 1:
            raise ValueError(f"--max-packages must be >= 1, got {flag_value}")
        return flag_value
    environ = os.environ if env is None else env
    raw = environ.get("AWAKEN_REVDEP_MAX_PACKAGES", "").strip()
    if not raw:
        return REVDEP_DEFAULT_MAX_PACKAGES
    try:
        parsed = int(raw)
    except ValueError as error:
        raise ValueError(f"AWAKEN_REVDEP_MAX_PACKAGES must be a positive integer, got {raw!r}") from error
    if parsed < 1:
        raise ValueError(f"AWAKEN_REVDEP_MAX_PACKAGES must be >= 1, got {parsed}")
    return parsed


# Scope decision table for the separate-graph gate steps (check-rust.sh and the
# public API gate). Three scopes, plus the gate scripts a change reaches:
# P1 no Rust build input (R) and no gate script (G) changed -> "none".
# P2 a selector (SELECTOR, its imports, a helper the gate sources) changed, or
#    any G file of a gate other than check-rust.sh -> "whole" (fail-closed).
# P3 a manifest, lockfile, toolchain, Cargo config or unowned R input -> "whole".
# P4 R inputs inside member crates -> "packages": changed owners and their
#    transitive consumers.
# P5 only G files changed -> "packages" with no package; the steps whose
#    command runs a changed G file (the `script=` lines) still run.
HOOK_MODES = ("--quick", "--push")


def gate_scripts(entry: str = GATE, modes: tuple[str, ...] = HOOK_MODES) -> set[str]:
    """G: every scripts/ci file the gate runs or reads in the given hook modes."""
    names = {entry, *generate_hooks.script_closure(entry)}
    if entry == GATE:
        names = {entry}
        for mode in modes:
            for name in generate_hooks.invoked_scripts(f"run: scripts/ci/{GATE} {mode}"):
                names |= {name, *generate_hooks.script_closure(name)}
    return {f"scripts/ci/{name}" for name in names}


def selector_scripts(entry: str = GATE) -> set[str]:
    names = set(SELECTOR)
    for name in SELECTOR:
        if name.endswith(".py"):
            names |= set(generate_hooks.local_imports(name))
    gate = (ROOT / "scripts/ci" / GATE).read_text(encoding="utf-8")
    names |= set(re.findall(r"(?m)^source scripts/ci/([A-Za-z0-9_.-]+)$", gate))
    if entry != GATE:
        names |= {entry, *generate_hooks.script_closure(entry)}
    return {f"scripts/ci/{name}" for name in names}


def gate_inputs(modes: tuple[str, ...] = HOOK_MODES) -> tuple[str, ...]:
    """R plus G: every path whose change can alter what the Rust gate runs."""
    return tuple(dict.fromkeys((*rust_inputs(), *sorted(gate_scripts(GATE, modes)))))


def rust_inputs() -> tuple[str, ...]:
    """R: this planner's declaration plus the out-of-workspace SDK consumer's."""
    declared = generate_hooks.input_globs_of(ROOT / "scripts/ci/check_sdk_consumer.py") or ()
    sdk = (glob for glob in declared if not glob.startswith("scripts/"))
    return tuple(dict.fromkeys((*INPUT_GLOBS, *sdk)))


def gate_plan(metadata: dict, changed: list[str], root: Path = ROOT, entry: str = GATE,
              modes: tuple[str, ...] = HOOK_MODES) -> tuple[str, list[str], str, list[str]]:
    """(scope, packages, reason, reached gate scripts) for one change set."""
    rust = rust_inputs()
    built = [path for path in changed if any(generate_hooks.glob_matches(glob, path) for glob in rust)]
    gate = gate_scripts(entry, modes)
    scripts = [path for path in changed if path in gate]
    if not built and not scripts:
        return "none", [], "no Rust build input or gate script changed", []
    everything = sorted(p["name"] for p in crate_test._members(metadata).values())
    selector = [path for path in scripts if path in selector_scripts(entry)]
    if selector or (entry != GATE and scripts):
        return "whole", everything, "gate selector changed: " + (selector or scripts)[0], []
    reached = sorted(name for name in (path.removeprefix("scripts/ci/") for path in gate)
                     if f"scripts/ci/{name}" in scripts
                     or set(scripts) & {f"scripts/ci/{item}" for item in generate_hooks.script_closure(name)})
    if not built:
        return "packages", [], "only gate scripts changed: " + ", ".join(scripts), reached
    selected, reason = affected_packages(metadata, built, root)
    if reason == "changed owners and transitive consumers, including test dependencies":
        return "packages", selected, reason, reached
    return "whole", selected, reason, reached


def gate_scope(metadata: dict, changed: list[str], root: Path = ROOT,
               inputs: tuple[str, ...] | None = None) -> tuple[str, list[str], str]:
    """Classify a change as "none", "packages" or "whole" for a scoped gate step.

    With ``inputs``, only that declared subset is classified by ownership (no
    gate-script rule); callers use it to ask about one external input set.
    """
    if inputs is None:
        kind, selected, reason, _ = gate_plan(metadata, changed, root)
        return kind, selected, reason
    relevant = [path for path in changed if any(generate_hooks.glob_matches(glob, path) for glob in inputs)]
    if not relevant:
        return "none", [], "no declared Rust gate input changed"
    selected, reason = affected_packages(metadata, relevant, root)
    if reason == "changed owners and transitive consumers, including test dependencies":
        return "packages", selected, reason
    return "whole", selected, reason


def git_output(*arguments: str) -> bytes:
    return formal_sources.git_output(ROOT, *arguments)


def source_digest(revision: bytes, index: bytes, staged: bytes, working: bytes, untracked: dict[str, bytes]) -> str:
    return formal_sources.framed_digest((revision, index, staged, working, *formal_sources.untracked_parts(untracked)))


def working_subject() -> tuple[str, dict]:
    """Project one stable working capture into its original digest and facts.

    Index and WT deltas are independent: they may cancel in HEAD->WT. The
    returned diagnostic patch remains HEAD->WT; its digest also binds the index,
    both deltas and untracked bytes. A local run never qualifies a staged commit.
    """
    facts = formal_sources.source_facts(ROOT, with_index_tree=True)
    return source_digest(facts["revision"], facts["index_tree"], facts["staged"], facts["working"], facts["untracked"]), facts


def source_snapshot() -> tuple[str, bytes]:
    """Retain the original digest/patch API over the same working capture."""
    digest, facts = working_subject()
    return digest, facts["patch"]


def changed_sources(base: str) -> list[str]:
    """Union index, WT and untracked causes; rename deletion/addition both count."""
    return sorted(set(
        os.fsdecode(git_output("diff", "--cached", "--no-renames", "--name-only", "-z", base, "--")).split("\0")
        + os.fsdecode(git_output("diff", "--no-renames", "--name-only", "-z", "--")).split("\0")
        + os.fsdecode(git_output("ls-files", "--others", "--exclude-standard", "-z")).split("\0")
    ) - {""})


EXPLAIN_IGNORED_SUMMARY_THRESHOLD = 10


def _verbose_explain_requested(flag: bool, env: dict[str, str] | os._Environ[str] | None = None) -> bool:
    if flag:
        return True
    environ = os.environ if env is None else env
    return environ.get("AWAKEN_VERBOSE_EXPLAIN", "").strip().lower() in ("1", "true", "yes")


def explain(
    changed: list[str],
    entry: str = GATE,
    modes: tuple[str, ...] = HOOK_MODES,
    *,
    verbose: bool = False,
) -> list[str]:
    """Explain why each changed path counts, summarizing bulk ignored non-Rust paths."""
    rust = rust_inputs()
    gate, selector = gate_scripts(entry, modes), selector_scripts(entry)
    entries: list[tuple[str, bool]] = []
    ignored_count = 0
    for path in changed:
        if path in selector:
            entries.append((f"explain: {path}: gate selector -> whole gate", False))
        elif path in gate:
            entries.append((f"explain: {path}: gate script -> the steps that run it", False))
        elif any(generate_hooks.glob_matches(glob, path) for glob in rust):
            entries.append((
                f"explain: {path}: Rust build input -> owners and consumers (whole if unowned or a manifest)",
                False,
            ))
        else:
            ignored_count += 1
            entries.append((f"explain: {path}: not a Rust gate input -> ignored", True))
    if verbose or ignored_count <= EXPLAIN_IGNORED_SUMMARY_THRESHOLD:
        return [line for line, _ in entries]
    lines = [line for line, ignored in entries if not ignored]
    lines.append(
        f"explain: {ignored_count} non-Rust paths ignored "
        "(set AWAKEN_VERBOSE_EXPLAIN=1 or pass --verbose for full list)"
    )
    return lines


class PlanTests(unittest.TestCase):
    def test_native_command_fixture_honors_compiler_and_wrapper(self) -> None:
        from _native_test_launcher import compiler_command
        # The configured wrapper receives the real compiler as one OS argument;
        # absent/empty wrappers keep direct execution, including paths with spaces.
        compiler = "compiler with spaces/rustc"
        wrapper = "wrapper with spaces/cache"
        for configured, expected in [(None, [compiler]), ("", [compiler]),
                                      (wrapper, [wrapper, compiler])]:
            with self.subTest(wrapper=configured):
                environment = {"RUSTC": compiler}
                if configured is not None:
                    environment["RUSTC_WRAPPER"] = configured
                self.assertEqual(compiler_command(environment), expected)

    @classmethod
    def setUpClass(cls) -> None:
        if os.name != "nt":
            return
        from _native_test_launcher import native_fixture_launcher
        cls.fixture_launcher = native_fixture_launcher()

    def setUp(self) -> None:
        # Reuse the existing Git-environment authority. A hook exports its own
        # repository/index; no throwaway fixture may initialize or configure it.
        from formal_sources import detached_git_environment
        self.detached_environment = detached_git_environment
        # Fixtures author their compile graph; caller linker/target overrides
        # are independent inputs.
        values = {key: value for key, value in detached_git_environment().items()
                  if key not in crate_test.COMPILE_ENVIRONMENT_OVERRIDES}
        environment = mock.patch.dict(os.environ, values, clear=True)
        environment.start()
        self.addCleanup(environment.stop)

    def fixture_repository(self, directory: str) -> tuple[Path, dict]:
        root = Path(directory) / "repository"
        root.mkdir()
        environment = dict(self.detached_environment(), GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
        self.git(root, "init", "--quiet", environment=environment)
        self.git(root, "config", "user.name", "planner test", environment=environment)
        self.git(root, "config", "user.email", "planner@example.invalid", environment=environment)
        self.git(root, "config", "commit.gpgsign", "false", environment=environment)
        self.git(root, "config", "core.hooksPath", str(Path(directory) / "no-hooks"), environment=environment)
        for relative in ("scripts/ci/rust_test_plan.py",
                         *(f"scripts/ci/{name}" for name in generate_hooks.script_closure("rust_test_plan.py"))):
            script = root / relative
            script.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / relative, script)
        profile = root / ".config/rust-tests.toml"
        profile.parent.mkdir()
        profile.write_text('workspace_features = ["kernel/input"]\n', encoding="utf-8")
        names = ("kernel", "application", "cli", "other")
        for name in names:
            manifest = root / "crates" / name / "Cargo.toml"
            manifest.parent.mkdir(parents=True)
            manifest.write_text(f'[package]\nname = "{name}"\n', encoding="utf-8")
            source = manifest.parent / "src/lib.rs"
            source.parent.mkdir()
            source.write_text("pub const VALUE: u8 = 1;\n", encoding="utf-8")
        self.git(root, "add", ".", environment=environment)
        self.git(root, "commit", "--quiet", "-m", "fixture", environment=environment)
        metadata = {
            "workspace_members": list(names),
            "packages": [{"id": n, "name": n, "manifest_path": str(root / "crates" / n / "Cargo.toml")} for n in names],
            "resolve": {"nodes": [{"id": n, "deps": [{"pkg": d} for d in deps]} for n, deps in (("kernel", ()), ("application", ("kernel",)), ("cli", ("application",)), ("other", ()))]},
        }
        return root, metadata

    def git(self, root: Path, *arguments: str, environment: dict | None = None) -> bytes:
        return subprocess.check_output(["git", "-C", str(root), *arguments],
                                       env=self.detached_environment() if environment is None else environment, stderr=subprocess.PIPE)

    def test_production_selection_leaves_out_tooling_and_test_support(self) -> None:
        # S1 a tooling crate -> --exclude, none of its features. S2 test-support,
        # a feature reaching it (directly or through another feature) and
        # `default` -> not selected. S3 every other declared feature and an
        # implicit optional-dependency feature -> selected; a `dep:` optional is
        # not a feature.
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            manifests = []
            for name, text in {
                "kit": '[package]\nname = "kit"\n[package.metadata.awaken]\nlayer = "tooling"\n'
                       '[features]\nextra = []\n',
                "product": '[package]\nname = "product"\n[package.metadata.awaken]\nlayer = "infrastructure"\n'
                           '[dependencies]\nimplicit = { version = "1", optional = true }\n'
                           'hidden = { version = "1", optional = true }\n'
                           '[features]\ndefault = ["postgres"]\npostgres = ["dep:hidden"]\n'
                           'test-support = ["store/test-support"]\nfixtures = ["test-support"]\n'
                           'chained = ["fixtures"]\ndirect = ["store/test-support"]\n',
            }.items():
                path = root / name / "Cargo.toml"
                path.parent.mkdir()
                path.write_text(text, encoding="utf-8")
                manifests.append(path)
            self.assertEqual(production_selection(manifests),
                             ["--exclude=kit", "--features", "product/implicit,product/postgres"])

    def test_production_selection_cli_emits_lf_delimited_arguments(self) -> None:
        # Bash mapfile removes LF, not the CR from Windows text-mode stdout.
        raw = subprocess.check_output(
            [sys.executable, str(Path(__file__).resolve()), "--production-selection"], cwd=ROOT,
        )
        self.assertIn(b"\n--features\n", raw)
        self.assertNotIn(b"\r", raw)

    def test_gate_scope_follows_the_decision_table(self) -> None:
        # P1 no R and no G input -> none; P4 member sources -> owners plus
        # transitive consumers; P3 a manifest, lockfile or unowned R input
        # (the SDK consumer workspace) -> whole. With an explicit input set the
        # ownership classification alone applies (external callers).
        root = Path("/repository")
        names = ("kernel", "application", "cli", "other")
        edges = {"kernel": (), "application": ("kernel",), "cli": ("application",), "other": ()}
        metadata = {
            "workspace_members": list(names),
            "packages": [{"id": n, "name": n, "manifest_path": str(root / "crates" / n / "Cargo.toml")} for n in names],
            "resolve": {"nodes": [{"id": n, "deps": [{"pkg": d} for d in edges[n]]} for n in names]},
        }
        inputs = ("Cargo.toml", "Cargo.lock", "crates/**", "examples/sdk-consumer/**", "scripts/ci/**", "lefthook.yml")
        rows = (
            ([], "none", []),
            (["docs/runtime.md", "README.md", "web/src/main.ts", "e2e/scenario.mjs"], "none", []),
            (["crates/kernel/src/lib.rs"], "packages", ["application", "cli", "kernel"]),
            (["crates/other/src/lib.rs", "docs/other.md"], "packages", ["other"]),
            (["Cargo.lock"], "whole", None),
            (["crates/kernel/Cargo.toml"], "whole", None),
            (["scripts/ci/check-rust.sh"], "whole", None),
            (["examples/sdk-consumer/tests/tasks.rs", "crates/other/src/lib.rs"], "whole", None),
        )
        for changed, kind, packages in rows:
            with self.subTest(changed=changed):
                actual_kind, actual_packages, reason = gate_scope(metadata, changed, root, inputs)
                self.assertEqual(actual_kind, kind, reason)
                if packages is not None:
                    self.assertEqual(actual_packages, packages)
        declared = gate_inputs()
        for path in ("crates/sdk/runtime/awaken-runtime/src/lib.rs", "Cargo.lock", "fuzz/Cargo.toml",
                     "examples/sdk-consumer/Cargo.toml", "scripts/ci/check-rust.sh", "scripts/ci/check_sdk_consumer.py"):
            self.assertTrue(any(generate_hooks.glob_matches(glob, path) for glob in declared), path)
        quick = gate_inputs(("--quick",))
        for path in ("scripts/ci/check_formal.sh", "scripts/ci/test_formal_run_evidence.py", "lefthook.yml",
                     "docs/design/test-validation.md", "scripts/ci/test_inventory.txt"):
            self.assertFalse(any(generate_hooks.glob_matches(glob, path) for glob in quick), path)

    def test_gate_plan_separates_rust_inputs_gate_scripts_and_the_selector(self) -> None:
        # G1 a CI script the gate never runs -> none (rust-quick has nothing to
        # do); G2 a gate script that is not the selector -> packages with no
        # package, and the reached script names its steps; G3 the selector or
        # a helper the gate sources -> whole; G4 R plus G -> owners and the
        # reached script; G5 any script of another gate's closure -> whole.
        root = Path("/repository")
        names = ("kernel", "other")
        metadata = {
            "workspace_members": list(names),
            "packages": [{"id": n, "name": n, "manifest_path": str(root / "crates" / n / "Cargo.toml")} for n in names],
            "resolve": {"nodes": [{"id": n, "deps": []} for n in names]},
        }
        self.assertEqual(gate_plan(metadata, ["scripts/ci/check_formal.sh", "docs/a.md"], root,
                                   modes=("--quick",))[0], "none", "G1")
        self.assertEqual(gate_plan(metadata, ["scripts/ci/test_formal_run_evidence.py"], root)[0], "none", "G1")
        kind, packages, reason, reached = gate_plan(metadata, ["scripts/ci/check_dependency_sources.py"], root)
        self.assertEqual((kind, packages), ("packages", []), reason)
        self.assertIn("check_dependency_sources.py", reached, "G2")
        self.assertNotIn("check_rustfmt.py", reached, "G2 unrelated steps stay skipped")
        for selector in ("scripts/ci/rust_test_plan.py", "scripts/ci/crate_test.py", "scripts/ci/generate_hooks.py",
                         "scripts/ci/check-rust.sh", "scripts/ci/_cargo_target.sh", "scripts/ci/formal_sources.py"):
            with self.subTest(selector=selector):
                self.assertEqual(gate_plan(metadata, [selector], root)[:2], ("whole", list(names)), "G3")
        kind, packages, _, reached = gate_plan(
            metadata, ["crates/kernel/src/lib.rs", "scripts/ci/check_sdk_consumer.py"], root)
        self.assertEqual((kind, packages), ("packages", ["kernel"]), "G4")
        self.assertIn("check_sdk_consumer.py", reached, "G4")
        public = gate_plan(metadata, ["scripts/ci/check_public_api.sh"], root, "check_public_api.sh")
        self.assertEqual(public[0], "whole", "G5")

    def test_embedded_e2e_fixture_inputs_cannot_skip_rust_ownership(self) -> None:
        root = ROOT
        members = ("first", "second")
        metadata = {"workspace_members": list(members),
                    "packages": [{"id": name, "name": name, "manifest_path": str(root / "crates" / name / "Cargo.toml")} for name in members],
                    "resolve": {"nodes": [{"id": name, "deps": []} for name in members]}}
        for path in ("e2e/fixtures/acp_awaken_tool_bridge_fixture.mjs",
                     "e2e/fixtures/mcp_http_fixture_client.mjs", "e2e/fixtures/future_fixture.mjs"):
            with self.subTest(path=path):
                kind, selected, _ = gate_scope(metadata, [path], root)
                self.assertEqual(kind, "whole")
                self.assertEqual(selected, sorted(members))
        self.assertEqual(gate_scope(metadata, ["e2e/scenario.mjs"], root)[0], "none")

    def planner_cli(self, directory: str, root: Path, metadata: dict, *, metadata_status: int = 0,
                    execution_status: int = 0, mutate: str = "", broken_metadata: bool = False,
                    run: bool = True) -> tuple[subprocess.CompletedProcess, list[str], list[dict]]:
        # The fixture controls the original subprocess boundary, not Cargo's
        # dependency solver or compile behavior. Real Git supplies the subject.
        outer = Path(directory)
        tools = outer / "tools"
        tools.mkdir(exist_ok=True)
        metadata_path, calls_path = outer / "metadata.json", outer / "calls.jsonl"
        metadata_path.write_text(json.dumps(metadata), encoding="utf-8")
        shim = tools / "cargo_fixture.py"
        shim.write_text('''import json, os, pathlib, subprocess, sys
command = sys.argv[1]
with pathlib.Path(os.environ["W41_FIXTURE_CALLS"]).open("a") as out:
    out.write(json.dumps(command) + "\\n")
with pathlib.Path(os.environ["W41_FIXTURE_ARGV"]).open("a") as out:
    out.write(json.dumps(sys.argv[1:]) + "\\n")
if command == "metadata":
    status = int(os.environ["W41_FIXTURE_METADATA_STATUS"])
    if status:
        print("fixture metadata refusal", file=sys.stderr)
        sys.exit(status)
    if os.environ["W41_FIXTURE_MUTATE"] == "metadata":
        pathlib.Path("crates/other/src/lib.rs").write_text("pub const VALUE: u8 = 3;\\n")
    if os.environ["W41_FIXTURE_MUTATE"] == "metadata-config":
        home = pathlib.Path(os.environ["CARGO_HOME"])
        home.mkdir(exist_ok=True)
        (home / "config.toml").write_text("[build]\\ntarget='private-value'\\n")
    print("{" if os.environ["W41_FIXTURE_BROKEN"] == "1" else pathlib.Path(os.environ["W41_FIXTURE_METADATA"]).read_text())
elif command in ("nextest", "check"):
    if os.environ["W41_FIXTURE_MUTATE"] == "execution":
        pathlib.Path("crates/other/src/lib.rs").write_text("pub const VALUE: u8 = 3;\\n")
    if os.environ["W41_FIXTURE_MUTATE"] == "execution-config":
        home = pathlib.Path(os.environ["CARGO_HOME"])
        home.mkdir(exist_ok=True)
        (home / "config.toml").write_text("[build]\\ntarget='private-value'\\n")
    if os.environ["W41_FIXTURE_MUTATE"] == "evidence":
        patch = next((pathlib.Path(os.environ["CARGO_TARGET_DIR"]) / "test-timings").glob("affected-*.patch"))
        patch.with_suffix(".json").mkdir()
    if os.environ["W41_FIXTURE_MUTATE"] == "unknown-source":
        path = "crates/kernel/src/lib.rs"
        blob = subprocess.check_output(["git", "hash-object", path]).decode().strip()
        subprocess.run(["git", "update-index", "--index-info"], input=f"100644 {blob} 1\\t{path}\\n".encode(), check=True)
    sys.exit(int(os.environ["W41_FIXTURE_EXECUTION_STATUS"]))
else:
    sys.exit(91)
''', encoding="utf-8")
        if os.name == "nt":
            shutil.copyfile(self.fixture_launcher, tools / "cargo.exe")
        else:
            cargo = tools / "cargo"
            cargo.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{shim}" "$@"\n', encoding="utf-8")
            cargo.chmod(0o755)
        target = outer / "target"
        environment = dict(self.detached_environment(), PATH=str(tools) + os.pathsep + os.environ.get("PATH", ""),
                           CARGO_HOME=str(outer / "cargo-home"),
                           CARGO_TARGET_DIR=str(target), CARGO_BUILD_BUILD_DIR=str(target),
                           W41_FIXTURE_METADATA=str(metadata_path), W41_FIXTURE_CALLS=str(calls_path),
                           W41_FIXTURE_ARGV=str(outer / "argv.jsonl"),
                           AWAKEN_FIXTURE_PROGRAM=sys.executable, AWAKEN_FIXTURE_SCRIPT=str(shim),
                           W41_FIXTURE_METADATA_STATUS=str(metadata_status), W41_FIXTURE_EXECUTION_STATUS=str(execution_status),
                           W41_FIXTURE_MUTATE=mutate, W41_FIXTURE_BROKEN=str(int(broken_metadata)))
        result = subprocess.run([sys.executable, "-B", str(root / "scripts/ci/rust_test_plan.py"), "--base", "HEAD", *(["--run"] if run else [])],
                                cwd=root, env=environment, capture_output=True, text=True)
        calls = [json.loads(line) for line in calls_path.read_text().splitlines()] if calls_path.exists() else []
        receipts = [json.loads(path.read_text()) for path in (target / "test-timings").glob("affected-*.json") if path.is_file()]
        return result, calls, receipts

    def test_fixture_git_operations_ignore_the_hook_repository(self) -> None:
        # Q12: ambient hook GIT_DIR/INDEX/WORK_TREE designate a real decoy repo.
        # Both fixture construction and its actual CLI must use their own tree,
        # preserve the decoy config/index/HEAD/refs/WT, and retain the selection.
        # This catches destructive fixture contamination, not only CLI failure.
        with tempfile.TemporaryDirectory() as directory:
            outer = Path(directory)
            decoy_outer = outer / "decoy"
            decoy_outer.mkdir()
            decoy, _ = self.fixture_repository(str(decoy_outer))
            def protected_bytes():
                controls = [decoy / ".git" / name for name in ("config", "index", "HEAD")]
                refs = [path for path in (decoy / ".git/refs").rglob("*") if path.is_file()]
                working = [path for path in decoy.rglob("*") if path.is_file() and ".git" not in path.relative_to(decoy).parts]
                return {path.relative_to(decoy).as_posix(): path.read_bytes() for path in controls + refs + working}
            before = protected_bytes()
            subject = outer / "subject"
            subject.mkdir()
            with mock.patch.dict(os.environ, GIT_DIR=str(decoy / ".git"),
                                 GIT_INDEX_FILE=str(decoy / ".git/index"), GIT_WORK_TREE=str(decoy), GIT_PREFIX="hook/"):
                root, metadata = self.fixture_repository(str(subject))
                (root / "crates/kernel/src/lib.rs").write_text("pub const VALUE: u8 = 2;\n")
                result, calls, receipts = self.planner_cli(str(subject), root, metadata)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(calls, ["metadata", "nextest"])
            self.assertEqual(receipts[0]["selected_packages"], ["application", "cli", "kernel"])
            self.assertEqual(protected_bytes(), before)

    def test_snapshot_distinguishes_index_worktree_and_untracked_sources(self) -> None:
        # Q9/Q10: same HEAD and same working bytes but changed index must change
        # identity; tracked WIP and untracked content are independent causes.
        # A staged change reverted only in WT cannot disappear from the subject.
        with tempfile.TemporaryDirectory() as directory:
            root, _ = self.fixture_repository(directory)
            source = root / "crates/kernel/src/lib.rs"
            with mock.patch.dict(globals(), ROOT=root):
                original = source_snapshot()[0]
                source.write_text("pub const VALUE: u8 = 2;\n")
                self.git(root, "add", str(source))
                source.write_text("pub const VALUE: u8 = 1;\n")
                index_changed = source_snapshot()[0]
                self.assertNotEqual(original, index_changed)
                self.git(root, "reset", "--quiet", "HEAD", "--", str(source))
                self.assertEqual(original, source_snapshot()[0])
                source.write_text("pub const VALUE: u8 = 2;\n")
                self.assertNotEqual(original, source_snapshot()[0])
                source.write_text("pub const VALUE: u8 = 1;\n")
                untracked = root / "crates/kernel/src/new.rs"
                untracked.write_bytes(b"one")
                one = source_snapshot()[0]
                untracked.write_bytes(b"two")
                self.assertNotEqual(one, source_snapshot()[0])

    def test_planning_cannot_lose_staged_work_reverted_in_worktree(self) -> None:
        # Q10: staged bad/different + WT matching HEAD used to return no work.
        # Local --run owns the working subject, but selection must retain both
        # index and WT causes, never claim qualification of the staged commit.
        with tempfile.TemporaryDirectory() as directory:
            root, metadata = self.fixture_repository(directory)
            source = root / "crates/kernel/src/lib.rs"
            source.write_text("pub const VALUE: u8 = 2;\n")
            self.git(root, "add", str(source))
            source.write_text("pub const VALUE: u8 = 1;\n")
            fresh = root / "crates/kernel/src/new.rs"
            fresh.write_bytes(b"pinned")
            result, calls, receipts = self.planner_cli(directory, root, metadata)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(calls, ["metadata", "nextest"])
            self.assertEqual(receipts[0]["selected_packages"], ["application", "cli", "kernel"])
            self.assertEqual(receipts[0]["source_kind"], "working-tree")
            self.assertFalse(receipts[0]["full_gate"])
            self.assertEqual(receipts[0]["index_tree"], self.git(root, "write-tree").decode().strip())
            self.assertEqual(receipts[0]["untracked_files"], {"crates/kernel/src/new.rs": hashlib.sha256(b"pinned").hexdigest()})
            self.assertEqual(receipts[0]["command"], ["cargo", "nextest", "run", "--workspace", "--locked", "--features", "kernel/input", "-E", "package(=application) | package(=cli) | package(=kernel)"])

    def test_metadata_refusal_keeps_original_status_and_starts_no_execution(self) -> None:
        # Q7/Q8: original metadata status 75 or 23 -> exactly that CLI status,
        # one metadata invocation and zero execution/receipt promotion. This is
        # the actual CLI and real process exit, not a Boolean policy proxy.
        for status in (75, 23):
            with self.subTest(status=status), tempfile.TemporaryDirectory() as directory:
                root, metadata = self.fixture_repository(directory)
                (root / "crates/kernel/src/lib.rs").write_text("pub const VALUE: u8 = 2;\n")
                result, calls, receipts = self.planner_cli(directory, root, metadata, metadata_status=status)
                self.assertEqual(result.returncode, status, result.stderr)
                self.assertEqual(calls, ["metadata"])
                self.assertEqual(receipts, [])

    def test_source_change_during_metadata_refuses_the_old_selection(self) -> None:
        # Q11: metadata begins with kernel-only input; another owner's bytes
        # change before it returns. Refuse before execution instead of binding
        # the stale selection to a later source fingerprint.
        with tempfile.TemporaryDirectory() as directory:
            root, metadata = self.fixture_repository(directory)
            (root / "crates/kernel/src/lib.rs").write_text("pub const VALUE: u8 = 2;\n")
            result, calls, receipts = self.planner_cli(directory, root, metadata, mutate="metadata")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("Source changed during affected planning", result.stderr)
            self.assertEqual(calls, ["metadata"])
            self.assertEqual(receipts, [])

    def test_real_rename_deletion_untracked_and_manifest_causes_are_retained(self) -> None:
        # Q4/Q5/Q9: a staged cross-owner rename plus owned deletion and new
        # untracked Rust bytes retains both rename ends. Adding an owned
        # manifest changes the graph and explicitly widens to the full set.
        with tempfile.TemporaryDirectory() as directory:
            root, metadata = self.fixture_repository(directory)
            old, new = "crates/kernel/src/lib.rs", "crates/other/src/moved.rs"
            self.git(root, "mv", old, new)
            deleted = "crates/application/src/lib.rs"
            self.git(root, "rm", deleted)
            fresh = "crates/cli/src/new.rs"
            (root / fresh).write_text("pub const FRESH: bool = true;\n")
            with mock.patch.dict(globals(), ROOT=root):
                changed = changed_sources("HEAD")
                self.assertEqual(changed, sorted([old, new, deleted, fresh]))
                self.assertEqual(affected_packages(metadata, changed, root)[0], ["application", "cli", "kernel", "other"])
                (root / "crates/other/Cargo.toml").write_text('[package]\nname = "other"\n[features]\nnew = []\n')
                self.assertEqual(affected_packages(metadata, changed_sources("HEAD"), root)[0], ["application", "cli", "kernel", "other"])
                self.assertIn("manifest", affected_packages(metadata, ["crates/other/Cargo.toml"], root)[1])

    def test_broken_metadata_never_becomes_empty_work_or_a_receipt(self) -> None:
        # Q7: status0 is insufficient. Broken JSON, missing package, missing
        # resolve node, duplicate package and absent resolve all reject before
        # execution; a global manifest must not hide an incomplete graph.
        for cause in ("json", "package", "node", "duplicate", "resolve", "outside", "member"):
            with self.subTest(cause=cause), tempfile.TemporaryDirectory() as directory:
                root, metadata = self.fixture_repository(directory)
                (root / "crates/kernel/Cargo.toml").write_text('[package]\nname = "kernel"\n[features]\nnew = []\n')
                if cause == "package":
                    metadata["packages"].pop()
                elif cause == "node":
                    metadata["resolve"]["nodes"].pop()
                elif cause == "duplicate":
                    metadata["packages"].append(metadata["packages"][0])
                elif cause == "resolve":
                    metadata["resolve"] = None
                elif cause == "outside":
                    metadata["packages"][0]["manifest_path"] = str(Path(directory) / "outside/Cargo.toml")
                elif cause == "member":
                    metadata["workspace_members"].append("absent")
                result, calls, receipts = self.planner_cli(directory, root, metadata, broken_metadata=cause == "json")
                self.assertNotEqual(result.returncode, 0, cause)
                self.assertEqual(calls, ["metadata"])
                self.assertEqual(receipts, [])

    def test_unknown_source_cannot_be_masked_by_full_workspace_selection(self) -> None:
        # Q7/Q12: an unresolved index has no tree identity. It is rejected
        # before any Cargo call, even though the changed path has a known owner.
        with tempfile.TemporaryDirectory() as directory:
            root, metadata = self.fixture_repository(directory)
            identity = self.git(root, "hash-object", "crates/kernel/src/lib.rs").decode().strip()
            conflict = f"100644 {identity} 1\tcrates/kernel/src/lib.rs\n".encode()
            subprocess.run(["git", "-C", str(root), "update-index", "--index-info"], input=conflict, check=True)
            result, calls, receipts = self.planner_cli(directory, root, metadata)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(calls, [])
            self.assertEqual(receipts, [])

    def test_execution_status_survives_source_and_receipt_failures(self) -> None:
        # Q8/Q11/Q12: cross actual execution status0/23/75 with changed bytes
        # or a failed receipt writer. Zero must become failure; original23/75
        # must survive the secondary error, never qualify the tree or retry.
        for cause in ("execution", "evidence", "unknown-source"):
            for status in (0, 23, 75):
                with self.subTest(cause=cause, status=status), tempfile.TemporaryDirectory() as directory:
                    root, metadata = self.fixture_repository(directory)
                    (root / "crates/kernel/src/lib.rs").write_text("pub const VALUE: u8 = 2;\n")
                    result, calls, receipts = self.planner_cli(directory, root, metadata, execution_status=status, mutate=cause)
                    self.assertEqual(result.returncode, status or 1, result.stderr)
                    self.assertEqual(calls, ["metadata", "nextest"])
                    if cause != "evidence":
                        self.assertFalse(receipts[0]["source_unchanged"])
                        self.assertEqual(receipts[0]["exit_code"], status or 1)
                    else:
                        self.assertEqual(receipts, [])

    def test_change_between_planning_and_execution_starts_no_execution(self) -> None:
        # Q11: an evidence-write boundary gives another writer time to amend
        # source after planning was verified. The final entrance checks that
        # same snapshot and refuses before polling the execution owner.
        with tempfile.TemporaryDirectory() as directory:
            root, metadata = self.fixture_repository(directory)
            (root / "crates/kernel/src/lib.rs").write_text("pub const VALUE: u8 = 2;\n")
            original_output, original_write, original_run = subprocess.check_output, Path.write_bytes, subprocess.run
            calls = []
            errors = io.StringIO()
            def output(command, **kwargs):
                if Path(command[0]).stem.lower() == "cargo":
                    calls.append(command[1])
                    return json.dumps(metadata).encode()
                return original_output(command, **kwargs)
            def write(path, data):
                result = original_write(path, data)
                if path.suffix == ".patch":
                    (root / "crates/other/src/lib.rs").write_text("pub const VALUE: u8 = 3;\n")
                return result
            def execute(command, **kwargs):
                if Path(command[0]).stem.lower() == "cargo":
                    calls.append(command[1])
                    return subprocess.CompletedProcess(command, 0)
                return original_run(command, **kwargs)
            with mock.patch.dict(globals(), ROOT=root, PROFILE=root / ".config/rust-tests.toml"), \
                    mock.patch.dict(os.environ, CARGO_TARGET_DIR=str(Path(directory) / "target")), \
                    mock.patch.object(sys, "argv", [__file__, "--base", "HEAD", "--run"]), \
                    mock.patch.object(subprocess, "check_output", side_effect=output), \
                    mock.patch.object(Path, "write_bytes", write), \
                    mock.patch.object(subprocess, "run", side_effect=execute), contextlib.redirect_stdout(io.StringIO()), \
                    contextlib.redirect_stderr(errors):
                self.assertNotEqual(main(), 0)
            self.assertEqual(calls, ["metadata"])
            self.assertIn("Source changed before affected execution", errors.getvalue())

    def test_initial_evidence_failure_starts_no_execution(self) -> None:
        # Q12: the selected source is known, but its original .patch evidence
        # cannot be retained. Refuse before the first execution invocation.
        with tempfile.TemporaryDirectory() as directory:
            root, metadata = self.fixture_repository(directory)
            (root / "crates/kernel/src/lib.rs").write_text("pub const VALUE: u8 = 2;\n")
            original_output, original_run = subprocess.check_output, subprocess.run
            calls = []
            errors = io.StringIO()
            def output(command, **kwargs):
                if Path(command[0]).stem.lower() == "cargo":
                    calls.append(command[1])
                    return json.dumps(metadata).encode()
                return original_output(command, **kwargs)
            def execute(command, **kwargs):
                if Path(command[0]).stem.lower() == "cargo":
                    calls.append(command[1])
                    return subprocess.CompletedProcess(command, 0)
                return original_run(command, **kwargs)
            with mock.patch.dict(globals(), ROOT=root, PROFILE=root / ".config/rust-tests.toml"), \
                    mock.patch.dict(os.environ, CARGO_TARGET_DIR=str(Path(directory) / "target")), \
                    mock.patch.object(sys, "argv", [__file__, "--base", "HEAD", "--run"]), \
                    mock.patch.object(subprocess, "check_output", side_effect=output), \
                    mock.patch.object(subprocess, "run", side_effect=execute), \
                    mock.patch.object(Path, "write_bytes", side_effect=OSError("fixture evidence refusal")), \
                    contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(errors):
                self.assertNotEqual(main(), 0)
            self.assertEqual(calls, ["metadata"])
            self.assertIn("fixture evidence refusal", errors.getvalue())

    def test_plan_only_cannot_mix_late_index_or_revision_with_the_old_digest(self) -> None:
        # Q10/Q11: --base without --run still owns a source-bound plan. Initial
        # metadata now projects that same capture, with no second index/HEAD
        # authority. Cross a real index/HEAD amendment before capture2 (the
        # final planning fence) and refuse before printing any plan or effects.
        for axis in ("index", "rev-parse"):
            with self.subTest(axis=axis), tempfile.TemporaryDirectory() as directory:
                root, metadata = self.fixture_repository(directory)
                (root / "crates/kernel/src/lib.rs").write_text("pub const VALUE: u8 = 2;\n")
                original_subject, original_output = working_subject, subprocess.check_output
                axis_reads = 0
                diagnostic_read = 2
                calls = []
                def read_subject():
                    nonlocal axis_reads
                    axis_reads += 1
                    if axis_reads == diagnostic_read:
                        source = root / "crates/other/src/lib.rs"
                        source.write_text("pub const VALUE: u8 = 3;\n")
                        self.git(root, "add", str(source))
                        if axis == "rev-parse":
                            self.git(root, "commit", "--quiet", "-m", "late fixture revision")
                    return original_subject()
                def output(command, **kwargs):
                    if Path(command[0]).stem.lower() == "cargo":
                        calls.append(command[1])
                        return json.dumps(metadata).encode()
                    return original_output(command, **kwargs)
                printed, errors = io.StringIO(), io.StringIO()
                with mock.patch.dict(globals(), ROOT=root, PROFILE=root / ".config/rust-tests.toml"), \
                        mock.patch.object(sys, "argv", [__file__, "--base", "HEAD"]), \
                        mock.patch.dict(globals(), working_subject=read_subject), \
                        mock.patch.object(subprocess, "check_output", side_effect=output), \
                        contextlib.redirect_stdout(printed), contextlib.redirect_stderr(errors):
                    self.assertNotEqual(main(), 0)
                self.assertEqual(calls, ["metadata"])
                self.assertEqual(printed.getvalue(), "")
                self.assertGreaterEqual(axis_reads, diagnostic_read)
                self.assertIn("Source changed during affected planning", errors.getvalue())

    def test_receipt_identity_includes_untracked_bytes_and_boundaries(self) -> None:
        # Q9/Q10: independently alter each framed component, including index
        # and the two deltas even when their combined working patch is empty.
        parts = [b"revision", b"index", b"staged", b"working"]
        expected = source_digest(*parts, {"a": b"bc"})
        # S1 golden from the original A framing, before moving its one owner.
        self.assertEqual(expected, "dbb6396b4173947748c9a8d811481cbc8fd6efc450fb52a3d4d6f9549e2bcc59")
        for axis in range(4):
            changed = [*parts]
            changed[axis] = b"other"
            self.assertNotEqual(expected, source_digest(*changed, {"a": b"bc"}))
        for files in ({"a": b"different"}, {"ab": b"c"}):
            self.assertNotEqual(expected, source_digest(*parts, files))
        self.assertEqual(source_digest(*parts, {"b": b"2", "a": b"1"}), source_digest(*parts, {"a": b"1", "b": b"2"}))

    def test_shared_reader_refusal_preserves_its_status_before_metadata(self) -> None:
        # S10: the canonical root is real, but its shared Git-read boundary
        # refuses with23/75. Main preserves that original status and executes
        # zero metadata/nextest calls, never interpreting missing facts as empty.
        for status in (23, 75):
            with self.subTest(status=status), tempfile.TemporaryDirectory() as directory:
                root, _ = self.fixture_repository(directory)
                calls = []
                original = subprocess.check_output
                def output(command, **kwargs):
                    if Path(command[0]).stem.lower() == "cargo":
                        calls.append(command[1])
                        raise AssertionError("Cargo must not run after source refusal")
                    return original(command, **kwargs)
                errors = io.StringIO()
                with mock.patch.dict(globals(), ROOT=root), \
                        mock.patch.object(sys, "argv", [__file__, "--base", "HEAD", "--run"]), \
                        mock.patch.object(subprocess, "check_output", side_effect=output), \
                        mock.patch.object(formal_sources, "_git_output", side_effect=subprocess.CalledProcessError(status, ["git", "source-read"])), \
                        contextlib.redirect_stderr(errors):
                    self.assertEqual(main(), status)
                self.assertEqual(calls, [])
                self.assertIn(f"status {status}", errors.getvalue())
    def test_shared_profile_names_declared_workspace_features(self) -> None:
        manifests = {tomllib.loads(path.read_text(encoding="utf-8"))["package"]["name"]: path for path in crate_manifests(ROOT / "crates")}
        for feature in workspace_features().split(","):
            package, name = feature.split("/", 1)
            self.assertIn(package, manifests)
            self.assertIn(name, tomllib.loads(manifests[package].read_text(encoding="utf-8")).get("features", {}))

    def test_nested_product_directories_keep_reverse_consumers_and_global_fallback(self) -> None:
        # R1 a deeply nested SDK owner selects its Platform and app consumers;
        # R2 a Platform edit excludes unrelated SDK owners; R3 a removed or
        # unknown owner still requires the full graph rather than disappearing.
        locations = {
            "engine": "crates/sdk/runtime/engine",
            "session": "crates/platform/session/session",
            "server": "crates/apps/server",
            "other": "crates/sdk/support/other",
        }
        metadata = {
            "workspace_members": list(locations),
            "packages": [{"id": name, "name": name, "manifest_path": str(ROOT / path / "Cargo.toml")} for name, path in locations.items()],
            "resolve": {"nodes": [{"id": name, "deps": [{"pkg": dep} for dep in deps]} for name, deps in (("engine", ()), ("session", ("engine",)), ("server", ("session",)), ("other", ()))]},
        }
        self.assertEqual(affected_packages(metadata, [locations["engine"] + "/src/lib.rs"])[0], ["engine", "server", "session"])
        self.assertEqual(affected_packages(metadata, [locations["session"] + "/src/lib.rs"])[0], ["server", "session"])
        self.assertEqual(affected_packages(metadata, ["crates/platform/deleted/src/lib.rs"])[0], sorted(locations))

    def test_ownership_reverse_consumers_and_global_fallback(self) -> None:
        # A1 leaf => leaf+consumer+composition; A2 unrelated owner excluded.
        # A3 manifests/CI/unowned/deleted package => full workspace. A4 only
        # docs/no changes => explicit no-work, never an invented green receipt.
        names = ("kernel", "application", "cli", "other")
        metadata = {
            "workspace_members": list(names),
            "packages": [{"id": n, "name": n, "manifest_path": str(ROOT / "crates" / n / "Cargo.toml")} for n in names],
            "resolve": {"nodes": [{"id": n, "deps": [{"pkg": d} for d in deps]} for n, deps in (("kernel", ()), ("application", ("kernel",)), ("cli", ("application",)), ("other", ()))]},
        }
        for paths, expected in ((["crates/kernel/src/lib.rs"], ["application", "cli", "kernel"]), (["crates/cli/tests/new.rs"], ["cli"]), (["docs/design.md"], []), ([], [])):
            self.assertEqual(affected_packages(metadata, paths)[0], expected)
        for path in ("Cargo.lock", "Cargo.toml", "crates/other/Cargo.toml", ".config/rust-tests.toml", "scripts/ci/check-rust.sh", "crates/deleted/src/lib.rs", "e2e/scenario.ts"):
            self.assertEqual(affected_packages(metadata, [path])[0], sorted(names))
        metadata["resolve"] = None
        with self.assertRaises(ValueError):
            affected_packages(metadata, ["crates/kernel/src/lib.rs"])

    def test_explain_summarizes_bulk_ignored_paths_unless_verbose(self) -> None:
        # Small ignored sets stay expanded; large ignored sets (>10) collapse
        # to one summary line while preserving all Rust/gate per-file lines.
        small_ignored = [f"docs/page-{i:02d}.md" for i in range(EXPLAIN_IGNORED_SUMMARY_THRESHOLD)]
        small_changed = ["crates/kernel/src/lib.rs", *small_ignored]
        small_lines = explain(small_changed)
        self.assertEqual(len(small_lines), 1 + EXPLAIN_IGNORED_SUMMARY_THRESHOLD)
        self.assertTrue(all("non-Rust paths ignored" not in line for line in small_lines))

        many_ignored = [f"web/src/file-{i:02d}.ts" for i in range(EXPLAIN_IGNORED_SUMMARY_THRESHOLD + 5)]
        mixed = ["crates/kernel/src/lib.rs", "scripts/ci/check_dependency_sources.py", *many_ignored]
        summarized = explain(mixed)
        self.assertEqual(len(summarized), 3)
        self.assertIn("explain: crates/kernel/src/lib.rs: Rust build input", summarized[0])
        self.assertIn("explain: scripts/ci/check_dependency_sources.py: gate script", summarized[1])
        self.assertEqual(
            summarized[2],
            f"explain: {len(many_ignored)} non-Rust paths ignored "
            "(set AWAKEN_VERBOSE_EXPLAIN=1 or pass --verbose for full list)",
        )
        # Ensure ci_performance.py's `^explain: (.+?): ` extractor never treats
        # the summary line as a file path.
        extracted = re.findall(r"^explain: (.+?): ", "\n".join(summarized), re.MULTILINE)
        self.assertEqual(extracted, ["crates/kernel/src/lib.rs", "scripts/ci/check_dependency_sources.py"])

        verbose_lines = explain(mixed, verbose=True)
        self.assertEqual(len(verbose_lines), len(mixed))
        self.assertEqual(
            sum(1 for line in verbose_lines if line.endswith("not a Rust gate input -> ignored")),
            len(many_ignored),
        )

    def test_gate_scope_explain_honors_verbose_flag_and_env(self) -> None:
        ignored_count = EXPLAIN_IGNORED_SUMMARY_THRESHOLD + 3
        changed = [f"docs/note-{i:02d}.md" for i in range(ignored_count)]
        base_argv = [__file__, "--gate-scope", "--base", "HEAD", "--explain"]

        def run_cli(argv: list[str], extra_env: dict[str, str] | None = None) -> tuple[int, str, str]:
            out, err = io.StringIO(), io.StringIO()
            env_patch = dict(os.environ)
            env_patch.pop("AWAKEN_VERBOSE_EXPLAIN", None)
            if extra_env:
                env_patch.update(extra_env)
            with mock.patch.dict(os.environ, env_patch, clear=True), \
                    mock.patch.object(sys, "argv", argv), \
                    mock.patch.dict(globals(), git_output=lambda *_args: b"a" * 40 + b"\n",
                                    changed_sources=lambda _base: changed), \
                    contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                rc = main()
            return rc, out.getvalue(), err.getvalue()

        rc, out, err = run_cli(base_argv)
        self.assertEqual(rc, 0, err)
        self.assertIn("scope=none", out)
        self.assertIn(f"explain: {ignored_count} non-Rust paths ignored", err)
        self.assertNotIn("docs/note-00.md", err)

        rc, out, err = run_cli([*base_argv, "--verbose"])
        self.assertEqual(rc, 0, err)
        self.assertIn("explain: docs/note-00.md: not a Rust gate input -> ignored", err)
        self.assertNotIn("non-Rust paths ignored", err)

        rc, out, err = run_cli(base_argv, {"AWAKEN_VERBOSE_EXPLAIN": "1"})
        self.assertEqual(rc, 0, err)
        self.assertIn("explain: docs/note-00.md: not a Rust gate input -> ignored", err)
        self.assertNotIn("non-Rust paths ignored", err)

    _workspace_metadata_cache: dict | None = None

    @classmethod
    def workspace_metadata(cls) -> dict:
        if cls._workspace_metadata_cache is None:
            from formal_sources import detached_git_environment
            environment = {
                **detached_git_environment(),
                "CARGO_TARGET_DIR": str(ROOT / "target"),
                "CARGO_BUILD_BUILD_DIR": str(ROOT / "target"),
            }
            cls._workspace_metadata_cache = json.loads(subprocess.check_output(
                crate_test.native_command(
                    ["cargo", "metadata", "--locked", "--format-version", "1", "--all-features"],
                    environment,
                ),
                cwd=ROOT,
                env=environment,
            ))
        return cls._workspace_metadata_cache

    def test_revdep_unit_plan_workspace_awaken_runtime_includes_session_executor_and_1hop(self) -> None:
        metadata = self.workspace_metadata()
        plan = revdep_unit_plan(
            metadata,
            ["crates/sdk/runtime/awaken-runtime/src/engine/tool_execution.rs"],
            ROOT,
        )
        self.assertEqual(plan["status"], "selected")
        self.assertFalse(plan["capped"])
        self.assertEqual(plan["changed_crates"], ["awaken-runtime"])
        self.assertIn("awaken-runtime", plan["selected_packages"])
        self.assertIn("awaken-session-executor", plan["selected_packages"])
        self.assertIn("awaken-session-executor", plan["reverse_dependents"])
        self.assertIn("awaken-coordinator", plan["selected_packages"])
        # Pure binary-only dependent is excluded cleanly from --lib execution.
        self.assertIn("awaken-sdk-server", plan["excluded_packages"])
        self.assertNotIn("awaken-sdk-server", plan["selected_packages"])
        # Strictly 1-hop: awaken-cli depends on awaken-session-executor/awaken-coordinator,
        # not directly on awaken-runtime.
        self.assertNotIn("awaken-cli", plan["selected_packages"])
        self.assertEqual(plan["selected_packages"], sorted(set(plan["selected_packages"])))
        self.assertEqual(plan["command"][:5], ["cargo", "nextest", "run", "--locked", "--lib"])
        self.assertIn("--no-tests=pass", plan["command"])
        self.assertEqual(plan["command"][-2:], ["-E", REVDEP_FAST_UNIT_FILTER])

    def test_revdep_unit_plan_workspace_awaken_sqlite_pool_includes_coordinator_and_1hop(self) -> None:
        metadata = self.workspace_metadata()
        plan = revdep_unit_plan(
            metadata,
            ["crates/platform/storage/awaken-sqlite-pool/src/pool.rs"],
            ROOT,
        )
        self.assertEqual(plan["status"], "selected")
        self.assertFalse(plan["capped"])
        self.assertEqual(plan["changed_crates"], ["awaken-sqlite-pool"])
        self.assertIn("awaken-sqlite-pool", plan["selected_packages"])
        self.assertIn("awaken-coordinator", plan["selected_packages"])
        self.assertIn("awaken-coordinator", plan["reverse_dependents"])
        self.assertIn("awaken-store-sqlite", plan["selected_packages"])
        self.assertNotIn("awaken-cli", plan["selected_packages"])
        self.assertEqual(plan["selected_packages"], sorted(set(plan["selected_packages"])))

    def test_revdep_unit_plan_leaf_app_crate_selects_only_itself(self) -> None:
        metadata = self.workspace_metadata()
        # Leaf app/bootstrap crate with a library target and 0 reverse dependents.
        leaf = revdep_unit_plan(metadata, ["crates/apps/awaken-sandbox/src/lib.rs"], ROOT)
        self.assertEqual(leaf["status"], "selected")
        self.assertEqual(leaf["changed_crates"], ["awaken-sandbox"])
        self.assertEqual(leaf["reverse_dependents"], [])
        self.assertEqual(leaf["selected_packages"], ["awaken-sandbox"])
        # Pure binary-only leaf app crate with 0 reverse dependents is excluded from --lib.
        bin_only = revdep_unit_plan(metadata, ["crates/apps/awaken-control-process/src/main.rs"], ROOT)
        self.assertEqual(bin_only["status"], "none")
        self.assertEqual(bin_only["changed_crates"], ["awaken-control-process"])
        self.assertEqual(bin_only["excluded_packages"], ["awaken-control-process"])
        self.assertEqual(bin_only["selected_packages"], [])
        self.assertEqual(bin_only["command"], [])

    def test_revdep_unit_plan_non_rust_and_global_inputs(self) -> None:
        metadata = self.workspace_metadata()
        for non_rust in (
            [],
            ["docs/design/architecture.md", "README.md", "web/src/App.tsx", "e2e/scenario.mjs"],
        ):
            with self.subTest(changed=non_rust):
                plan = revdep_unit_plan(metadata, non_rust, ROOT)
                self.assertEqual(plan["status"], "none")
                self.assertEqual(plan["changed_crates"], [])
                self.assertEqual(plan["reverse_dependents"], [])
                self.assertEqual(plan["selected_packages"], [])
                self.assertEqual(plan["command"], [])

        global_only = revdep_unit_plan(metadata, ["Cargo.lock"], ROOT)
        self.assertEqual(global_only["status"], "deferred")
        self.assertEqual(global_only["global_inputs"], ["Cargo.lock"])
        self.assertEqual(global_only["selected_packages"], [])
        self.assertEqual(global_only["command"], [])

        # Mixed global + owned crate still tests the owned crate and its 1-hop dependents.
        mixed = revdep_unit_plan(
            metadata,
            ["Cargo.lock", "crates/apps/awaken-sandbox/src/lib.rs"],
            ROOT,
        )
        self.assertEqual(mixed["status"], "selected")
        self.assertEqual(mixed["selected_packages"], ["awaken-sandbox"])
        self.assertEqual(mixed["global_inputs"], ["Cargo.lock"])

    def test_revdep_unit_plan_fanout_budget_priority_determinism_and_no_duplicates(self) -> None:
        root = Path("/repository")

        def pkg(name: str, kind: str = "lib") -> dict:
            return {
                "id": name,
                "name": name,
                "manifest_path": str(root / "crates" / name / "Cargo.toml"),
                "targets": [{"name": name, "kind": [kind], "test": True}],
            }

        def dep(target: str, kind: str | None = None) -> dict:
            return {"pkg": target, "dep_kinds": [{"kind": kind}]}

        metadata = {
            "workspace_members": [
                "core", "norm_a", "norm_b", "norm_c", "norm_d",
                "dev_a", "dev_b", "bin_consumer", "two_hop", "unrelated",
            ],
            "packages": [
                pkg("core"), pkg("norm_a"), pkg("norm_b"), pkg("norm_c"), pkg("norm_d"),
                pkg("dev_a"), pkg("dev_b"), pkg("bin_consumer", kind="bin"),
                pkg("two_hop"), pkg("unrelated"),
            ],
            "resolve": {
                "nodes": [
                    {"id": "core", "deps": []},
                    {"id": "norm_a", "deps": [dep("core", None)]},
                    {"id": "norm_b", "deps": [dep("core", None), dep("core", "dev")]},
                    {"id": "norm_c", "deps": [dep("core", "build")]},
                    {"id": "norm_d", "deps": [dep("core", None)]},
                    {"id": "dev_a", "deps": [dep("core", "dev")]},
                    {"id": "dev_b", "deps": [dep("core", "dev")]},
                    {"id": "bin_consumer", "deps": [dep("core", None)]},
                    {"id": "two_hop", "deps": [dep("norm_a", None)]},
                    {"id": "unrelated", "deps": []},
                ],
            },
        }
        # Budget of 4 keeps changed ("core") + first 3 normal/build dependents,
        # omitting norm_d and dev-only dependents, excluding bin_consumer and two_hop.
        plan_a = revdep_unit_plan(
            metadata,
            ["crates/core/src/a.rs", "crates/core/src/b.rs", "crates/core/src/a.rs"],
            root,
            max_packages=4,
        )
        plan_b = revdep_unit_plan(
            metadata,
            ["crates/core/src/b.rs", "crates/core/src/a.rs"],
            root,
            max_packages=4,
        )
        self.assertEqual(plan_a, plan_b)
        self.assertEqual(plan_a["status"], "capped")
        self.assertTrue(plan_a["capped"])
        self.assertEqual(plan_a["selected_packages"], ["core", "norm_a", "norm_b", "norm_c"])
        self.assertEqual(plan_a["omitted_packages"], ["dev_a", "dev_b", "norm_d"])
        self.assertEqual(plan_a["excluded_packages"], ["bin_consumer"])
        self.assertNotIn("two_hop", plan_a["selected_packages"])
        self.assertNotIn("two_hop", plan_a["omitted_packages"])
        self.assertNotIn("unrelated", plan_a["selected_packages"])

        # Real workspace core leaf crate (awaken-sync) cleanly caps at default budget.
        sync_plan = revdep_unit_plan(
            self.workspace_metadata(),
            ["crates/sdk/support/awaken-sync/src/lib.rs"],
            ROOT,
        )
        self.assertEqual(sync_plan["status"], "capped")
        self.assertTrue(sync_plan["capped"])
        self.assertEqual(len(sync_plan["selected_packages"]), REVDEP_DEFAULT_MAX_PACKAGES)
        self.assertEqual(
            sync_plan["selected_packages"],
            sorted(set(sync_plan["selected_packages"])),
        )
        self.assertIn("awaken-sync", sync_plan["selected_packages"])
        self.assertGreater(len(sync_plan["omitted_packages"]), 0)

    def test_revdep_unit_plan_cli_json_lines_and_fast_non_rust_path(self) -> None:
        # Non-Rust changed path returns empty selection without invoking Cargo.
        out, err = io.StringIO(), io.StringIO()
        with mock.patch.object(
            sys, "argv", [__file__, "--revdep-unit-plan", "--changed-path", "docs/guide.md"]
        ), mock.patch.object(
            subprocess, "check_output", side_effect=AssertionError("Cargo must not run for non-Rust paths")
        ), contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            rc = main()
        self.assertEqual(rc, 0, err.getvalue())
        payload = json.loads(out.getvalue())
        self.assertEqual(payload["status"], "none")
        self.assertEqual(payload["selected_packages"], [])

        # Real CLI lines output for awaken-runtime is LF-delimited and parseable by bash.
        raw = subprocess.check_output(
            [
                sys.executable,
                str(Path(__file__).resolve()),
                "--revdep-unit-plan",
                "--changed-path",
                "crates/sdk/runtime/awaken-runtime/src/engine/tool_execution.rs",
                "--format",
                "lines",
            ],
            cwd=ROOT,
        )
        self.assertNotIn(b"\r", raw)
        lines = raw.decode("utf-8").splitlines()
        self.assertIn("status=selected", lines)
        self.assertIn(f"filter={REVDEP_FAST_UNIT_FILTER}", lines)
        pkgs = [line for line in lines if "=" not in line]
        self.assertIn("awaken-runtime", pkgs)
        self.assertIn("awaken-session-executor", pkgs)

        # AWAKEN_REVDEP_MAX_PACKAGES env var overrides the default budget.
        self.assertEqual(_resolve_revdep_max_packages(None, {"AWAKEN_REVDEP_MAX_PACKAGES": "7"}), 7)
        with self.assertRaises(ValueError):
            _resolve_revdep_max_packages(None, {"AWAKEN_REVDEP_MAX_PACKAGES": "0"})
        with self.assertRaises(ValueError):
            _resolve_revdep_max_packages(None, {"AWAKEN_REVDEP_MAX_PACKAGES": "not-an-int"})


def main() -> int:
    parser = argparse.ArgumentParser(allow_abbrev=False)
    parser.add_argument("--features", action="store_true")
    parser.add_argument("--production-selection", action="store_true",
                        help="print the production lint's package and feature arguments, one per line")
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--source-digest", action="store_true")
    parser.add_argument("--base")
    parser.add_argument("--run", action="store_true")
    parser.add_argument("--gate-scope", action="store_true")
    parser.add_argument("--revdep-unit-plan", action="store_true",
                        help="plan 1-hop reverse-dependency fast unit tests for changed Rust crates")
    parser.add_argument("--changed-path", action="append", default=None,
                        help="explicit repo-relative changed path for --revdep-unit-plan (repeatable)")
    parser.add_argument("--max-packages", type=int, default=None,
                        help=f"maximum package count for --revdep-unit-plan (default {REVDEP_DEFAULT_MAX_PACKAGES})")
    parser.add_argument("--format", choices=("json", "lines"), default="json",
                        help="output format for --revdep-unit-plan (json or lines)")
    parser.add_argument("--entry", default=GATE, help="gate script whose scope is planned (default check-rust.sh)")
    parser.add_argument("--explain", action="store_true", help="also print why each changed path counts (stderr)")
    parser.add_argument("--verbose", action="store_true",
                        help="print every ignored non-Rust path when --explain is set")
    parser.add_argument("--mode", choices=[mode.removeprefix("--") for mode in HOOK_MODES],
                        help="plan for one check-rust.sh hook mode, quick or push (default both)")
    args = parser.parse_args()
    if args.production_selection:
        if len(sys.argv) != 2:
            parser.error("--production-selection is a standalone mode")
        # Preserve LF framing when a native Windows Python feeds Git Bash.
        sys.stdout.buffer.write(("\n".join(production_selection()) + "\n").encode("utf-8"))
        return 0
    if args.revdep_unit_plan:
        if (args.run or args.features or args.self_test or args.source_digest
                or args.gate_scope or args.mode or args.explain or args.verbose):
            parser.error("--revdep-unit-plan takes only --base or --changed-path, --max-packages and --format")
        if bool(args.base) == (args.changed_path is not None):
            parser.error("--revdep-unit-plan requires exactly one of --base or --changed-path")
        try:
            max_packages = _resolve_revdep_max_packages(args.max_packages)
            if args.changed_path is not None:
                changed = [p.replace("\\", "/").removeprefix("./") for p in args.changed_path if p]
            else:
                base = git_output("rev-parse", "--verify", "--end-of-options", args.base + "^{commit}").decode().strip()
                changed = changed_sources(base)
            if not _relevant_rust_paths(changed):
                plan = _empty_revdep_plan(
                    max_packages=max_packages,
                    status="none",
                    reason="no Rust crate input changed",
                )
            else:
                environment = crate_test.environment(ROOT)
                metadata = json.loads(subprocess.check_output(crate_test.native_command(
                    ["cargo", "metadata", "--locked", "--format-version", "1", "--all-features"], environment),
                    cwd=ROOT, env=environment))
                plan = revdep_unit_plan(metadata, changed, ROOT, max_packages=max_packages)
        except subprocess.CalledProcessError as error:
            status = error.returncode if error.returncode >= 0 else 128 - error.returncode
            if error.output:
                print(os.fsdecode(error.output), file=sys.stderr, end="")
            print(f"Cannot establish the revdep unit test plan (status {status}): {error.cmd}", file=sys.stderr)
            return status
        except (OSError, ValueError, KeyError, TypeError) as error:
            print(f"Cannot establish the revdep unit test plan: {error}", file=sys.stderr)
            return 1
        if args.format == "lines":
            sys.stdout.buffer.write(format_revdep_unit_lines(plan).encode("utf-8"))
        else:
            print(json.dumps(plan, indent=2), flush=True)
        return 0
    if args.gate_scope:
        if (not args.base or args.run or args.features or args.self_test or args.source_digest
                or args.changed_path is not None or args.max_packages is not None or args.format != "json"):
            parser.error("--gate-scope takes only --base, --entry, --mode, --explain and --verbose")
        try:
            base = git_output("rev-parse", "--verify", "--end-of-options", args.base + "^{commit}").decode().strip()
            changed = changed_sources(base)
            modes = ("--" + args.mode,) if args.mode else HOOK_MODES
            if args.explain:
                verbose_explain = _verbose_explain_requested(args.verbose)
                for line in explain(changed, args.entry, modes, verbose=verbose_explain):
                    print(line, file=sys.stderr)
            if not any(generate_hooks.glob_matches(glob, path) for path in changed
                       for glob in (*rust_inputs(), *sorted(gate_scripts(args.entry, modes)))):
                kind, packages, reason, scripts = "none", [], "no Rust build input or gate script changed", []
            else:
                environment = crate_test.environment(ROOT)
                # Every feature and platform: an edge that exists in any graph a
                # scoped step compiles must reach the consumer set.
                metadata = json.loads(subprocess.check_output(crate_test.native_command(
                    ["cargo", "metadata", "--locked", "--format-version", "1", "--all-features"], environment),
                    cwd=ROOT, env=environment))
                kind, packages, reason, scripts = gate_plan(metadata, changed, ROOT, args.entry, modes)
        except (OSError, ValueError, KeyError, TypeError, subprocess.CalledProcessError) as error:
            print(f"Cannot establish the gate scope: {error}", file=sys.stderr)
            return 1
        print(f"scope={kind}")
        print(f"reason={reason}")
        for script in scripts:
            print(f"script={script}")
        for package in packages:
            print(package)
        return 0
    if args.features or args.self_test or args.source_digest:
        if (args.base or args.run or args.verbose or args.changed_path is not None
                or args.max_packages is not None or args.format != "json"
                or sum((args.features, args.self_test, args.source_digest)) != 1):
            parser.error("--features, --source-digest and --self-test are standalone modes")
        if args.source_digest:
            print(source_snapshot()[0])
            return 0
        if args.features:
            print(workspace_features())
            return 0
        return int(not unittest.TextTestRunner(verbosity=2).run(unittest.defaultTestLoader.loadTestsFromTestCase(PlanTests)).wasSuccessful())
    if args.changed_path is not None or args.max_packages is not None or args.format != "json":
        parser.error("--changed-path, --max-packages and --format require --revdep-unit-plan")
    if not args.base:
        parser.error("--base is required for an affected plan")
    try:
        # Bind the selection before reading base, feature profile or metadata.
        # The later equality check must not bless a new subject with an old plan.
        fingerprint, facts = working_subject()
        base = git_output("rev-parse", "--verify", "--end-of-options", args.base + "^{commit}").decode().strip()
        changed = changed_sources(base)
        feature_names, companions = crate_test.load_profile(PROFILE)
        environment = crate_test.environment(ROOT)
        metadata = crate_test.full_graph_metadata(feature_names, root=ROOT, environment=environment, host_only=False)
        selected, reason = affected_packages(metadata, changed, ROOT)
        errors = crate_test.companion_errors(metadata, companions, ROOT)
        if errors:
            raise crate_test.PlanError("; ".join(errors))
        commands = crate_test.plan_packages(metadata, feature_names, companions, selected, []) if selected else []
        command = commands[-1] if commands else []
        plan = {"schema_version": 1, "kind": "local-affected", "revision": facts["revision"].decode().strip(), "base": base, "changed": changed, "selected_packages": selected, "reason": reason, "command": command if selected else [], "full_gate": False,
                "source_kind": "working-tree", "source_digest": fingerprint, "index_tree": facts["index_tree"].decode().strip(),
                "untracked_files": {name: hashlib.sha256(data).hexdigest() for name, data in facts["untracked"].items()}}
        plan["commands"] = commands
        # Metadata projects the first capture. This fresh final fence still
        # refuses any late source axis, including no-run/no-work plans.
        if source_snapshot()[0] != fingerprint:
            raise ValueError("Source changed during affected planning; no execution started")
        print(json.dumps(plan, indent=2), flush=True)
        if not args.run or not commands:
            return 0
        directory = Path(environment["CARGO_TARGET_DIR"]) / "test-timings"
        directory.mkdir(parents=True, exist_ok=True)
        receipt = directory / f"affected-{time.time_ns()}.json"
        receipt.with_suffix(".patch").write_bytes(facts["patch"])
        if source_snapshot()[0] != fingerprint:
            raise ValueError("Source changed before affected execution; no execution started")
        started = time.monotonic()
        def verify():
            if source_snapshot()[0] != fingerprint:
                raise ValueError("Source changed before or during affected execution")
        def record(rows):
            plan.update(status="running", rows=rows)
            receipt.write_text(json.dumps(plan, indent=2), encoding="utf-8")
        environment['AWAKEN_BUILD_SOURCE_DIGEST'] = fingerprint
        status, rows = crate_test.execute_commands(commands, environment, root=ROOT, verify=verify, record=record)
        try:
            unchanged = source_snapshot()[0] == fingerprint
        except (OSError, ValueError, subprocess.CalledProcessError) as error:
            print(f"Cannot verify affected execution subject: {error}", file=sys.stderr)
            unchanged = False
        if not unchanged:
            print("Source changed during affected execution; result cannot qualify this tree", file=sys.stderr)
            status = status or 1
        plan.update(status="passed" if status == 0 else "failed", rows=rows, exit_code=status,
                    source_unchanged=unchanged, duration_seconds=time.monotonic() - started)
        try:
            receipt.write_text(json.dumps(plan, indent=2), encoding="utf-8")
        except OSError as error:
            print(f"Cannot retain affected execution evidence: {error}", file=sys.stderr)
            return status or 1
        print(f"Affected execution evidence: {receipt}")
        return status
    except subprocess.CalledProcessError as error:
        # Planning refusal is the command's refusal, not Python's generic 1.
        # In particular metadata75 must stop before nextest or PASS evidence.
        status = error.returncode if error.returncode >= 0 else 128 - error.returncode
        if error.output:
            print(os.fsdecode(error.output), file=sys.stderr, end="")
        print(f"Affected planning command failed (status {status}); no execution started: {error.cmd}", file=sys.stderr)
        return status
    except (OSError, ValueError, KeyError, TypeError, crate_test.PlanError) as error:
        print(f"Cannot establish affected working subject or plan: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
