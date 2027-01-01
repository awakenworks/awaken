#!/usr/bin/env python3
"""Fail when changed production Rust lines lack served-process API E2E coverage."""

from __future__ import annotations

import argparse
import collections
import json
import os
import pathlib
import re
import subprocess
import sys
import tomllib

import _crate_boundary_workspace


ROOT = pathlib.Path(__file__).resolve().parents[2]
HUNK = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@")
ANSI = re.compile(r"\x1b\[[0-9;]*m")
MOVED_ADDITION_PREFIXES = ("\x1b[1;36m+\x1b[m", "\x1b[36m+\x1b[m")


def run(*args: str) -> str:
    return subprocess.run(
        args,
        cwd=ROOT,
        check=True,
        encoding="utf-8",
        stdout=subprocess.PIPE,
    ).stdout


def diff_base(base: str) -> str:
    """Resolve the branch point while retaining uncommitted production edits."""

    return run("git", "merge-base", base, "HEAD").strip()


def test_only_lines(relative: str, *, root: pathlib.Path | None = None) -> set[int]:
    """Return source lines owned by Rust's compile-time test surface.

    Separate ``src/tests.rs`` modules are wholly test-only. Inline items reuse
    the crate-boundary authority for cfg evaluation, so exact/all(test, ...)
    items leave the denominator while any(test, feature=...) and every later
    production item remain. Adding tests therefore cannot change production
    coverage by construction or hide a later shipped line.
    """

    path = pathlib.PurePosixPath(relative)
    source = ((ROOT if root is None else root) / relative).read_text(encoding="utf-8")
    if path.name == "tests.rs" or "tests" in path.parts:
        return set(range(1, len(source.splitlines()) + 1))
    lines: set[int] = set()
    for start, end in _crate_boundary_workspace.test_only_rust_ranges(source):
        first = source.count("\n", 0, start) + 1
        last = source.count("\n", 0, max(start, end - 1)) + 1
        lines.update(range(first, last + 1))
    return lines


def added_and_moved_lines_from_diff(
    document: str,
) -> tuple[dict[str, set[int]], dict[str, set[int]]]:
    """Return every addition and Git's moved subset from one full-tree diff."""

    added: dict[str, set[int]] = collections.defaultdict(set)
    moved: dict[str, set[int]] = collections.defaultdict(set)
    relative: str | None = None
    new_line: int | None = None
    destination_header_seen = False
    for raw in document.splitlines():
        line = ANSI.sub("", raw)
        if line.startswith("diff --git "):
            relative = None
            new_line = None
            destination_header_seen = False
            continue
        if new_line is None and line.startswith("+++ "):
            relative = None
            new_line = None
            destination_header_seen = True
            if line == "+++ /dev/null":
                continue
            if not line.startswith("+++ b/"):
                raise ValueError(f"unexpected Git destination path: {line!r}")
            candidate = line.removeprefix("+++ b/").partition("\t")[0]
            path = pathlib.PurePosixPath(candidate)
            if not candidate or path.is_absolute() or ".." in path.parts:
                raise ValueError(f"unsafe Git destination path: {candidate!r}")
            relative = path.as_posix()
            continue
        match = HUNK.match(line)
        if match:
            if not destination_header_seen:
                raise ValueError("Git diff hunk has no destination path")
            new_line = int(match.group(1))
            continue
        if relative is None or new_line is None:
            continue
        if line.startswith("+"):
            added[relative].add(new_line)
            if raw.startswith(MOVED_ADDITION_PREFIXES):
                moved[relative].add(new_line)
            new_line += 1
        elif line.startswith("-"):
            continue
        elif not line.startswith("\\ No newline at end of file"):
            new_line += 1
    return dict(added), dict(moved)


def added_and_moved_lines(
    baseline: str,
) -> tuple[dict[str, set[int]], dict[str, set[int]]]:
    """Ask one Git diff for additions and conservative whole-block moves."""

    document = run(
        "git",
        "-c",
        "core.quotePath=false",
        "-c",
        "color.diff.new=green",
        "-c",
        "color.diff.newMoved=bold cyan",
        "-c",
        "color.diff.newMovedAlternative=bold cyan",
        "diff",
        "--find-renames=50%",
        "--no-relative",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--no-ext-diff",
        "--no-textconv",
        "--color=always",
        "--color-moved=blocks",
        "--color-moved-ws=allow-indentation-change",
        "--unified=0",
        baseline,
        "--",
        "crates",
    )
    return added_and_moved_lines_from_diff(document)


