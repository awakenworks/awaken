#!/usr/bin/env python3
"""What each gate group last said about each main commit, and a check that keeps it current.

land.py learned that main itself was broken only when a batch failed on it and
the bisection ran main as a last resort (V5/V7) -- hours after the commit that
broke it, and only if somebody happened to land. This store answers "did
<group> pass on main <sha>?" without running anything, and ``check`` keeps it
current: run on a timer, it gives every new main commit a verdict for every
group land selects by default, so a broken main is named within one timer
period plus one group run.

A verdict is one JSON file, ``<store>/<sha>/<group>.json``:

    {"verdict": "passed" | "failed", "source": "land" | "land-main" | "health",
     "scope": "whole" | "narrowed" | "inherited", "base": <sha or "">,
     "exit": <int>, "log": <path>, "recorded": <ISO time>, "epoch": <seconds>}

Writers: land.py records ``passed`` for every group its landed tip passed
(narrowed against the main it was built on, the same induction land itself
relies on to land) and ``failed`` when main itself fails a group (V5/V7);
``check`` records both. Exit 75 is never recorded: it says nothing about main.

Readers: land.py, when a group fails a batch, reads main's verdict for that
group: ``failed`` means main is already broken there, so nothing is bisected or
ejected (V9); a ``passed`` recorded within AWAKEN_LAND_MAIN_VERDICT_MAX_AGE
seconds (default 3600; 0 never reuses) stands in for V7's run of main (V10).

``check`` decision table (``--self-test`` exercises each row):

| Rule | situation for <group> on main <sha>                          | effect                                |
|------|--------------------------------------------------------------|---------------------------------------|
| C1   | <sha> already has a verdict                                  | nothing runs                          |
| C2   | no earlier first-parent commit has a pass                    | the group runs whole                  |
| C3   | an earlier commit <prev> passed and the change <prev>..<sha> | ``passed``, scope inherited: land's   |
|      | does not select the group (land.select_groups)               | own selection says nothing it reads   |
|      |                                                              | changed; nothing runs                 |
| C4   | an earlier commit <prev> passed and the change selects it    | runs narrowed to <prev> (both bases)  |
| C5   | the run exits 0 / 75 / anything else                         | passed / stop, exit 75, record        |
|      |                                                              | nothing / failed, alert, continue     |
| C6   | another check holds the lock                                 | exit 0 at once                        |
| C7   | the health worktree has changes                              | exit 2, nothing runs                  |
| C8   | main moved during the check                                  | the new main is checked next          |

Usage:
  main_verdicts.py check --worktree DIR [--repo DIR] [--group G]... [--main-ref main]
  main_verdicts.py show [--repo DIR] [--sha SHA]
  main_verdicts.py forget SHA GROUP
  main_verdicts.py seed SUMMARY.json   (a landed run's passes on its tip, from a land.py without V11)
  main_verdicts.py --self-test
"""
from __future__ import annotations

import argparse
import fcntl
import hashlib
import json
import os
import re
import shlex
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

SELF = Path(__file__).resolve()
SHA = re.compile(r"[0-9a-f]{40}")
GROUP = re.compile(r"[a-z0-9-]+")
HOST_REFUSAL = 75
# land.py's default universe, cheapest first so a broken main is named early.
HEALTH_GROUPS = ("static", "docs", "api", "contracts", "rust", "frontend", "postgres", "reliability", "formal")
GATE_ENV = "AWAKEN_LAND_GATE"
WALK = 500
LOCKFILES = ("pnpm-lock.yaml", "e2e/package-lock.json")


def default_store() -> Path:
    base = os.environ.get("XDG_CACHE_HOME") or str(Path.home() / ".cache")
    return Path(os.environ.get("AWAKEN_MAIN_VERDICT_DIR") or Path(base) / "awaken-gate-verdicts" / "main")


def _entry(store: Path, sha: str, group: str) -> Path:
    if not SHA.fullmatch(sha) or not GROUP.fullmatch(group):
        raise ValueError(f"not a commit and group: {sha!r} {group!r}")
    return store / sha / f"{group}.json"


