#!/usr/bin/env python3
"""Reuse a TLC model's passing verdict when nothing it reads has changed.

TLC's verdict on a model is a function of exactly: the model's .tla and .cfg,
every module those reach through EXTENDS/INSTANCE (local ones in the spec's own
directory; standard ones ship inside tla2tools.jar), the jar, the JVM and the
command line. None of them is Rust source. Running every model on every batch
spent most of the formal group re-proving specifications that one commit in
fifty touches. check_formal.sh's TLC runner asks this module for a key per
queued model; a key with a recorded pass is skipped, every other model runs,
and a model that passes records its key.

The key covers every input above, so a hit is the same proof, not a guess: any
byte of any reached module, the configuration, the jar, `java -version` or an
argument changes it. Only two things are normalized away because they cannot
change a verdict: the gate's private temp directory (each run's -metadir and
java.io.tmpdir) and where the jar file sits (its bytes are hashed instead).
Only passes are recorded. The full tier, a release and AWAKEN_TLC_VERDICTS=0
never read the store; a simulation (-simulate, -seed) is never keyed; the
trace-refinement models (RustTrace*) are generated from Rust runs and never
enter the queue this module plans.

Usage:
  tlc_verdicts.py plan --state-root DIR --java PATH [--store DIR] < commands
      one shell-quoted model command per line in; one "<key> hit|miss <cfg>" line out
      ("- miss <reason>" for a command it cannot key: that model simply runs)
  tlc_verdicts.py record [--store DIR] < "KEY CFG" lines
  tlc_verdicts.py --self-test
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shlex
import subprocess
import sys
import tempfile
from datetime import datetime, timezone
from pathlib import Path

MODULE_REFERENCE = re.compile(r"\b(?:EXTENDS|INSTANCE)\s+([A-Za-z0-9_]+(?:\s*,\s*[A-Za-z0-9_]+)*)")
COMMENT = re.compile(r"\(\*.*?\*\)|\\\*[^\n]*", re.DOTALL)
KEY = re.compile(r"[0-9a-f]{64}")


def default_store() -> Path:
    base = os.environ.get("XDG_CACHE_HOME") or str(Path.home() / ".cache")
    return Path(os.environ.get("AWAKEN_TLC_VERDICT_DIR") or Path(base) / "awaken-gate-verdicts" / "tlc")


def module_closure(spec: Path) -> list[Path]:
    """The spec and every local module it reaches; standard modules live in the jar."""
    pending, seen = [spec.resolve()], {}
    while pending:
        path = pending.pop()
        if path in seen:
            continue
        text = path.read_text(encoding="utf-8")
        seen[path] = text
        for names in MODULE_REFERENCE.findall(COMMENT.sub(" ", text)):
            for name in re.split(r"\s*,\s*", names.strip()):
                local = path.parent / f"{name}.tla"
                if local.is_file():
                    pending.append(local.resolve())
    return sorted(seen)


def java_identity(java: str) -> str:
    """`java -version` of the real JVM (never the gate's admission adapter)."""
    version = subprocess.run([java, "-version"], capture_output=True, text=True, timeout=60)
    if version.returncode != 0 or not version.stderr.strip():
        raise OSError(f"{java} -version failed")
    return version.stderr.strip()


def model_key(command: str, state_root: str, root: Path, java: str, digests: dict) -> tuple[str, str]:
    """``(key, cfg)`` for one queued command; raises ValueError for a command it cannot key."""
    argv = shlex.split(command)
    if "-config" not in argv or "-jar" not in argv or not argv[-1].endswith(".tla"):
        raise ValueError("not a TLC model command")
    if "-simulate" in argv or "-seed" in argv:
        raise ValueError("a simulation is not a deterministic verdict")
    config, spec = argv[argv.index("-config") + 1], argv[-1]
    jar_at = argv.index("-jar") + 1
    jar = argv[jar_at]
    state = state_root.rstrip("/")
    normalized = [token.replace(state, "<state>") for token in argv]
    normalized[jar_at] = "<jar>"

    def digest(path: Path) -> str:
        if path not in digests:
            digests[path] = hashlib.sha256(path.read_bytes()).hexdigest()
        return digests[path]

    if "java" not in digests:
        digests["java"] = java_identity(java)
    files = {str(path.relative_to(root)) if path.is_relative_to(root) else str(path): digest(path)
             for path in [*module_closure(root / spec), (root / config).resolve()]}
    material = {"argv": normalized, "jar": digest(Path(jar).resolve()), "java": digests["java"], "files": files}
    return hashlib.sha256(json.dumps(material, sort_keys=True).encode()).hexdigest(), config


def plan(lines: list[str], state_root: str, store: Path, root: Path, java: str) -> list[str]:
    digests: dict = {}
    out = []
    for line in lines:
        try:
            key, config = model_key(line, state_root, root, java, digests)
        except (OSError, ValueError, subprocess.SubprocessError) as error:
            # An input that cannot be read is never a reason to skip: run the model.
            out.append(f"- miss {error.__class__.__name__}")
            continue
        out.append(f"{key} {'hit' if (store / f'{key}.json').is_file() else 'miss'} {config}")
    return out


def record(store: Path, rows: list[tuple[str, str]]) -> int:
    """Record passes; a store that cannot be written only costs a later re-run."""
    for key, _ in rows:
        if not KEY.fullmatch(key):
            raise ValueError(f"not a verdict key: {key}")
    commit = subprocess.run(["git", "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()
    recorded = datetime.now(timezone.utc).isoformat(timespec="seconds")
    written = 0
    try:
        store.mkdir(parents=True, exist_ok=True)
        for key, config in rows:
            entry = {"config": config, "verdict": "passed", "recorded": recorded, "commit": commit}
            with tempfile.NamedTemporaryFile("w", dir=store, delete=False, suffix=".tmp") as handle:
                json.dump(entry, handle)
            os.replace(handle.name, store / f"{key}.json")
            written += 1
    except OSError as error:
        print(f"tlc_verdicts: {len(rows) - written} pass(es) not recorded ({error.strerror})", file=sys.stderr)
    return written


def self_test() -> int:
    failures = []
    with tempfile.TemporaryDirectory() as temporary:
        root = Path(temporary)
        (root / "formal/tla").mkdir(parents=True)
        (root / "formal/tla/Kernel.tla").write_text("---- MODULE Kernel ----\nEXTENDS Naturals\nK == 1\n====\n")
        (root / "formal/tla/Spec.tla").write_text(
            "---- MODULE Spec ----\nEXTENDS Naturals, Kernel\n(* EXTENDS Ghost *)\nI == INSTANCE Other\n====\n")
        (root / "formal/tla/Other.tla").write_text("---- MODULE Other ----\nO == 2\n====\n")
        (root / "formal/tla/Ghost.tla").write_text("---- MODULE Ghost ----\n====\n")
        (root / "formal/tla/Spec.cfg").write_text("INVARIANT I\n")
        jar = root / "tla2tools.jar"
        jar.write_bytes(b"jar")
        java = root / "java"
        java.write_text("#!/bin/sh\necho 'openjdk version \"21\"' >&2\n")
        java.chmod(0o755)
        state = str(root / "state-a")

        def command(state_root: str = state, extra: str = "", jar_path: Path = jar) -> str:
            return (f"run_with_deadline 300 java -Djava.io.tmpdir={state_root} -jar {jar_path} {extra}"
                    f"-metadir {state_root}/spec -config formal/tla/Spec.cfg formal/tla/Spec.tla")

        def key(line: str, state_root: str = state) -> str:
            return model_key(line, state_root, root, str(java), {})[0]

        base = key(command())
        closure = [path.name for path in module_closure(root / "formal/tla/Spec.tla")]
        if closure != ["Kernel.tla", "Other.tla", "Spec.tla"]:
            failures.append(f"K1 the closure follows EXTENDS and INSTANCE, not comments: {closure}")
        if key(command(str(root / "state-b")), str(root / "state-b")) != base:
            failures.append("K2 the private state directory is not part of the proof")
        moved = root / "elsewhere.jar"
        moved.write_bytes(b"jar")
        if key(command(jar_path=moved)) != base:
            failures.append("K2 where the jar sits is not part of the proof; its bytes are")
        for label, change in (("K3 a reached module", lambda: (root / "formal/tla/Kernel.tla").write_text("changed\n")),
                              ("K3 the configuration", lambda: (root / "formal/tla/Spec.cfg").write_text("INVARIANT J\n")),
                              ("K3 the jar", lambda: jar.write_bytes(b"other jar")),
                              ("K3 the JVM", lambda: java.write_text("#!/bin/sh\necho 'openjdk version \"25\"' >&2\n"))):
            snapshot = {path: path.read_bytes() for path in [*(root / "formal/tla").iterdir(), jar, java]}
            change()
            if key(command()) == base:
                failures.append(f"{label} must change the key")
            for path, data in snapshot.items():
                path.write_bytes(data)
        if key(command(extra="-workers 8 ")) == base:
            failures.append("K4 an argument changes the key")
        (root / "formal/tla/Ghost.tla").write_text("unreached\n")
        if key(command()) != base:
            failures.append("K5 an unreached module (named only in a comment) is not an input")
        store = root / "store"
        simulation = f"java -jar {jar} -simulate -config formal/tla/Spec.cfg formal/tla/Spec.tla"
        lines = plan([command(), simulation, "not a model"], state, store, root, str(java))
        if [line.split()[1] for line in lines] != ["miss", "miss", "miss"]:
            failures.append(f"P1 nothing is a hit before a pass is recorded: {lines}")
        record(store, [(base, "formal/tla/Spec.cfg")])
        lines = plan([command(), simulation], state, store, root, str(java))
        if [line.split()[1] for line in lines] != ["hit", "miss"]:
            failures.append(f"P2 a recorded pass is reused; a simulation never is: {lines}")
        lines = plan([command()], state, store, root, str(root / "no-such-java"))
        if lines != ["- miss FileNotFoundError"]:
            failures.append(f"P3 an unreadable JVM identity runs the model: {lines}")
        try:
            record(store, [("../escape", "x")])
            failures.append("P4 a malformed key must be refused")
        except ValueError:
            pass
    for failure in failures:
        print(failure, file=sys.stderr)
    if failures:
        return 1
    print("tlc_verdicts self-test: K1-K5 and P1-P4 hold")
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("action", nargs="?", choices=("plan", "record"))
    parser.add_argument("--state-root")
    parser.add_argument("--java")
    parser.add_argument("--store", type=Path)
    parser.add_argument("--self-test", action="store_true")
    arguments = parser.parse_args(argv)
    if arguments.self_test:
        return self_test()
    if arguments.action is None:
        parser.error("an action (plan, record) or --self-test is required")
    store = arguments.store or default_store()
    lines = sys.stdin.read().splitlines()
    if arguments.action == "plan":
        if not arguments.state_root or not arguments.java:
            parser.error("plan takes --state-root and --java and reads commands on stdin")
        print("\n".join(plan(lines, arguments.state_root, store, Path.cwd(), arguments.java)))
        return 0
    rows = [tuple(line.split(" ", 1)) for line in lines if line.strip()]
    if any(len(row) != 2 for row in rows):
        parser.error("record reads KEY CFG lines on stdin")
    record(store, rows)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
