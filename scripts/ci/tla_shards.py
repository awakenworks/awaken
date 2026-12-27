#!/usr/bin/env python3
"""Deterministic LPT (Longest Processing Time first) sharding for TLC models.

Partitions an ordered list of queued TLC model commands across ``total`` shards
using measured wall-clock weights (``formal/tla/tlc_weights.json``). Shard 1
starts pre-loaded with ``shard_1_fixed_overhead_seconds`` to account for the
non-TLC formal checks owned by ``tla-1`` (Rust formal witnesses, TLAPS proofs,
mutation checks, and trace refinement) so all shards finish close together.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_WEIGHTS_PATH = ROOT / "formal/tla/tlc_weights.json"
CFG_RE = re.compile(r"formal/tla/[A-Za-z0-9_.-]+\.cfg")


@dataclass(frozen=True)
class WeightsConfig:
    shard_1_fixed_overhead_seconds: float
    default_heavy_seconds: float
    default_light_seconds: float
    models: dict[str, float]


def load_weights(path: Path) -> WeightsConfig:
    if not path.is_file():
        return WeightsConfig(
            shard_1_fixed_overhead_seconds=1100.0,
            default_heavy_seconds=180.0,
            default_light_seconds=10.0,
            models={},
        )
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict) or data.get("schema_version") != 1:
        raise ValueError(f"invalid TLC weights schema in {path}")
    raw_models = data.get("models", {})
    if not isinstance(raw_models, dict):
        raise ValueError(f"invalid models mapping in {path}")
    models: dict[str, float] = {}
    for cfg, secs in raw_models.items():
        if not isinstance(cfg, str) or not isinstance(secs, (int, float)) or secs < 0:
            raise ValueError(f"invalid weight entry {cfg!r}: {secs!r} in {path}")
        models[cfg] = float(secs)
    return WeightsConfig(
        shard_1_fixed_overhead_seconds=float(data.get("shard_1_fixed_overhead_seconds", 1100.0)),
        default_heavy_seconds=float(data.get("default_heavy_seconds", 180.0)),
        default_light_seconds=float(data.get("default_light_seconds", 10.0)),
        models=models,
    )


def extract_cfg(command: str) -> str:
    match = CFG_RE.search(command)
    return match.group(0) if match else command.strip()


def model_weight(command: str, weights: WeightsConfig) -> float:
    cfg = extract_cfg(command)
    if cfg in weights.models:
        return weights.models[cfg]
    if " -workers " in command or command.startswith("run_with_deadline "):
        return weights.default_heavy_seconds
    return weights.default_light_seconds


def assign_shards(
    commands: list[str],
    shard_total: int,
    weights: WeightsConfig,
) -> list[list[int]]:
    """Assign every command index to exactly one shard in ``0..shard_total``."""
    if shard_total < 1:
        raise ValueError(f"shard_total must be >= 1, got {shard_total}")
    if shard_total == 1:
        return [list(range(len(commands)))]

    loads: list[float] = [weights.shard_1_fixed_overhead_seconds] + [0.0] * (shard_total - 1)
    buckets: list[list[int]] = [[] for _ in range(shard_total)]

    ranked = sorted(
        range(len(commands)),
        key=lambda idx: (-model_weight(commands[idx], weights), extract_cfg(commands[idx]), idx),
    )
    for idx in ranked:
        w = model_weight(commands[idx], weights)
        target = min(range(shard_total), key=lambda s: (loads[s], s))
        buckets[target].append(idx)
        loads[target] += w

    for bucket in buckets:
        bucket.sort()
    return buckets


def select_shard(
    commands: list[str],
    shard_index: int,
    shard_total: int,
    weights: WeightsConfig,
) -> list[int]:
    """Return sorted 0-based indices owned by 1-based ``shard_index``."""
    if shard_index < 1 or shard_index > shard_total:
        raise ValueError(
            f"shard_index must be in 1..={shard_total}, got {shard_index}/{shard_total}"
        )
    return assign_shards(commands, shard_total, weights)[shard_index - 1]


def write_timing_report(
    tsv_path: Path,
    out_path: Path,
    scope: str,
    shard_index: int,
    shard_total: int,
) -> dict:
    models: dict[str, int] = {}
    if tsv_path.is_file():
        for line in tsv_path.read_text(encoding="utf-8").splitlines():
            parts = line.split("\t")
            if len(parts) == 3 and parts[2] == "0" and parts[0]:
                models[parts[0]] = max(1, int(parts[1]))
    ordered = dict(sorted(models.items(), key=lambda kv: (-kv[1], kv[0])))
    payload = {
        "schema_version": 1,
        "scope": scope,
        "shard": f"{shard_index}/{shard_total}",
        "models": ordered,
    }
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    return payload


def merge_timing_reports(weights_path: Path, timing_paths: list[Path]) -> dict:
    existing = (
        json.loads(weights_path.read_text(encoding="utf-8"))
        if weights_path.is_file()
        else {
            "schema_version": 1,
            "description": "Measured TLC model wall-clock weights (seconds) for LPT bin-packing across TLA+ CI shards.",
            "shard_1_fixed_overhead_seconds": 1100,
            "default_heavy_seconds": 180,
            "default_light_seconds": 10,
            "models": {},
        }
    )
    models: dict[str, int] = dict(existing.get("models", {}))
    for path in timing_paths:
        report = json.loads(path.read_text(encoding="utf-8"))
        raw = report.get("models", report) if isinstance(report, dict) else {}
        if not isinstance(raw, dict):
            raise ValueError(f"invalid timing report format: {path}")
        for cfg, secs in raw.items():
            if not isinstance(cfg, str) or not isinstance(secs, (int, float)) or secs < 0:
                raise ValueError(f"invalid timing entry {cfg!r}: {secs!r} in {path}")
            models[cfg] = max(1, int(round(secs)))
    ordered = dict(sorted(models.items(), key=lambda kv: (-kv[1], kv[0])))
    existing["models"] = ordered
    weights_path.parent.mkdir(parents=True, exist_ok=True)
    weights_path.write_text(json.dumps(existing, indent=2) + "\n", encoding="utf-8")
    return existing


def self_test() -> None:
    """Verify LPT partition completeness, disjointness, balance, and determinism."""
    weights = WeightsConfig(
        shard_1_fixed_overhead_seconds=1100.0,
        default_heavy_seconds=180.0,
        default_light_seconds=10.0,
        models={
            "formal/tla/SessionRunProtocol.cfg": 1459.0,
            "formal/tla/ManagedCredentialRollout.cfg": 640.0,
            "formal/tla/SessionRealizationMutex.cfg": 300.0,
            "formal/tla/RuntimeImplementation.cfg": 141.0,
            "formal/tla/SessionDeletion.cfg": 122.0,
        },
    )
    commands = [
        "java -jar tla2tools.jar -workers 8 -config formal/tla/SessionRunProtocol.cfg formal/tla/SessionRunProtocol.tla",
        "java -jar tla2tools.jar -workers 8 -config formal/tla/ManagedCredentialRollout.cfg formal/tla/ManagedCredentialRollout.tla",
        "java -jar tla2tools.jar -workers 8 -config formal/tla/SessionRealizationMutex.cfg formal/tla/SessionRealizationMutex.tla",
        "java -jar tla2tools.jar -config formal/tla/RuntimeImplementation.cfg formal/tla/RuntimeImplementation.tla",
        "java -jar tla2tools.jar -config formal/tla/SessionDeletion.cfg formal/tla/SessionDeletion.tla",
        "java -jar tla2tools.jar -workers 8 -config formal/tla/UnknownHeavy.cfg formal/tla/UnknownHeavy.tla",
        "java -jar tla2tools.jar -config formal/tla/UnknownLightA.cfg formal/tla/UnknownLightA.tla",
        "java -jar tla2tools.jar -config formal/tla/UnknownLightB.cfg formal/tla/UnknownLightB.tla",
    ]
    # 1. Exact disjoint & complete partition across 2 and 3 shards.
    for total in (1, 2, 3):
        buckets = [select_shard(commands, i, total, weights) for i in range(1, total + 1)]
        flat = [idx for bucket in buckets for idx in bucket]
        assert sorted(flat) == list(range(len(commands))), f"incomplete/duplicate partition for N={total}: {buckets}"
        for bucket in buckets:
            assert bucket == sorted(bucket), "indices within a shard must preserve authored order"

    # 2. Shard 1 fixed overhead (1100s) forces heaviest model (SessionRunProtocol, 1459s) onto Shard 2.
    s1 = select_shard(commands, 1, 2, weights)
    s2 = select_shard(commands, 2, 2, weights)
    assert 0 in s2 and 0 not in s1, f"SessionRunProtocol must land on Shard 2 to offset Shard 1 overhead: s1={s1}, s2={s2}"
    assert 1 in s1, f"ManagedCredentialRollout should balance Shard 1: s1={s1}, s2={s2}"
    load1 = 1100.0 + sum(model_weight(commands[i], weights) for i in s1)
    load2 = sum(model_weight(commands[i], weights) for i in s2)
    assert abs(load1 - load2) <= 200.0, f"unbalanced 2-shard loads: {load1} vs {load2}"

    # 3. Unknown models pick heavy vs light default weight properly.
    assert model_weight(commands[5], weights) == 180.0
    assert model_weight(commands[6], weights) == 10.0

    # 4. Invalid shard index fails closed.
    for bad_idx, bad_total in ((0, 2), (3, 2), (1, 0)):
        try:
            select_shard(commands, bad_idx, bad_total, weights)
        except ValueError:
            pass
        else:
            raise AssertionError(f"expected ValueError for {bad_idx}/{bad_total}")

    # 5. update-weights merges timing reports cleanly and sorts descending.
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        wpath = root / "tlc_weights.json"
        t1 = root / "t1.json"
        t2 = root / "t2.json"
        t1.write_text(json.dumps({"models": {"formal/tla/A.cfg": 12.4, "formal/tla/B.cfg": 0.2}}))
        t2.write_text(json.dumps({"models": {"formal/tla/C.cfg": 500.6}}))
        merged = merge_timing_reports(wpath, [t1, t2])
        assert list(merged["models"].items()) == [
            ("formal/tla/C.cfg", 501),
            ("formal/tla/A.cfg", 12),
            ("formal/tla/B.cfg", 1),
        ], merged["models"]
        reloaded = load_weights(wpath)
        assert reloaded.models["formal/tla/C.cfg"] == 501.0

    # 5b. write-timings converts a per-model TSV into a sorted JSON report (ignoring failed models).
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        tsv = root / "timings.tsv"
        tsv.write_text(
            "formal/tla/A.cfg\t12\t0\nformal/tla/B.cfg\t0\t0\nformal/tla/Failed.cfg\t99\t12\n",
            encoding="utf-8",
        )
        out = root / "report.json"
        written = write_timing_report(tsv, out, "tla-2", 2, 2)
        assert written["scope"] == "tla-2" and written["shard"] == "2/2"
        assert list(written["models"].items()) == [("formal/tla/A.cfg", 12), ("formal/tla/B.cfg", 1)]

    # 6. Repo's committed weights file parses cleanly when present.
    if DEFAULT_WEIGHTS_PATH.is_file():
        repo_weights = load_weights(DEFAULT_WEIGHTS_PATH)
        assert repo_weights.models["formal/tla/SessionRunProtocol.cfg"] >= 1000.0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Deterministic LPT sharding for TLC models",
        allow_abbrev=False,
    )
    parser.add_argument("--self-test", action="store_true", help="Run built-in unit tests")
    sub = parser.add_subparsers(dest="cmd")

    p_sel = sub.add_parser(
        "select",
        help="Select 0-based indices from stdin commands for one shard",
        allow_abbrev=False,
    )
    p_sel.add_argument("--shard", type=int, required=True, help="1-based shard index")
    p_sel.add_argument("--total", type=int, required=True, help="Total number of shards")
    p_sel.add_argument("--weights", type=Path, default=DEFAULT_WEIGHTS_PATH)

    p_upd = sub.add_parser(
        "update-weights",
        help="Merge measured timing JSON files into weights",
        allow_abbrev=False,
    )
    p_upd.add_argument("--weights", type=Path, default=DEFAULT_WEIGHTS_PATH)
    p_upd.add_argument("--timings", type=Path, nargs="+", required=True)

    p_wr = sub.add_parser(
        "write-timings",
        help="Write a measured TLC timings JSON report from a TSV file",
        allow_abbrev=False,
    )
    p_wr.add_argument("--tsv", type=Path, required=True)
    p_wr.add_argument("--output", type=Path, required=True)
    p_wr.add_argument("--scope", required=True)
    p_wr.add_argument("--shard", type=int, required=True)
    p_wr.add_argument("--total", type=int, required=True)

    args = parser.parse_args(argv)
    if args.self_test:
        self_test()
        print("tla_shards self-test passed")
        return 0
    if args.cmd == "select":
        commands = [line.rstrip("\n") for line in sys.stdin if line.strip()]
        weights = load_weights(args.weights)
        for idx in select_shard(commands, args.shard, args.total, weights):
            print(idx)
        return 0
    if args.cmd == "update-weights":
        merged = merge_timing_reports(args.weights, args.timings)
        print(f"updated {args.weights} with {len(merged['models'])} models")
        return 0
    if args.cmd == "write-timings":
        write_timing_report(args.tsv, args.output, args.scope, args.shard, args.total)
        return 0
    parser.print_help()
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
