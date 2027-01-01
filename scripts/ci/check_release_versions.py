#!/usr/bin/env python3
"""Verify release version consistency across Cargo.toml, Helm chart, Compose, and docs.

Two-stage design:
1. Default (PR / local CI): verifies every release reference in README.md,
   README.zh-CN.md, deploy/README.md, deploy/compose.yaml, Chart.yaml, and
   deploy/charts/awaken/README.md matches [workspace.package].version in root
   Cargo.toml. Zero network access; never deadlocks version-bump PRs before a
   tag exists.
2. Tag release (--tag vX.Y.Z): additionally enforces that the git tag equals
   v<workspace.package.version> and CHANGELOG.md has a dated section for X.Y.Z
   (not Unreleased).
"""

from __future__ import annotations

import argparse
import re
import sys
import tempfile
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SEMVER_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+$")
TAG_RE = re.compile(r"^v([0-9]+\.[0-9]+\.[0-9]+)$")

# Release-version patterns audited in user-facing READMEs and deployment docs.
DOC_VERSION_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    ("GitHub Release URL", re.compile(r"releases/download/v([0-9]+\.[0-9]+\.[0-9]+)/")),
    ("Raw GitHub file URL", re.compile(r"raw\.githubusercontent\.com/awakenworks/awaken/v([0-9]+\.[0-9]+\.[0-9]+)/")),
    ("install.sh argument", re.compile(r"install\.sh\s+v([0-9]+\.[0-9]+\.[0-9]+)\b")),
    ("install.ps1 argument", re.compile(r"-Version\s+v([0-9]+\.[0-9]+\.[0-9]+)\b")),
    ("Helm chart --version", re.compile(r"charts/awaken(?:\s|\\|\n)+--version\s+([0-9]+\.[0-9]+\.[0-9]+)\b")),
    ("GHCR image tag", re.compile(r"ghcr\.io/awakenworks/awaken(?:-(?:control|coordinator|worker|sandbox))?:v([0-9]+\.[0-9]+\.[0-9]+)\b")),
    ("AWAKEN_VERSION env", re.compile(r"AWAKEN_VERSION[:=-]+v([0-9]+\.[0-9]+\.[0-9]+)\b")),
    ("Release archive name", re.compile(r"awaken-v([0-9]+\.[0-9]+\.[0-9]+)-")),
)

AUDITED_DOCS: tuple[str, ...] = (
    "README.md",
    "README.zh-CN.md",
    "deploy/README.md",
    "deploy/charts/awaken/README.md",
)


def parse_workspace_version(cargo_toml: str) -> str | None:
    in_workspace_pkg = False
    for line in cargo_toml.splitlines():
        stripped = line.strip()
        if stripped.startswith("["):
            in_workspace_pkg = stripped == "[workspace.package]"
            continue
        if in_workspace_pkg:
            match = re.match(r'^version\s*=\s*"([0-9]+\.[0-9]+\.[0-9]+)"', stripped)
            if match:
                return match.group(1)
    return None


def parse_chart_versions(chart_yaml: str) -> tuple[str | None, str | None]:
    chart_version = None
    app_version = None
    for line in chart_yaml.splitlines():
        stripped = line.strip()
        if chart_version is None:
            m = re.match(r'^version:\s*"?([0-9]+\.[0-9]+\.[0-9]+)"?$', stripped)
            if m:
                chart_version = m.group(1)
        if app_version is None:
            m = re.match(r'^appVersion:\s*"?([0-9]+\.[0-9]+\.[0-9]+)"?$', stripped)
            if m:
                app_version = m.group(1)
    return chart_version, app_version