def changed_lines(
    base: str,
    ignore: re.Pattern[str] | None,
) -> tuple[dict[str, set[int]], int]:
    baseline = diff_base(base)
    added, moved = added_and_moved_lines(baseline)
    result: dict[str, set[int]] = {}
    moved_excluded = 0
    for relative, lines in sorted(added.items()):
        if not (
            relative.startswith("crates/")
            and "/src/" in relative
            and relative.endswith(".rs")
        ):
            continue
        if ignore is not None and ignore.search(relative):
            continue
        if lines:
            production = lines - test_only_lines(relative)
            moved_production = production & moved.get(relative, set())
            moved_excluded += len(moved_production)
            production -= moved_production
            if production:
                result[relative] = production
    return result, moved_excluded


def lcov_lines(
    ignore_filename_regex: str | None,
    lcov_paths: list[str],
) -> dict[str, dict[int, int]]:
    documents: list[str]
    if lcov_paths:
        documents = [(ROOT / path).read_text(encoding="utf-8") for path in lcov_paths]
    else:
        command = ["cargo", "llvm-cov", "report", "--lcov"]
        if ignore_filename_regex:
            command.extend(["--ignore-filename-regex", ignore_filename_regex])
        documents = [run(*command)]
    result: dict[str, dict[int, int]] = {}
    for lcov in documents:
        current: str | None = None
        for line in lcov.splitlines():
            if line.startswith("SF:"):
                source = pathlib.Path(line[3:])
                try:
                    current = source.resolve().relative_to(ROOT).as_posix()
                except ValueError:
                    current = None
            elif current is not None and line.startswith("DA:"):
                number, count, *_ = line[3:].split(",")
                bucket = result.setdefault(current, {})
                line_number = int(number)
                bucket[line_number] = max(bucket.get(line_number, 0), int(count))
    return result


def unreachable_lines(manifest: str | None) -> tuple[dict[str, set[int]], list[dict[str, object]]]:
    """Load audited lines that no served-process API can deterministically select.

    A waiver never turns a hit into an exclusion: callers apply it only to changed,
    executable lines whose counter is zero.  This keeps newly covered lines in the
    numerator and makes the manifest an explicit review queue rather than a way to
    shrink already-observed production behavior.
    """

    if manifest is None:
        return {}, []
    manifest_path = ROOT / manifest
    document = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
    if document.get("version") != 1:
        raise ValueError(f"{manifest}: expected version = 1")
    by_path: dict[str, set[int]] = collections.defaultdict(set)
    entries = document.get("waiver", [])
    if not isinstance(entries, list):
        raise ValueError(f"{manifest}: expected a [[waiver]] array")
    normalized: list[dict[str, object]] = []
    for index, entry in enumerate(entries, 1):
        if not isinstance(entry, dict):
            raise ValueError(f"{manifest}: waiver {index} is not a table")
        path = entry.get("path")
        ranges = entry.get("ranges")
        reason = entry.get("reason")
        evidence = entry.get("evidence")
        if not isinstance(path, str) or not path.startswith("crates/") or not path.endswith(".rs"):
            raise ValueError(f"{manifest}: waiver {index} has an invalid Rust path")
        source = ROOT / path
        if not source.is_file():
            raise ValueError(f"{manifest}: waiver {index} path does not exist: {path}")
        if not isinstance(reason, str) or len(reason.strip()) < 20:
            raise ValueError(f"{manifest}: waiver {index} needs a specific reason")
        if not isinstance(evidence, str) or len(evidence.strip()) < 10:
            raise ValueError(f"{manifest}: waiver {index} needs test/formal evidence")
        if not isinstance(ranges, list) or not ranges:
            raise ValueError(f"{manifest}: waiver {index} needs line ranges")
        line_count = len(source.read_text(encoding="utf-8").splitlines())
        selected: set[int] = set()
        for value in ranges:
            if not isinstance(value, str) or not re.fullmatch(r"\d+(?:-\d+)?", value):
                raise ValueError(f"{manifest}: invalid range {value!r} for {path}")
            start_text, _, end_text = value.partition("-")
            start = int(start_text)
            end = int(end_text or start_text)
            if start < 1 or end < start or end > line_count:
                raise ValueError(
                    f"{manifest}: range {value} exceeds {path} (1-{line_count})"
                )
            selected.update(range(start, end + 1))
        overlap = by_path[path] & selected
        if overlap:
            raise ValueError(
                f"{manifest}: overlapping waiver lines for {path}: {sorted(overlap)[:5]}"
            )
        by_path[path].update(selected)
        normalized.append(
            {"path": path, "lines": selected, "reason": reason, "evidence": evidence}
        )
    return dict(by_path), normalized