def record(store: Path, sha: str, group: str, verdict: str, *, source: str, scope: str = "whole",
           base: str = "", exit_code: int | None = None, log: str = "") -> None:
    """Write one verdict; a store that cannot be written only costs a later re-run."""
    if verdict not in ("passed", "failed"):
        raise ValueError(f"not a verdict: {verdict}")
    path = _entry(store, sha, group)
    now = time.time()
    entry = {"verdict": verdict, "source": source, "scope": scope, "base": base, "exit": exit_code,
             "log": log, "epoch": now,
             "recorded": datetime.fromtimestamp(now, timezone.utc).isoformat(timespec="seconds")}
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.NamedTemporaryFile("w", dir=path.parent, delete=False, suffix=".tmp") as handle:
            json.dump(entry, handle)
        os.replace(handle.name, path)
    except OSError as error:
        print(f"main_verdicts: {group} on {sha[:10]} not recorded ({error.strerror})", file=sys.stderr)


def lookup(store: Path, sha: str, group: str) -> dict | None:
    try:
        entry = json.loads(_entry(store, sha, group).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    return entry if entry.get("verdict") in ("passed", "failed") else None


def fresh_pass(store: Path, sha: str, group: str, max_age: float) -> dict | None:
    """A ``passed`` verdict recorded within ``max_age`` seconds, else None."""
    entry = lookup(store, sha, group)
    if not entry or entry["verdict"] != "passed" or max_age <= 0:
        return None
    return entry if time.time() - float(entry.get("epoch") or 0) <= max_age else None


def describe(entry: dict) -> str:
    base = f" against {entry['base'][:10]}" if entry.get("base") else ""
    log = f"; log {entry['log']}" if entry.get("log") else ""
    return f"{entry['verdict']} ({entry['scope']}{base}, by {entry['source']} at {entry['recorded']}{log})"


# --- check -------------------------------------------------------------------------------------------

def _git(cwd: Path, *args: str, check: bool = True) -> str:
    env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
    result = subprocess.run(["git", *args], cwd=cwd, env=env, capture_output=True, text=True,
                            stdin=subprocess.DEVNULL)
    if check and result.returncode:
        raise RuntimeError(f"git {' '.join(args)} exited {result.returncode}: {result.stderr.strip()}")
    return result.stdout.strip() if result.returncode == 0 else ""


def _prepare(repo: Path, worktree: Path, main: str) -> str | None:
    """Put the health worktree on ``main``; the reason it cannot be, or None."""
    if not (worktree / ".git").exists():
        _git(repo, "worktree", "add", "--quiet", "--detach", str(worktree), main)
    elif _git(worktree, "status", "--porcelain=v1", "--untracked-files=all"):
        return f"{worktree} has changes; the health check only runs on a clean checkout of main"
    else:
        _git(worktree, "checkout", "--quiet", "--detach", main)
    present = [worktree / name for name in LOCKFILES if (worktree / name).is_file()]
    if not present:
        return None
    digest = hashlib.sha256(b"".join(path.read_bytes() for path in present)).hexdigest()
    marker = worktree / "target" / "main-health" / "lockfiles.sha256"
    if marker.is_file() and marker.read_text().strip() == digest:
        return None
    sys.path.insert(0, str(worktree / "scripts/ci"))
    import check_node_dependencies  # noqa: PLC0415 - the worktree's own copy, after checkout
    manifest = json.loads((worktree / "scripts/ci/gate_tools.json").read_text(encoding="utf-8"))
    members = check_node_dependencies.workspace_members(worktree)
    commands = []
    for tool in manifest["tools"]:
        if tool.get("locate") == "node-root":
            command = check_node_dependencies.lockfile_install_command(worktree, tool["name"], members)
            if command not in commands:
                commands.append(command)
    for command in commands:
        print(f"main health: installing {' '.join(command)}", flush=True)
        if subprocess.run(command, cwd=worktree, stdin=subprocess.DEVNULL).returncode:
            return f"{' '.join(command)} failed in {worktree}"
    marker.parent.mkdir(parents=True, exist_ok=True)
    marker.write_text(digest + "\n")
    return None


def _selected(worktree: Path, previous: str, main: str, group: str) -> bool:
    sys.path.insert(0, str(worktree / "scripts/ci"))
    import land  # noqa: PLC0415 - the worktree's own selection table, after checkout
    changed = _git(worktree, "diff", "--name-only", previous, main).splitlines()
    tip_text = _git(worktree, "show", f"{main}:{land.CHECK_ALL}", check=False) or None
    base_text = _git(worktree, "show", f"{previous}:{land.CHECK_ALL}", check=False) or None
    known = list(land.GROUPS_LINE.search(tip_text).group(1).split()) if tip_text else list(HEALTH_GROUPS)
    return group in {name for name, _ in land.select_groups(changed, tip_text, base_text, known)}


def _previous_pass(store: Path, worktree: Path, main: str, group: str) -> str:
    for sha in _git(worktree, "rev-list", "--first-parent", f"--max-count={WALK}", f"{main}^", check=False).split():
        entry = lookup(store, sha, group)
        if entry:
            return sha if entry["verdict"] == "passed" else ""
    return ""


def check(repo: Path, worktree: Path, groups: list[str], store: Path, main_ref: str) -> int:
    store.mkdir(parents=True, exist_ok=True)
    with open(store / ".check.lock", "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            print("main health: another check is running", flush=True)  # C6
            return 0
        gate = shlex.split(os.environ.get(GATE_ENV) or "scripts/ci/check-all.sh")
        failures = 0
        while True:
            main = _git(repo, "rev-parse", "--verify", f"refs/heads/{main_ref}^{{commit}}")
            pending = [group for group in groups if not lookup(store, main, group)]  # C1
            if not pending:
                print(f"main health: {main[:10]} has a verdict for every group", flush=True)
                return 1 if failures else 0
            problem = _prepare(repo, worktree, main)
            if problem:
                print(f"main health: {problem}", flush=True)
                return 2 if "has changes" in problem else HOST_REFUSAL  # C7
            moved = False
            for group in pending:
                previous = _previous_pass(store, worktree, main, group)
                if previous and not _selected(worktree, previous, main, group):  # C3
                    record(store, main, group, "passed", source="health", scope="inherited", base=previous)
                    print(f"main health: {group} on {main[:10]} inherits {previous[:10]}'s pass", flush=True)
                    continue
                logs = store / "logs" / main
                logs.mkdir(parents=True, exist_ok=True)
                log = logs / f"{group}.log"
                env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
                env.update({"AWAKEN_SERVICE_AFFECTED_BASE": previous, "AWAKEN_FORMAL_TIER": "pr",
                            "AWAKEN_FORMAL_AFFECTED_BASE": previous, "AWAKEN_AFFECTED_REPLAY_PATHS": ""})
                env.setdefault("AWAKEN_ADMISSION_OWNER", "main-health")
                scope = f"narrowed to {previous[:10]}" if previous else "whole"  # C2/C4
                print(f"main health: {group} on {main[:10]} ({scope}; log {log})", flush=True)
                with log.open("w", encoding="utf-8") as out:
                    code = subprocess.run([*gate, "--group", group], cwd=worktree, env=env, stdout=out,
                                          stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL).returncode
                if code == HOST_REFUSAL:  # C5
                    print(f"main health: {group} refused by the host (75); retried next time", flush=True)
                    return HOST_REFUSAL
                verdict = "passed" if code == 0 else "failed"
                record(store, main, group, verdict, source="health", scope="narrowed" if previous else "whole",
                       base=previous, exit_code=code, log=str(log))
                if code:
                    failures += 1
                    print(f"MAIN BROKEN: {group} fails on main {main[:10]} (exit {code}; log {log})", flush=True)
                if _git(repo, "rev-parse", "--verify", f"refs/heads/{main_ref}^{{commit}}") != main:
                    moved = True  # C8
                    break
            if not moved:
                return 1 if failures else 0


def seed(store: Path, summary_path: Path) -> int:
    """Record the passes a landed land.py run measured on its landed tip.

    A land.py older than V11 recorded nothing, so the first health check would
    run every group whole on a host that just proved them. Its summary.json is
    that proof: each run on ``landed_tip`` that exited 0.
    """
    summary = json.loads(summary_path.read_text(encoding="utf-8"))
    tip = summary.get("landed_tip")
    if summary.get("status") != "landed" or not tip:
        print(f"main_verdicts: {summary_path} landed nothing; nothing seeded", file=sys.stderr)
        return 1
    base = summary["landed"][0]["range"].split("..")[0] if summary.get("landed") else ""
    seeded = []
    for run in summary.get("runs", []):
        if run.get("tip") == tip and run.get("exit") == 0 and not lookup(store, tip, run["group"]):
            record(store, tip, run["group"], "passed", source="land", scope="narrowed", base=run.get("base", base),
                   exit_code=0, log=run.get("log", ""))
            seeded.append(run["group"])
    print(f"main_verdicts: seeded {tip[:10]}: {', '.join(seeded) or 'nothing new'}")
    return 0


def show(store: Path, sha: str) -> int:
    print(f"main {sha}:")
    for group in HEALTH_GROUPS:
        entry = lookup(store, sha, group)
        print(f"  {group:12} {describe(entry) if entry else 'no verdict'}")
    return 0


# --- self-test ---------------------------------------------------------------------------------------

FAKE_GATE = r'''
import json, os, pathlib, sys
group = sys.argv[sys.argv.index("--group") + 1]
root = pathlib.Path(os.environ["HEALTH_TEST_ROOT"])
with open(root / "runs.jsonl", "a") as log:
    log.write(json.dumps({"group": group, "base": os.environ.get("AWAKEN_SERVICE_AFFECTED_BASE"),
                          "owner": os.environ.get("AWAKEN_ADMISSION_OWNER")}) + "\n")
if os.environ.get("FAKE_REFUSE") == group:
    sys.exit(75)
if pathlib.Path(f"breaks-{group}").exists():
    sys.exit(3)
'''


def self_test() -> int:
    failures: list[str] = []
    with tempfile.TemporaryDirectory(prefix="main-health-") as scratch:
        root = Path(scratch)
        repo, worktree, store = root / "repo", root / "health", root / "store"
        (root / "gate.py").write_text(FAKE_GATE)
        # A commit hook exports GIT_DIR and GIT_INDEX_FILE for the commit in
        # progress; a scratch `git init` that inherits them reinitializes that
        # repository (it once set core.bare on every worktree). Nothing here,
        # nor anything check() runs, may see them.
        for name in [name for name in os.environ if name.startswith("GIT_")]:
            os.environ.pop(name)
        os.environ.update({GATE_ENV: shlex.join([sys.executable, str(root / "gate.py")]),
                           "HEALTH_TEST_ROOT": str(root)})
        os.environ.pop("AWAKEN_ADMISSION_OWNER", None)
        os.environ.pop("FAKE_REFUSE", None)
        repo.mkdir()

        def git(*args: str) -> str:
            return subprocess.run(["git", "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false",
                                   "-c", "user.name=t", "-c", "user.email=t@example.invalid", *args],
                                  cwd=repo, capture_output=True, text=True, check=True).stdout.strip()

        def commit(files: dict[str, str]) -> str:
            for name, text in files.items():
                (repo / name).parent.mkdir(parents=True, exist_ok=True)
                (repo / name).write_text(text)
            git("add", "-A")
            git("commit", "-qm", "change")
            return git("rev-parse", "HEAD")

        def run(groups=("docs", "rust")) -> tuple[int, list[dict]]:
            (root / "runs.jsonl").unlink(missing_ok=True)
            code = check(repo, worktree, list(groups), store, "trunk")
            runs = root / "runs.jsonl"
            return code, [json.loads(line) for line in runs.read_text().splitlines()] if runs.exists() else []

        git("init", "-q", "-b", "trunk", str(repo))
        first = commit({"README.txt": "base\n"})
        git("checkout", "-q", "--detach")
        code, runs = run()
        if (code, [(r["group"], r["base"]) for r in runs]) != (0, [("docs", ""), ("rust", "")]):
            failures.append(f"C2 no earlier pass: each group runs whole: {code} {runs}")
        if [r["owner"] for r in runs] != ["main-health", "main-health"]:
            failures.append(f"the check is its own admission owner: {runs}")
        if [lookup(store, first, g)["scope"] for g in ("docs", "rust")] != ["whole", "whole"]:
            failures.append("C2 whole passes are recorded")
        code, runs = run()
        if (code, runs) != (0, []):
            failures.append(f"C1 a verdict already recorded runs nothing: {code} {runs}")
        git("checkout", "-q", "trunk")
        second = commit({"docs/guide.md": "words\n"})
        git("checkout", "-q", "--detach")
        code, runs = run()
        rust = lookup(store, second, "rust") or {}
        if (code, [r["group"] for r in runs], rust.get("scope"), rust.get("base")) != (0, ["docs"], "inherited", first):
            failures.append(f"C3 a change the group does not select inherits the pass: {code} {runs} {rust}")
        git("checkout", "-q", "trunk")
        third = commit({"crates/a/src/lib.rs": "fn a() {}\n", "docs/guide.md": "more\n", "breaks-docs": "x\n"})
        git("checkout", "-q", "--detach")
        code, runs = run()
        if (code, [(r["group"], r["base"]) for r in runs]) != (1, [("docs", second), ("rust", second)]):
            failures.append(f"C4/C5 a selected group runs narrowed; a failure is recorded and others run: "
                            f"{code} {runs}")
        if (lookup(store, third, "docs") or {}).get("verdict") != "failed" \
                or (lookup(store, third, "rust") or {}).get("scope") != "narrowed":
            failures.append("C5 the failure and the narrowed pass are both recorded")
        git("checkout", "-q", "trunk")
        fourth = commit({"crates/a/src/lib.rs": "fn b() {}\n"})
        git("checkout", "-q", "--detach")
        os.environ["FAKE_REFUSE"] = "rust"
        code, runs = run(("rust",))
        os.environ.pop("FAKE_REFUSE")
        if (code, lookup(store, fourth, "rust")) != (HOST_REFUSAL, None):
            failures.append(f"C5 a host refusal records nothing and exits 75: {code}")
        if _previous_pass(store, worktree, fourth, "docs") != "":
            failures.append("C4 a recorded failure is not a base to narrow from")
        with open(store / ".check.lock", "w") as held:
            fcntl.flock(held, fcntl.LOCK_EX)
            code, runs = run(("rust",))
        if (code, runs) != (0, []):
            failures.append(f"C6 a held lock skips the check: {code} {runs}")
        (worktree / "stray.txt").write_text("x\n")
        code, runs = run(("rust",))
        if (code, runs) != (2, []):
            failures.append(f"C7 a dirty health worktree refuses: {code} {runs}")
        (worktree / "stray.txt").unlink()
        record(store, fourth, "rust", "passed", source="land")
        if not fresh_pass(store, fourth, "rust", 3600) or fresh_pass(store, fourth, "rust", 0):
            failures.append("a fresh pass is found within the age bound, never at 0")
        old = json.loads(_entry(store, fourth, "rust").read_text())
        old["epoch"] -= 7200
        _entry(store, fourth, "rust").write_text(json.dumps(old))
        if fresh_pass(store, fourth, "rust", 3600):
            failures.append("a pass older than the bound is not fresh")
        try:
            record(store, "../x", "rust", "passed", source="land")
            failures.append("a malformed commit must be refused")
        except ValueError:
            pass
        tip = "a" * 40
        summary = root / "summary.json"
        summary.write_text(json.dumps({"status": "landed", "landed_tip": tip,
                                       "landed": [{"range": f"{'b' * 40}..{tip}"}],
                                       "runs": [{"group": "rust", "tip": "c" * 40, "exit": 1, "base": "b" * 40},
                                                {"group": "rust", "tip": tip, "exit": 0, "base": "b" * 40},
                                                {"group": "docs", "tip": tip, "exit": 75, "base": "b" * 40}]}))
        seed(store, summary)
        if (lookup(store, tip, "rust") or {}).get("verdict") != "passed" or lookup(store, tip, "docs"):
            failures.append("S1 seeding records the landed tip's passes and nothing else")
    for failure in failures:
        print(failure, file=sys.stderr)
    if failures:
        return 1
    print("main_verdicts self-test: C1-C7 and S1 hold")
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("action", nargs="?", choices=("check", "show", "forget", "seed"))
    parser.add_argument("arguments", nargs="*")
    parser.add_argument("--repo", type=Path, default=Path.cwd())
    parser.add_argument("--worktree", type=Path)
    parser.add_argument("--group", action="append", default=[])
    parser.add_argument("--main-ref", default="main")
    parser.add_argument("--sha")
    parser.add_argument("--store", type=Path)
    parser.add_argument("--self-test", action="store_true")
    arguments = parser.parse_args(argv)
    if arguments.self_test:
        return self_test()
    store = arguments.store or default_store()
    if arguments.action == "check":
        if not arguments.worktree or arguments.arguments:
            parser.error("check takes --worktree DIR")
        return check(arguments.repo.resolve(), arguments.worktree.resolve(),
                     arguments.group or list(HEALTH_GROUPS), store, arguments.main_ref)
    if arguments.action == "show":
        sha = arguments.sha or _git(arguments.repo, "rev-parse", f"refs/heads/{arguments.main_ref}")
        return show(store, sha)
    if arguments.action == "forget":
        if len(arguments.arguments) != 2:
            parser.error("forget takes SHA GROUP")
        _entry(store, *arguments.arguments).unlink(missing_ok=True)
        return 0
    if arguments.action == "seed":
        if len(arguments.arguments) != 1:
            parser.error("seed takes SUMMARY.json")
        return seed(store, Path(arguments.arguments[0]))
    parser.error("an action (check, show, forget, seed) or --self-test is required")
    return 2


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