def check_repository(root: Path, expected_tag: str | None = None) -> list[str]:
    failures: list[str] = []

    cargo_path = root / "Cargo.toml"
    if not cargo_path.is_file():
        return [f"missing {cargo_path}"]
    version = parse_workspace_version(cargo_path.read_text(encoding="utf-8"))
    if not version or not SEMVER_RE.match(version):
        return ["Cargo.toml: missing [workspace.package] semver version"]

    if expected_tag is not None:
        tag_match = TAG_RE.match(expected_tag)
        if not tag_match:
            failures.append(f"release tag {expected_tag!r} must match vMAJOR.MINOR.PATCH")
        elif tag_match.group(1) != version:
            failures.append(
                f"release tag {expected_tag} does not match Cargo.toml [workspace.package].version ({version})"
            )

    chart_path = root / "deploy/charts/awaken/Chart.yaml"
    if not chart_path.is_file():
        failures.append("missing deploy/charts/awaken/Chart.yaml")
    else:
        chart_ver, app_ver = parse_chart_versions(chart_path.read_text(encoding="utf-8"))
        if chart_ver != version:
            failures.append(
                f"deploy/charts/awaken/Chart.yaml version ({chart_ver}) != Cargo.toml ({version})"
            )
        if app_ver != version:
            failures.append(
                f"deploy/charts/awaken/Chart.yaml appVersion ({app_ver}) != Cargo.toml ({version})"
            )

    compose_path = root / "deploy/compose.yaml"
    if not compose_path.is_file():
        failures.append("missing deploy/compose.yaml")
    else:
        compose_text = compose_path.read_text(encoding="utf-8")
        expected_ref = f"${{AWAKEN_VERSION:-v{version}}}"
        if expected_ref not in compose_text:
            failures.append(
                f"deploy/compose.yaml must default image tag to {expected_ref}"
            )

    for rel in AUDITED_DOCS:
        doc_path = root / rel
        if not doc_path.is_file():
            failures.append(f"missing {rel}")
            continue
        text = doc_path.read_text(encoding="utf-8")
        matched_any = False
        for label, pattern in DOC_VERSION_PATTERNS:
            for match in pattern.finditer(text):
                matched_any = True
                found = match.group(1)
                if found != version:
                    failures.append(
                        f"{rel}: {label} references {found}, expected {version}"
                    )
        if not matched_any:
            failures.append(f"{rel}: expected at least one release version reference")

    if expected_tag is not None:
        changelog_path = root / "CHANGELOG.md"
        if not changelog_path.is_file():
            failures.append("missing CHANGELOG.md")
        else:
            changelog_text = changelog_path.read_text(encoding="utf-8")
            dated_re = re.compile(
                rf"^## \[{re.escape(version)}\] - [0-9]{{4}}-[0-9]{{2}}-[0-9]{{2}}\s*$",
                re.MULTILINE,
            )
            if not dated_re.search(changelog_text):
                failures.append(
                    f"CHANGELOG.md must contain a dated heading '## [{version}] - YYYY-MM-DD' before tagging {expected_tag}"
                )

    return failures


def run_self_test() -> int:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "deploy/charts/awaken").mkdir(parents=True)

        def write_valid(ver: str = "1.0.0", dated_changelog: bool = False) -> None:
            (root / "Cargo.toml").write_text(
                f'[workspace.package]\nversion = "{ver}"\n', encoding="utf-8"
            )
            (root / "deploy/charts/awaken/Chart.yaml").write_text(
                f'version: {ver}\nappVersion: "{ver}"\n', encoding="utf-8"
            )
            (root / "deploy/compose.yaml").write_text(
                f"image: ghcr.io/awakenworks/awaken:${{AWAKEN_VERSION:-v{ver}}}\n",
                encoding="utf-8",
            )
            (root / "README.md").write_text(
                f"https://github.com/awakenworks/awaken/releases/download/v{ver}/install.sh\n"
                f"sh install.sh v{ver}\n"
                f"helm install awaken oci://ghcr.io/awakenworks/charts/awaken --version {ver}\n",
                encoding="utf-8",
            )
            (root / "README.zh-CN.md").write_text(
                f"sh install.sh v{ver}\n-Version v{ver}\n", encoding="utf-8"
            )
            (root / "deploy/README.md").write_text(
                f"AWAKEN_VERSION=v{ver} docker compose up -d\n"
                f"awaken-v{ver}-x86_64-unknown-linux-gnu.tar.gz\n",
                encoding="utf-8",
            )
            (root / "deploy/charts/awaken/README.md").write_text(
                f"helm install awaken oci://ghcr.io/awakenworks/charts/awaken \\\n  --version {ver}\n"
                f"image: ghcr.io/awakenworks/awaken-control:v{ver}\n",
                encoding="utf-8",
            )
            heading = f"## [{ver}] - 2026-12-19" if dated_changelog else f"## [{ver}] - Unreleased"
            (root / "CHANGELOG.md").write_text(f"# Changelog\n\n{heading}\n", encoding="utf-8")

        write_valid("1.0.0", dated_changelog=False)
        assert check_repository(root) == [], "valid repo should pass PR check"
        assert check_repository(root, expected_tag="v1.0.0"), "Unreleased changelog must fail tag check"

        write_valid("1.0.0", dated_changelog=True)
        assert check_repository(root, expected_tag="v1.0.0") == [], "dated changelog must pass tag check"
        assert check_repository(root, expected_tag="v1.0.1"), "mismatched tag must fail"

        (root / "README.md").write_text("sh install.sh v0.9.0\n", encoding="utf-8")
        errs = check_repository(root)
        assert any("README.md" in e and "0.9.0" in e for e in errs), f"stale README must fail: {errs}"

    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(
        description="Check release version consistency.",
        allow_abbrev=False,
    )
    parser.add_argument("--self-test", action="store_true", help="Run built-in self-tests")
    parser.add_argument("--tag", default=None, help="Enforce tag & dated CHANGELOG match (e.g. v1.0.0)")
    args = parser.parse_args(argv)

    if args.self_test:
        return run_self_test()

    failures = check_repository(REPO_ROOT, expected_tag=args.tag)
    if failures:
        for failure in failures:
            print(f"release-version-check: {failure}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