def coverage_exclusions(
    manifest: str = "scripts/ci/e2e_unreachable.toml",
    *,
    key: str = "ignore_filename_regex",
) -> str:
    """The coverage denominator has one audited TOML owner."""
    document = tomllib.loads((ROOT / manifest).read_text(encoding="utf-8"))
    pattern = document.get(key)
    if document.get("version") != 1 or not isinstance(pattern, str) or not pattern:
        raise ValueError(f"{manifest}: expected version 1 and {key}")
    re.compile(pattern)
    return pattern


def _map_paths_to_packages(paths: list[str] | set[str]) -> list[str]:
    """Map repository-relative Rust paths to their owning Cargo workspace packages."""
    if not paths:
        return []
    metadata = json.loads(
        run("cargo", "metadata", "--no-deps", "--locked", "--format-version", "1")
    )
    resolved_root = ROOT.resolve()
    owners: list[tuple[str, str]] = []
    for package in metadata.get("packages", []):
        manifest_dir = pathlib.Path(package["manifest_path"]).resolve().parent
        try:
            rel_dir = manifest_dir.relative_to(resolved_root).as_posix()
        except ValueError:
            continue
        owners.append((rel_dir, str(package["name"])))
    owners.sort(key=lambda item: len(item[0]), reverse=True)
    selected: set[str] = set()
    for relative in paths:
        for rel_dir, name in owners:
            if relative.startswith(rel_dir + "/"):
                selected.add(name)
                break
    return sorted(selected)


def changed_owner_packages(
    base: str,
    ignore: re.Pattern[str] | None,
) -> list[str]:
    """Map changed production Rust lines to their owning Cargo workspace packages."""
    changed, _ = changed_lines(base, ignore)
    return _map_paths_to_packages(set(changed))


def changed_test_packages(base: str) -> list[str]:
    """Map any changed Rust source/test files under crates/ to owning Cargo packages."""
    baseline = diff_base(base)
    names = run(
        "git",
        "-c",
        "core.quotePath=false",
        "diff",
        "--name-only",
        "--diff-filter=ACMRT",
        baseline,
        "--",
        "crates",
    ).splitlines()
    rust_paths = {
        path.strip()
        for path in names
        if path.strip().startswith("crates/") and path.strip().endswith(".rs")
    }
    return _map_paths_to_packages(rust_paths)


def emit_warning(title: str, message: str) -> None:
    """Print a soft threshold warning and surface it to GitHub Actions when present."""

    print(f"WARNING: {message}")
    if os.environ.get("GITHUB_ACTIONS") == "true":
        print(f"::warning title={title}::{message}")
    summary_path = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary_path:
        with pathlib.Path(summary_path).open("a", encoding="utf-8") as handle:
            handle.write(f"> [!WARNING]\n> **{title}**: {message}\n\n")


