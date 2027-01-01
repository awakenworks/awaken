#!/usr/bin/env python3
"""Compile-time / pre-commit guard for monorepo git-hosted dependency pins.

Prevents split commits and missing pnpm `allowBuilds` entries (which fail CI
cold installs with `ERR_PNPM_GIT_DEP_PREPARE_NOT_ALLOWED`):
1. Every workspace `package.json` and root `Cargo.toml` referencing the same
   GitHub repository must pin the exact same commit SHA.
2. Every git-hosted tarball in `pnpm-lock.yaml` must have a matching
   `allowBuilds` entry in `pnpm-workspace.yaml`.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

INPUT_GLOBS = (
    "Cargo.toml",
    "package.json",
    "web/package.json",
    "packages/*/package.json",
    "examples/*/package.json",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
)

GIT_DEP_RE = re.compile(
    r"git\+https://github\.com/([^/]+/[^/#.]+?)(?:\.git)?#([0-9a-f]{40})"
)
CARGO_GIT_RE = re.compile(
    r'git\s*=\s*"https://github\.com/([^/]+/[^/"]+?)(?:\.git)?".*?rev\s*=\s*"([0-9a-f]{40})"'
)
LOCK_GIT_PKG_RE = re.compile(
    r"^\s*'([^']+@https://codeload\.github\.com/[^/]+/[^/]+/tar\.gz/[0-9a-f]{40})':\s*$"
)
ALLOW_BUILD_RE = re.compile(r'^\s*"([^"]+@https://codeload\.github\.com/[^"]+)":\s*true\s*$')


def check_repo(root: Path) -> list[str]:
    errors: list[str] = []
    repo_pins: dict[str, dict[str, list[str]]] = {}

    # 1. Scan Cargo.toml for GitHub rev pins.
    cargo_toml = root / "Cargo.toml"
    if cargo_toml.exists():
        for line in cargo_toml.read_text(encoding="utf-8").splitlines():
            m = CARGO_GIT_RE.search(line)
            if m:
                repo, rev = m.group(1), m.group(2)
                repo_pins.setdefault(repo, {}).setdefault(rev, []).append("Cargo.toml")

    # 2. Scan workspace package.json files.
    pkg_files = [root / "package.json", root / "web" / "package.json"]
    for pattern in ("packages/*/package.json", "examples/*/package.json"):
        pkg_files.extend(sorted(root.glob(pattern)))
    seen: set[Path] = set()
    for pkg in pkg_files:
        if not pkg.exists():
            continue
        rp = pkg.resolve()
        if rp in seen:
            continue
        seen.add(rp)
        rel = str(pkg.relative_to(root))
        doc = json.loads(pkg.read_text(encoding="utf-8"))
        for section in ("dependencies", "devDependencies", "optionalDependencies"):
            deps = doc.get(section)
            if not isinstance(deps, dict):
                continue
            for dep_name, spec in deps.items():
                if not isinstance(spec, str):
                    continue
                m = GIT_DEP_RE.search(spec)
                if m:
                    repo, rev = m.group(1), m.group(2)
                    repo_pins.setdefault(repo, {}).setdefault(rev, []).append(
                        f"{rel} ({dep_name})"
                    )

    for repo, by_rev in sorted(repo_pins.items()):
        if len(by_rev) > 1:
            details = "; ".join(
                f"{rev[:10]} in {', '.join(locs)}" for rev, locs in sorted(by_rev.items())
            )
            errors.append(
                f"git dependency `{repo}` has split pins across the monorepo: {details}"
            )

    # 3. Verify every git-hosted tarball in pnpm-lock.yaml has an allowBuilds entry.
    lockfile = root / "pnpm-lock.yaml"
    ws_file = root / "pnpm-workspace.yaml"
    if lockfile.exists() and ws_file.exists():
        allowed: set[str] = set()
        for line in ws_file.read_text(encoding="utf-8").splitlines():
            m = ALLOW_BUILD_RE.match(line)
            if m:
                allowed.add(m.group(1))
        in_packages = False
        for line in lockfile.read_text(encoding="utf-8").splitlines():
            if line == "packages:":
                in_packages = True
                continue
            if in_packages and line and not line.startswith((" ", "\t")):
                in_packages = False
            if in_packages:
                m = LOCK_GIT_PKG_RE.match(line)
                if m and m.group(1) not in allowed:
                    errors.append(
                        f"git-hosted package `{m.group(1)}` in pnpm-lock.yaml is missing from pnpm-workspace.yaml allowBuilds"
                    )

    return errors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--root", type=Path, default=ROOT)
    args = parser.parse_args()
    errors = check_repo(args.root)
    if errors:
        for err in errors:
            print(f"ERROR: {err}", file=sys.stderr)
        return 1
    print("OK - monorepo git dependency pins and pnpm allowBuilds are consistent.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
