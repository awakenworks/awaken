#!/usr/bin/env python3
"""Verify and aggregate disjoint quality stage receipts into one canonical gate record.

Each staged CI job executes a disjoint subset of ``scripts/ci/check-all.sh``
groups and writes a SHA-bound receipt. This tool refuses any incomplete,
duplicated, mismatched-SHA, or failed stage set before merging ``check-all.tsv``
and recording ``scripts/ci/gate_record.json``.
"""

from __future__ import annotations

import argparse
import csv
import json
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def canonical_groups(root: Path = ROOT) -> list[str]:
    result = subprocess.run(
        ["bash", str(root / "scripts/ci/check-all.sh"), "--list-groups"],
        cwd=root,
        text=True,
        capture_output=True,
        check=True,
    )
    groups = [line.strip() for line in result.stdout.splitlines() if line.strip()]
    if not groups or len(set(groups)) != len(groups):
        raise ValueError("canonical group list is empty or contains duplicates")
    return groups


def load_receipt(path: Path) -> dict:
    if not path.is_file():
        raise ValueError(f"missing stage receipt: {path}")
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict) or data.get("schema_version") != 1:
        raise ValueError(f"invalid stage receipt schema: {path}")
    return data


def validate_and_merge(
    receipt_paths: list[Path],
    expected_commit: str,
    expected_groups: list[str],
    merged_timings_path: Path,
    formal_evidence_path: Path | None = None,
    root: Path = ROOT,
) -> dict:
    if not expected_commit or not expected_commit.strip():
        raise ValueError("expected_commit must be non-empty")
    if not receipt_paths:
        raise ValueError("at least one stage receipt is required")

    seen_groups: dict[str, Path] = {}
    merged_rows: list[dict[str, str]] = []
    seen_checks: set[tuple[str, str]] = set()
    fieldnames = ["group", "check", "status", "duration_seconds", "exit_code", "failure_kind"]

    for receipt_path in receipt_paths:
        receipt = load_receipt(receipt_path)
        if receipt.get("status") != "passed":
            raise ValueError(f"stage receipt did not pass: {receipt_path} ({receipt.get('status')!r})")
        if receipt.get("revision") != expected_commit:
            raise ValueError(
                f"stage receipt SHA mismatch in {receipt_path}: "
                f"expected {expected_commit}, got {receipt.get('revision')!r}"
            )
        stage_groups = receipt.get("groups")
        if not isinstance(stage_groups, list) or not stage_groups:
            raise ValueError(f"stage receipt has no groups: {receipt_path}")
        for group in stage_groups:
            if not isinstance(group, str) or group not in expected_groups:
                raise ValueError(f"unknown group {group!r} in {receipt_path}")
            if group in seen_groups:
                raise ValueError(
                    f"duplicate group {group!r} across {seen_groups[group]} and {receipt_path}"
                )
            seen_groups[group] = receipt_path

        timing_raw = receipt.get("timing_file")
        if not isinstance(timing_raw, str) or not timing_raw:
            raise ValueError(f"stage receipt missing timing_file: {receipt_path}")
        timing_path = Path(timing_raw)
        if not timing_path.is_absolute():
            timing_path = root / timing_path
        if not timing_path.is_file():
            raise ValueError(f"stage timing file missing: {timing_path}")
        with timing_path.open(encoding="utf-8-sig", newline="") as handle:
            reader = csv.DictReader(handle, delimiter="\t")
            rows = list(reader)
        if not rows:
            raise ValueError(f"stage timing file is empty: {timing_path}")
        for row in rows:
            group = row.get("group", "")
            check = row.get("check", "")
            if group not in stage_groups:
                raise ValueError(f"timing row group {group!r} not owned by {receipt_path}")
            if row.get("status") != "passed" or str(row.get("exit_code")) != "0":
                raise ValueError(f"stage timing row failed: {group}/{check} in {timing_path}")
            key = (group, check)
            if key in seen_checks:
                raise ValueError(f"duplicate timing check {key!r} in {timing_path}")
            seen_checks.add(key)
            merged_rows.append({name: row.get(name, "") for name in fieldnames})

    missing = [group for group in expected_groups if group not in seen_groups]
    if missing:
        raise ValueError(f"missing canonical quality groups: {', '.join(missing)}")

    if formal_evidence_path is not None:
        if not formal_evidence_path.is_file():
            raise ValueError(f"missing formal run evidence: {formal_evidence_path}")
        formal_data = json.loads(formal_evidence_path.read_text(encoding="utf-8"))
        formal_commit = formal_data.get("commit") or formal_data.get("revision") or formal_data.get("head")
        if formal_commit and formal_commit != expected_commit:
            raise ValueError(
                f"formal evidence commit mismatch: expected {expected_commit}, got {formal_commit!r}"
            )

    merged_timings_path.parent.mkdir(parents=True, exist_ok=True)
    with merged_timings_path.open("w", encoding="utf-8", newline="") as handle:
        writer = csv.DictWriter(handle, fieldnames=fieldnames, delimiter="\t", lineterminator="\n")
        writer.writeheader()
        writer.writerows(merged_rows)

    return {
        "schema_version": 1,
        "revision": expected_commit,
        "groups": list(expected_groups),
        "checks": len(merged_rows),
        "merged_timings": str(merged_timings_path),
    }