def main() -> None:
    parser = argparse.ArgumentParser(allow_abbrev=False)
    parser.add_argument("--print-ignore-filename-regex", action="store_true")
    parser.add_argument("--print-rust-ignore-filename-regex", action="store_true")
    parser.add_argument(
        "--list-changed-packages",
        action="store_true",
        help="print sorted Cargo package names owning changed production Rust lines and exit",
    )
    parser.add_argument(
        "--list-changed-test-packages",
        action="store_true",
        help="print sorted Cargo package names owning any changed Rust file (including tests) and exit",
    )
    parser.add_argument("--base", default="origin/main")
    parser.add_argument("--minimum", type=float, default=0.95)
    parser.add_argument(
        "--warn-below",
        type=float,
        default=None,
        help="emit a soft warning when coverage passes --minimum but is below this target",
    )
    parser.add_argument(
        "--ignore-filename-regex",
        help="apply the production reachability exclusions used by the coverage report",
    )
    parser.add_argument(
        "--lcov-path",
        action="append",
        default=[],
        help="merge a pre-exported homogeneous LCOV report; repeat for feature/binary groups",
    )
    parser.add_argument("--show-missing", type=int, default=80)
    parser.add_argument("--show-files", type=int, default=30)
    parser.add_argument(
        "--unreachable-manifest",
        help="audited changed lines that cannot be selected through a served API",
    )
    parser.add_argument(
        "--warn-unreachable-fraction",
        type=float,
        default=None,
        help="emit a soft warning if audited non-API lines exceed this share",
    )
    parser.add_argument(
        "--maximum-unreachable-fraction",
        type=float,
        default=0.15,
        help="fail if audited non-API lines exceed this share of changed executable lines",
    )
    parser.add_argument(
        "--min-changed-lines",
        type=int,
        default=0,
        help="only hard-fail on --minimum when at least this many executable lines changed; smaller diffs warn instead",
    )
    parser.add_argument(
        "--label",
        default="changed API E2E line coverage",
        help="human-readable authority name printed in the report and failures",
    )
    args = parser.parse_args()
    if args.print_ignore_filename_regex:
        print(coverage_exclusions())
        return
    if args.print_rust_ignore_filename_regex:
        print(coverage_exclusions(key="rust_ignore_filename_regex"))
        return
    try:
        ignore = (
            re.compile(args.ignore_filename_regex)
            if args.ignore_filename_regex is not None
            else None
        )
    except re.error as error:
        parser.error(f"invalid --ignore-filename-regex: {error}")
    if args.list_changed_packages:
        for package in changed_owner_packages(args.base, ignore):
            print(package)
        return
    if args.list_changed_test_packages:
        for package in changed_test_packages(args.base):
            print(package)
        return
    if args.min_changed_lines < 0:
        parser.error("--min-changed-lines must be non-negative")
    if not 0.0 < args.minimum < 1.0:
        parser.error("--minimum must be between zero and one")
    if args.warn_below is not None:
        if not 0.0 < args.warn_below < 1.0:
            parser.error("--warn-below must be between zero and one")
        if args.warn_below < args.minimum:
            parser.error("--warn-below must be greater than or equal to --minimum")
    if not 0.0 <= args.maximum_unreachable_fraction < 1.0:
        parser.error("--maximum-unreachable-fraction must be between zero and one")
    if args.warn_unreachable_fraction is not None:
        if not 0.0 <= args.warn_unreachable_fraction < 1.0:
            parser.error("--warn-unreachable-fraction must be between zero and one")
        if args.warn_unreachable_fraction > args.maximum_unreachable_fraction:
            parser.error(
                "--warn-unreachable-fraction must be less than or equal to "
                "--maximum-unreachable-fraction"
            )

    changed, moved_excluded = changed_lines(args.base, ignore)
    coverage = lcov_lines(args.ignore_filename_regex, args.lcov_path)
    try:
        unreachable, waiver_entries = unreachable_lines(args.unreachable_manifest)
    except (OSError, ValueError, tomllib.TOMLDecodeError) as error:
        parser.error(str(error))
    executable: list[tuple[str, int, int]] = []
    non_executable_changed = 0
    for relative, lines in changed.items():
        measured = coverage.get(relative, {})
        non_executable_changed += len(lines - measured.keys())
        executable.extend(
            (relative, number, measured[number])
            for number in sorted(lines & measured.keys())
        )
    if not executable:
        if not changed and any(
            count > 0 for counters in coverage.values() for count in counters.values()
        ):
            print(f"{args.label}: no changed production Rust lines to measure")
            return
        raise SystemExit(f"{args.label}: no changed executable Rust lines found")

    covered = [(path, line, count) for path, line, count in executable if count > 0]
    waived = [
        (path, line)
        for path, line, count in executable
        if count == 0 and line in unreachable.get(path, set())
    ]
    missing = [
        (path, line)
        for path, line, count in executable
        if count == 0 and line not in unreachable.get(path, set())
    ]
    reachable_total = len(covered) + len(missing)
    ratio = len(covered) / reachable_total
    threshold_summary = f"required > {args.minimum:.0%}"
    if args.warn_below is not None:
        threshold_summary += f", warn < {args.warn_below:.0%}"
    print(
        f"{args.label}: {len(covered)}/{reachable_total} = {ratio:.2%} "
        f"({threshold_summary}, base {args.base})"
    )
    print(
        "  changed source lines without an executable LCOV region: "
        f"{non_executable_changed}"
    )
    print(f"  mechanically moved production lines excluded: {moved_excluded}")
    warnings: list[tuple[str, str]] = []
    if waived:
        waived_fraction = len(waived) / len(executable)
        print(
            f"  audited non-API-reachable changed lines: {len(waived)} "
            f"({waived_fraction:.2%}; raw executable total: {len(executable)})"
        )
        if waived_fraction > args.maximum_unreachable_fraction:
            raise SystemExit(
                "audited non-API-reachable share exceeds its ceiling: "
                f"{waived_fraction:.2%} > {args.maximum_unreachable_fraction:.2%}"
            )
        if (
            args.warn_unreachable_fraction is not None
            and waived_fraction > args.warn_unreachable_fraction
        ):
            warnings.append(
                (
                    "Audited E2E waiver share approaching ceiling",
                    f"audited non-API-reachable share is {waived_fraction:.2%} "
                    f"({len(waived)}/{len(executable)}), above warning threshold "
                    f"{args.warn_unreachable_fraction:.0%} "
                    f"(hard ceiling {args.maximum_unreachable_fraction:.0%})",
                )
            )
    stale = []
    for entry in waiver_entries:
        path = str(entry["path"])
        # A waiver for an untouched file cannot affect this diff. Check its
        # currency when that file enters the changed-line denominator again.
        if path not in changed:
            continue
        selected = entry["lines"]
        assert isinstance(selected, set)
        if not any(candidate_path == path and line in selected for candidate_path, line in waived):
            stale.append(path)
    if stale:
        raise SystemExit(
            "unreachable waiver no longer matches an uncovered changed executable line: "
            + ", ".join(stale)
        )
    by_file: dict[str, list[int]] = collections.defaultdict(lambda: [0, 0])
    for path, line, count in executable:
        if count == 0 and line in unreachable.get(path, set()):
            continue
        by_file[path][1] += 1
        if count > 0:
            by_file[path][0] += 1
    ranked = sorted(
        by_file.items(),
        key=lambda item: (item[1][1] - item[1][0], item[1][1]),
        reverse=True,
    )
    for path, (file_covered, file_total) in ranked[: args.show_files]:
        print(
            f"  file {file_covered}/{file_total} = {file_covered / file_total:.2%} {path}"
        )
    for path, line in missing[: args.show_missing]:
        print(f"  uncovered {path}:{line}")
    if len(missing) > args.show_missing:
        print(f"  ... and {len(missing) - args.show_missing} more")
    if ratio <= args.minimum:
        if reachable_total < args.min_changed_lines:
            warnings.append(
                (
                    f"{args.label} below target (small diff)",
                    f"{args.label} is {ratio:.2%} ({len(covered)}/{reachable_total}), "
                    f"below {args.minimum:.0%} (advisory only: fewer than "
                    f"{args.min_changed_lines} changed executable lines); "
                    "add test coverage or review uncovered lines above",
                )
            )
        else:
            raise SystemExit(f"{args.label} is below the strict threshold")
    elif args.warn_below is not None and ratio < args.warn_below:
        warnings.append(
            (
                f"{args.label} below target",
                f"{args.label} is {ratio:.2%} ({len(covered)}/{reachable_total}), "
                f"above hard gate {args.minimum:.0%} but below warning target "
                f"{args.warn_below:.0%}; add test coverage or review uncovered lines above",
            )
        )
    for title, message in warnings:
        emit_warning(title, message)


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as error:
        print(f"changed line coverage command failed: {error}", file=sys.stderr)
        raise SystemExit(error.returncode) from error
