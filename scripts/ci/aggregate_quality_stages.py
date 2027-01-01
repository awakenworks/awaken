#!/usr/bin/env python3
"""Verify and aggregate disjoint quality stage receipts into one canonical gate record.

Each staged CI job executes a disjoint subset of ``scripts/ci/check-all.sh``
groups (or a disjoint ``kani`` / ``tla`` scope of ``formal``) and writes a
SHA-bound receipt. This tool refuses any incomplete, duplicated,
mismatched-SHA, or failed stage set before merging ``check-all.tsv``,
synthesizing canonical ``formal-run.json`` from complete scoped formal receipts,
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

import formal_run_evidence

ROOT = Path(__file__).resolve().parents[2]
ALLOWED_FORMAL_SCOPES = frozenset(formal_run_evidence.PARTIAL_FORMAL_SCOPES)
VALID_FORMAL_SCOPE_PARTITIONS = formal_run_evidence.VALID_FORMAL_SCOPE_PARTITIONS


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
    formal_scope_evidence_paths: list[Path] | None = None,
    root: Path = ROOT,
    verify_formal_repository: bool = True,
) -> dict:
    if not expected_commit or not expected_commit.strip():
        raise ValueError("expected_commit must be non-empty")
    if not receipt_paths:
        raise ValueError("at least one stage receipt is required")

    seen_groups: dict[str, Path] = {}
    seen_formal_scopes: dict[str, Path] = {}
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
        formal_scope = receipt.get("formal_scope")
        if formal_scope is not None:
            if not isinstance(formal_scope, str) or formal_scope not in ALLOWED_FORMAL_SCOPES:
                raise ValueError(f"invalid formal_scope {formal_scope!r} in {receipt_path}")
            if stage_groups != ["formal"]:
                raise ValueError(
                    f"scoped formal receipt {receipt_path} must own only ['formal'], got {stage_groups!r}"
                )
            if "formal" not in expected_groups:
                raise ValueError(f"unknown group 'formal' in {receipt_path}")
            if "formal" in seen_groups:
                raise ValueError(
                    f"duplicate group 'formal' across {seen_groups['formal']} and {receipt_path}"
                )
            if formal_scope in seen_formal_scopes:
                raise ValueError(
                    f"duplicate formal scope {formal_scope!r} across "
                    f"{seen_formal_scopes[formal_scope]} and {receipt_path}"
                )
            seen_formal_scopes[formal_scope] = receipt_path
        else:
            for group in stage_groups:
                if not isinstance(group, str) or group not in expected_groups:
                    raise ValueError(f"unknown group {group!r} in {receipt_path}")
                if group == "formal" and seen_formal_scopes:
                    raise ValueError(
                        f"duplicate group 'formal' across scoped receipt and {receipt_path}"
                    )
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

    if seen_formal_scopes:
        seen_scope_set = frozenset(seen_formal_scopes)
        if seen_scope_set not in VALID_FORMAL_SCOPE_PARTITIONS:
            if "tla" in seen_scope_set and ({"tla-1", "tla-2"} & seen_scope_set):
                raise ValueError(
                    f"conflicting formal scopes: cannot mix unsharded 'tla' with sharded TLA+ scopes "
                    f"({', '.join(sorted(seen_scope_set))})"
                )
            if "kani" in seen_scope_set and ({"kani-1", "kani-2"} & seen_scope_set):
                raise ValueError(
                    f"conflicting formal scopes: cannot mix unsharded 'kani' with sharded Kani scopes "
                    f"({', '.join(sorted(seen_scope_set))})"
                )
            kani_target = (
                frozenset({"kani-1", "kani-2"})
                if ({"kani-1", "kani-2"} & seen_scope_set)
                else frozenset({"kani"})
            )
            tla_target = (
                frozenset({"tla-1", "tla-2"})
                if ({"tla-1", "tla-2"} & seen_scope_set)
                else frozenset({"tla"})
            )
            missing_scopes = sorted((kani_target | tla_target) - seen_scope_set)
            raise ValueError(f"incomplete formal scopes: missing {', '.join(missing_scopes)}")
        seen_groups["formal"] = seen_formal_scopes.get("kani") or seen_formal_scopes["kani-1"]

    missing = [group for group in expected_groups if group not in seen_groups]
    if missing:
        raise ValueError(f"missing canonical quality groups: {', '.join(missing)}")

    scope_paths = list(formal_scope_evidence_paths or [])
    if scope_paths:
        if not seen_formal_scopes:
            raise ValueError("scoped formal evidence supplied without scoped formal stage receipts")
        if formal_evidence_path is None:
            raise ValueError("--formal-evidence output path is required when merging scoped formal evidence")
        scoped_records: list[dict] = []
        for path in scope_paths:
            if not path.is_file():
                raise ValueError(f"missing formal scope evidence: {path}")
            scoped_records.append(json.loads(path.read_text(encoding="utf-8")))
        merged_formal = formal_run_evidence.merge_scoped_records(
            scoped_records,
            root if verify_formal_repository else None,
            expected_commit=expected_commit,
        )
        formal_run_evidence.write_record(formal_evidence_path, merged_formal)
    elif formal_evidence_path is not None:
        if seen_formal_scopes:
            raise ValueError("scoped formal stages require --formal-scope-evidence for both kani and tla")
        if not formal_evidence_path.is_file():
            raise ValueError(f"missing formal run evidence: {formal_evidence_path}")
        formal_data = json.loads(formal_evidence_path.read_text(encoding="utf-8"))
        if formal_data.get("scope", "all") != "all":
            raise ValueError(
                f"partial formal scope evidence {formal_data.get('scope')!r} cannot stand in for full formal-run.json"
            )
        source_field = formal_data.get("source")
        source_commit = source_field.get("commit") if isinstance(source_field, dict) else None
        formal_commit = (
            source_commit
            or formal_data.get("commit")
            or formal_data.get("revision")
            or formal_data.get("head")
        )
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
    S7 split formal (kani + tla) receipts + scoped evidence -> merges TSV & synthesizes canonical formal-run.json
    S8 incomplete split formal (kani without tla) -> raises ValueError
    S9 duplicate formal scope (kani + kani) or mixed full+scoped formal -> raises ValueError
    S10 split formal without scoped evidence -> raises ValueError
    """
    expected_groups = ["static", "rust", "formal", "e2e"]
    commit = "a" * 40
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        timings = root / "target/test-timings"
        timings.mkdir(parents=True)

        def write_stage(
            name: str,
            groups: list[str],
            *,
            rev: str = commit,
            status: str = "passed",
            row_status: str = "passed",
            exit_code: str = "0",
            formal_scope: str | None = None,
            check_suffix: str | None = None,
        ) -> Path:
            tsv = timings / f"check-all-{name}.tsv"
            lines = ["group\tcheck\tstatus\tduration_seconds\texit_code\tfailure_kind"]
            for g in groups:
                label = f"{g}-{check_suffix}" if check_suffix else f"{g}-check"
                lines.append(f"{g}\t{label}\t{row_status}\t1.5\t{exit_code}\tnone")
            tsv.write_text("\n".join(lines) + "\n", encoding="utf-8")
            receipt_data: dict[str, object] = {
                "schema_version": 1,
                "revision": rev,
                "groups": groups,
                "status": status,
                "timing_file": str(tsv.relative_to(root)),
            }
            if formal_scope is not None:
                receipt_data["formal_scope"] = formal_scope
            receipt = timings / f"stage-{name}.receipt.json"
            receipt.write_text(json.dumps(receipt_data) + "\n", encoding="utf-8")
            return receipt

        def write_scoped_formal(scope: str, *, rev: str = commit) -> Path:
            path = timings / f"formal-run-{scope}.json"
            record = {
                "schema_version": formal_run_evidence.RUN_SCHEMA_VERSION,
                "run_id": f"run-{scope}",
                "status": "passed",
                "strict": True,
                "scope": scope,
                "started_at_unix": 100 if scope == "kani" else 110,
                "finished_at_unix": 140 if scope == "kani" else 150,
                "selection": dict(formal_run_evidence.FULL_SELECTION),
                "source": {"commit": rev, "tree": "t" * 40, "clean": True},
                "proof_toolchain": {"rust_toolchain": "1.96.0"},
                "runner": {"path": "scripts/ci/check_formal.sh", "digest": "sha256:abc"},
                "plan_digest": "sha256:plan",
            }
            path.write_text(json.dumps(record) + "\n", encoding="utf-8")
            return path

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

        # S7: split formal (kani + tla) with both scoped evidence files
        r_kani = write_stage("formal-kani", ["formal"], formal_scope="kani", check_suffix="kani")
        r_tla = write_stage("formal-tla", ["formal"], formal_scope="tla", check_suffix="tla")
        ev_kani = write_scoped_formal("kani")
        ev_tla = write_scoped_formal("tla")
        merged_formal = timings / "formal-run-merged.json"
        summary = validate_and_merge(
            [r1, r_kani, r_tla, r3],
            commit,
            expected_groups,
            merged,
            merged_formal,
            formal_scope_evidence_paths=[ev_kani, ev_tla],
            root=root,
            verify_formal_repository=False,
        )
        assert summary["checks"] == 5, summary
        merged_doc = json.loads(merged_formal.read_text(encoding="utf-8"))
        assert merged_doc["status"] == "passed"
        assert "scope" not in merged_doc
        assert merged_doc["constituent_runs"] == {"kani": "run-kani", "tla": "run-tla"}

        # S8: incomplete split formal (missing tla)
        try:
            validate_and_merge(
                [r1, r_kani, r3], commit, expected_groups, merged, merged_formal,
                formal_scope_evidence_paths=[ev_kani, ev_tla], root=root, verify_formal_repository=False,
            )
            raise AssertionError("S8 should fail on incomplete formal scopes")
        except ValueError as err:
            assert "incomplete formal scopes: missing tla" in str(err)

        # S9: duplicate formal scope or mixed unscoped + scoped formal
        r_kani2 = write_stage("formal-kani-dup", ["formal"], formal_scope="kani", check_suffix="kani2")
        try:
            validate_and_merge(
                [r1, r_kani, r_kani2, r3], commit, expected_groups, merged, merged_formal,
                formal_scope_evidence_paths=[ev_kani, ev_tla], root=root, verify_formal_repository=False,
            )
            raise AssertionError("S9a should fail on duplicate formal scope")
        except ValueError as err:
            assert "duplicate formal scope 'kani'" in str(err)

        try:
            validate_and_merge(
                [r1, r2, r_kani, r3], commit, expected_groups, merged, merged_formal,
                formal_scope_evidence_paths=[ev_kani, ev_tla], root=root, verify_formal_repository=False,
            )
            raise AssertionError("S9b should fail on mixed unscoped and scoped formal")
        except ValueError as err:
            assert "duplicate group 'formal'" in str(err)

        # S10: split formal without scoped evidence
        try:
            validate_and_merge([r1, r_kani, r_tla, r3], commit, expected_groups, merged, formal_ev, root=root)
            raise AssertionError("S10 should fail when split formal omits --formal-scope-evidence")
        except ValueError as err:
            assert "--formal-scope-evidence" in str(err)

        # S11: sharded 3-way split formal (kani + tla-1 + tla-2) passes and merges cleanly
        r_tla1 = write_stage("formal-tla-1", ["formal"], formal_scope="tla-1", check_suffix="tla-1")
        r_tla2 = write_stage("formal-tla-2", ["formal"], formal_scope="tla-2", check_suffix="tla-2")
        ev_tla1 = write_scoped_formal("tla-1")
        ev_tla2 = write_scoped_formal("tla-2")
        merged_formal_3 = timings / "formal-run-merged-3.json"
        summary = validate_and_merge(
            [r1, r_kani, r_tla1, r_tla2, r3],
            commit,
            expected_groups,
            merged,
            merged_formal_3,
            formal_scope_evidence_paths=[ev_kani, ev_tla1, ev_tla2],
            root=root,
            verify_formal_repository=False,
        )
        assert summary["checks"] == 6, summary
        merged_doc_3 = json.loads(merged_formal_3.read_text(encoding="utf-8"))
        assert merged_doc_3["status"] == "passed"
        assert merged_doc_3["constituent_runs"] == {
            "kani": "run-kani",
            "tla-1": "run-tla-1",
            "tla-2": "run-tla-2",
        }

        # S12: incomplete sharded formal (missing tla-2) or mixed tla + tla-1 fails
        try:
            validate_and_merge(
                [r1, r_kani, r_tla1, r3], commit, expected_groups, merged, merged_formal_3,
                formal_scope_evidence_paths=[ev_kani, ev_tla1], root=root, verify_formal_repository=False,
            )
            raise AssertionError("S12a should fail on missing tla-2")
        except ValueError as err:
            assert "incomplete formal scopes: missing tla-2" in str(err)

        try:
            validate_and_merge(
                [r1, r_kani, r_tla, r_tla1, r3], commit, expected_groups, merged, merged_formal_3,
                formal_scope_evidence_paths=[ev_kani, ev_tla, ev_tla1], root=root, verify_formal_repository=False,
            )
            raise AssertionError("S12b should fail on mixed tla and tla-1")
        except ValueError as err:
            assert "conflicting formal scopes" in str(err)

        # S13: 4-way sharded formal (kani-1 + kani-2 + tla-1 + tla-2) passes and merges cleanly
        r_kani1 = write_stage("formal-kani-1", ["formal"], formal_scope="kani-1", check_suffix="kani-1")
        r_kani2 = write_stage("formal-kani-2", ["formal"], formal_scope="kani-2", check_suffix="kani-2")
        ev_kani1 = write_scoped_formal("kani-1")
        ev_kani2 = write_scoped_formal("kani-2")
        merged_formal_4 = timings / "formal-run-merged-4.json"
        summary = validate_and_merge(
            [r1, r_kani1, r_kani2, r_tla1, r_tla2, r3],
            commit,
            expected_groups,
            merged,
            merged_formal_4,
            formal_scope_evidence_paths=[ev_kani1, ev_kani2, ev_tla1, ev_tla2],
            root=root,
            verify_formal_repository=False,
        )
        assert summary["checks"] == 7, summary
        merged_doc_4 = json.loads(merged_formal_4.read_text(encoding="utf-8"))
        assert merged_doc_4["status"] == "passed"
        assert merged_doc_4["constituent_runs"] == {
            "kani-1": "run-kani-1",
            "kani-2": "run-kani-2",
            "tla-1": "run-tla-1",
            "tla-2": "run-tla-2",
        }

        # S14: missing kani-2 or mixed kani + kani-1 fails closed
        try:
            validate_and_merge(
                [r1, r_kani1, r_tla1, r_tla2, r3], commit, expected_groups, merged, merged_formal_4,
                formal_scope_evidence_paths=[ev_kani1, ev_tla1, ev_tla2], root=root, verify_formal_repository=False,
            )
            raise AssertionError("S14a should fail on missing kani-2")
        except ValueError as err:
            assert "incomplete formal scopes: missing kani-2" in str(err)

        try:
            validate_and_merge(
                [r1, r_kani, r_kani1, r_tla1, r_tla2, r3], commit, expected_groups, merged, merged_formal_4,
                formal_scope_evidence_paths=[ev_kani, ev_kani1, ev_tla1, ev_tla2], root=root, verify_formal_repository=False,
            )
            raise AssertionError("S14b should fail on mixed kani and kani-1")
        except ValueError as err:
            assert "conflicting formal scopes" in str(err)

    print("aggregate_quality_stages self-test passed")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--receipt", action="append", default=[], type=Path)
    parser.add_argument("--expected-commit", default="")
    parser.add_argument("--merged-timings", type=Path, default=Path("target/test-timings/check-all.tsv"))
    parser.add_argument("--formal-evidence", type=Path, default=None)
    parser.add_argument("--formal-scope-evidence", action="append", default=[], type=Path)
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
        formal_scope_evidence_paths=args.formal_scope_evidence or None,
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