def self_test() -> None:
    """Decision table:
    S1 complete disjoint receipts matching commit & formal evidence -> merges TSV & passes
    S2 missing group -> raises ValueError
    S3 duplicate group across stages -> raises ValueError
    S4 mismatched revision -> raises ValueError
    S5 failed status or failed TSV row -> raises ValueError
    S6 missing formal evidence -> raises ValueError
    """
    expected_groups = ["static", "rust", "formal", "e2e"]
    commit = "a" * 40
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        timings = root / "target/test-timings"
        timings.mkdir(parents=True)

        def write_stage(name: str, groups: list[str], *, rev: str = commit, status: str = "passed", row_status: str = "passed", exit_code: str = "0") -> Path:
            tsv = timings / f"check-all-{name}.tsv"
            lines = ["group\tcheck\tstatus\tduration_seconds\texit_code\tfailure_kind"]
            for g in groups:
                lines.append(f"{g}\t{g}-check\t{row_status}\t1.5\t{exit_code}\tnone")
            tsv.write_text("\n".join(lines) + "\n", encoding="utf-8")
            receipt = timings / f"stage-{name}.receipt.json"
            receipt.write_text(
                json.dumps(
                    {
                        "schema_version": 1,
                        "revision": rev,
                        "groups": groups,
                        "status": status,
                        "timing_file": str(tsv.relative_to(root)),
                    }
                )
                + "\n",
                encoding="utf-8",
            )
            return receipt

        r1 = write_stage("core", ["static", "rust"])
        r2 = write_stage("formal", ["formal"])
        r3 = write_stage("e2e", ["e2e"])
        formal_ev = timings / "formal-run.json"
        formal_ev.write_text(json.dumps({"commit": commit, "status": "passed"}) + "\n", encoding="utf-8")
        merged = timings / "check-all.tsv"

        # S1: complete valid set
        summary = validate_and_merge([r1, r2, r3], commit, expected_groups, merged, formal_ev, root=root)
        assert summary["checks"] == 4, summary
        assert len(merged.read_text(encoding="utf-8").splitlines()) == 5

        # S2: missing group
        try:
            validate_and_merge([r1, r2], commit, expected_groups, merged, formal_ev, root=root)
            raise AssertionError("S2 should fail on missing group")
        except ValueError as err:
            assert "missing canonical quality groups: e2e" in str(err)

        # S3: duplicate group
        r_dup = write_stage("dup", ["formal", "e2e"])
        try:
            validate_and_merge([r1, r2, r_dup], commit, expected_groups, merged, formal_ev, root=root)
            raise AssertionError("S3 should fail on duplicate group")
        except ValueError as err:
            assert "duplicate group 'formal'" in str(err)

        # S4: mismatched SHA
        r_sha = write_stage("badsha", ["e2e"], rev="b" * 40)
        try:
            validate_and_merge([r1, r2, r_sha], commit, expected_groups, merged, formal_ev, root=root)
            raise AssertionError("S4 should fail on mismatched SHA")
        except ValueError as err:
            assert "SHA mismatch" in str(err)

        # S5: failed status / failed TSV row
        r_fail = write_stage("fail", ["e2e"], status="failed")
        try:
            validate_and_merge([r1, r2, r_fail], commit, expected_groups, merged, formal_ev, root=root)
            raise AssertionError("S5a should fail on failed receipt")
        except ValueError as err:
            assert "did not pass" in str(err)

        r_badrow = write_stage("badrow", ["e2e"], row_status="failed", exit_code="1")
        try:
            validate_and_merge([r1, r2, r_badrow], commit, expected_groups, merged, formal_ev, root=root)
            raise AssertionError("S5b should fail on failed TSV row")
        except ValueError as err:
            assert "timing row failed" in str(err)

        # S6: missing formal evidence
        try:
            validate_and_merge([r1, r2, r3], commit, expected_groups, merged, timings / "absent.json", root=root)
            raise AssertionError("S6 should fail on missing formal evidence")
        except ValueError as err:
            assert "missing formal run evidence" in str(err)

    print("aggregate_quality_stages self-test passed")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--receipt", action="append", default=[], type=Path)
    parser.add_argument("--expected-commit", default="")
    parser.add_argument("--merged-timings", type=Path, default=Path("target/test-timings/check-all.tsv"))
    parser.add_argument("--formal-evidence", type=Path, default=None)
    parser.add_argument("--record-freshness", action="store_true")
    args = parser.parse_args(argv)

    if args.self_test:
        self_test()
        return 0

    groups = canonical_groups(ROOT)
    summary = validate_and_merge(
        receipt_paths=args.receipt,
        expected_commit=args.expected_commit,
        expected_groups=groups,
        merged_timings_path=args.merged_timings,
        formal_evidence_path=args.formal_evidence,
        root=ROOT,
    )
    print(
        f"quality stages verified: {len(summary['groups'])}/{len(summary['groups'])} groups, "
        f"{summary['checks']} checks merged into {summary['merged_timings']}"
    )
    if args.record_freshness:
        subprocess.run(
            [
                sys.executable,
                str(ROOT / "scripts/ci/check_gate_freshness.py"),
                "--record",
                "--gates",
                " ".join(groups),
                "--expected-commit",
                args.expected_commit,
            ],
            cwd=ROOT,
            check=True,
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
