#!/usr/bin/env python3
"""Run one required Rust test selection under nextest and qualify it from nextest's own reports.

Rule: a required run passes only when nextest exits 0 and its JUnit report records
every case nextest lists for the same selection exactly once, with no failure, error,
retry or skip element; no selected case is #[ignore]d; every --require-case ran; no
case printed a fixture-skip marker; and the source and fixture inputs did not change.
Why: an empty filter, an ignored case, a renamed test or a test that returns early
because its live fixture is absent would otherwise read as green.
Fix: rerun the `→ fix: reproduce` command printed for each case (this selection and profile,
narrowed to the case); make its fixture available, or update the --require-case in the change
that renamed it.
"""
from __future__ import annotations

import argparse
from collections import Counter
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import unittest
import xml.etree.ElementTree as ET

ROOT = Path(__file__).resolve().parents[2]
INPUT_GLOBS = ("scripts/ci/nextest_execution.py", ".config/nextest.toml", ".config/rust-tests.toml")
PROFILE = "required"
# Tests print one of these and return early when their live fixture is absent.
SKIP = re.compile(r"^[ \t]*(?:skip(?:ped|ping)?\b|\[skip\])", re.MULTILINE | re.IGNORECASE)
# Capture, listing, profile and retry policy belong to this runner, not to a caller.
REFUSED = ("--nocapture", "--no-capture", "--list", "--format", "--message-format", "--no-tests",
           "--retries", "--profile", "-P", "--no-run", "--show-output", "--run-ignored")
RUNS_IGNORED = ("--ignored", "--include-ignored")
# Fixture selectors a repro needs; named, never printed, since a URL may hold a secret.
FIXTURE_ENVIRONMENT = re.compile(r"AWAKEN_TEST_\w+|AWAKEN_CRASH_BACKEND|AWAKEN_K8S_E2E")


def required_command(arguments: list[str]) -> tuple[list[list[str]], list[str]]:
    """Project a `cargo test`-shaped argv onto nextest: ([build, list, run], required cases)."""
    required, front, tail, threads = [], [], [], []
    words, in_tail = iter(arguments), False
    for word in words:
        if word == "--" and not in_tail:
            in_tail = True
            continue
        flag = word.split("=", 1)[0]
        if flag in REFUSED:
            raise ValueError(f"required runs own capture, listing, profile and retries; remove {flag}")
        if flag == "--require-case" and not in_tail:
            if not word.partition("=")[2]:
                raise ValueError("--require-case needs a test name")
            required.append(word.partition("=")[2])
        elif flag == "--test-threads":
            threads = ["--test-threads", word.partition("=")[2] or next(words, "")]
        else:
            (tail if in_tail else front).append(word)
    if "--exact" in tail and "--skip" in tail:
        # libtest applies both; nextest 0.9 drops every --skip once --exact is present,
        # so the skipped cases would silently rejoin the selection.
        raise ValueError("nextest ignores --skip together with --exact; drop --exact or name the cases to run")
    selection = [*([] if "--locked" in front else ["--locked"]), "--profile", PROFILE, *front]
    tail = ["--", *tail] if tail else []
    # Listing every ignored case too is what lets the reader see an ignored case inside the filter.
    every = [] if set(RUNS_IGNORED) & set(tail) else ["--run-ignored", "all"]
    return [["cargo", "nextest", "run", "--no-run", *selection, *tail],
            ["cargo", "nextest", "list", "--message-format", "json", *every, *selection, *tail],
            ["cargo", "nextest", "run", "--no-tests=fail", *threads, *selection, *tail]], required


def qualify(listing: str, report: str, status: int, required=(), *,
            runs_ignored: bool = False, run_log: str | None = None) -> dict:
    """Judge one run from `nextest list` JSON and the JUnit report; the rule is the module's."""
    errors = [f"nextest exited with status {status}"] if status else []
    listed, ignored = Counter(), []
    for suite in json.loads(listing)["rust-suites"].values():
        for name, case in suite.get("testcases", {}).items():
            if case["filter-match"]["status"] == "matches":
                (ignored.append(name) if case["ignored"] and not runs_ignored else listed.update([name]))
    root = ET.fromstring(report)
    ran, output, failing = Counter(), [], {}
    for case in root.iter("testcase"):
        name = case.get("name", "")
        ran[name] += 1
        verdicts = sorted({child.tag for child in case} - {"system-out", "system-err", "properties"})
        text = "".join(child.text or "" for child in case if child.tag in ("system-out", "system-err"))
        errors += [f"{name}: {', '.join(verdicts)}"] * bool(verdicts)
        errors += [f"{name} printed a fixture-skip marker"] * bool(SKIP.search(text))
        if verdicts or SKIP.search(text):
            failing[name] = case.get("classname")
        output.append(text)
    if not ran:
        errors.append("no test ran: the selection is empty")
    if ignored:
        errors.append("selected tests are #[ignore]d: " + ", ".join(sorted(ignored)))
    if ran != listed:
        errors.append(f"nextest listed and ran different cases: missing={dict(listed - ran)}, "
                      f"unexpected={dict(ran - listed)}")
    if missing := sorted(set(required) - set(ran)):
        errors.append("required cases did not run: " + ", ".join(missing))
        failing.update(dict.fromkeys(missing))
    if run_log is not None and (not root.get("uuid") or root.get("uuid") not in run_log):
        errors.append("the JUnit report does not belong to this run")
    return {"errors": errors, "selected_cases": sorted(ran.elements()), "output": "".join(output),
            "failing": failing}


def repro_hints(command: list[str], failing: dict[str, str | None], environ=os.environ, limit: int = 10) -> list[str]:
    """`→ fix:` lines rerunning `command` with the gate's target directories, one per failing case.

    A case narrows the selection with one more filterset, which nextest intersects with
    the name filters; a selection that already holds a filterset is printed whole,
    since a second one would widen it.
    """
    prefix = [f"{key}={environ[key]}" for key in ("CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR") if environ.get(key)]
    fixture = sorted(key for key in environ if FIXTURE_ENVIRONMENT.fullmatch(key))
    note = f" (with the gate's {', '.join(fixture)})" if fixture else ""
    split = command.index("--") if "--" in command else len(command)
    narrowable = not any(word in ("-E", "--filterset") or word.startswith("--filterset=")
                         for word in command[:split])
    cases = list(failing.items())[:limit] if narrowable and failing else [(None, None)]
    hints = []
    for name, binary in cases:
        narrowed = command if name is None else [
            *command[:split], "-E", f"binary_id(={binary}) & test(={name})" if binary else f"test(={name})",
            *command[split:]]
        hints.append(f"→ fix: reproduce {name or 'this selection'}: {shlex.join(prefix + narrowed)}{note}")
    if narrowable and len(failing) > limit:
        hints.append(f"→ fix: {len(failing) - limit} more cases reproduce the same way")
    return hints


def execution_inputs() -> dict:
    """Fixture identity and backend this run binds; they must not change during it."""
    kind = os.environ.get("AWAKEN_TEST_FIXTURE_KIND")
    owner = os.environ.get("AWAKEN_TEST_FIXTURE_OWNER")
    if (kind is None) != (owner is None):
        raise ValueError("native fixture kind and owner must be supplied together")
    if kind is not None and (kind not in ("postgres", "nats", "s3")
                             or not re.fullmatch(r"[A-Za-z0-9._:-]{1,160}", owner or "")):
        raise ValueError("native fixture subject is malformed")
    backend = os.environ.get("AWAKEN_CRASH_BACKEND") or None
    if backend not in (None, "postgres", "sqlite"):
        raise ValueError("unsupported crash-test backend selector")
    return {"fixture": {"kind": kind, "owner": owner} if kind is not None else None, "crash_backend": backend}


def _status(code: int) -> int:
    return code if code >= 0 else 128 - code


def nextest_store(root: Path) -> Path:
    """Where nextest writes its reports: the workspace config's `[store] dir`, relative to the
    workspace root (default `target/nextest`). It does not follow CARGO_TARGET_DIR or --target-dir."""
    import tomllib

    config = root / ".config" / "nextest.toml"
    settings = tomllib.loads(config.read_text(encoding="utf-8")) if config.is_file() else {}
    return root / settings.get("store", {}).get("dir", "target/nextest")


def run(arguments: list[str], evidence: Path) -> int:
    """List, run and qualify one selection; the receipt stays `running` if this process dies."""
    from crate_test import native_command
    from rust_test_plan import source_snapshot, working_subject

    (_, listing, command), required = required_command(arguments)
    if os.environ.get("NEXTEST_NO_CAPTURE") not in (None, "", "0"):
        raise ValueError("required runs need captured output to see fixture skips; unset NEXTEST_NO_CAPTURE")
    report = nextest_store(Path(__file__).resolve().parents[2]) / PROFILE / "junit.xml"
    digest, facts = working_subject()
    inputs = execution_inputs()
    receipt = evidence / "results.json"
    document = {"schema_version": 2, "kind": "required-nextest", "status": "running",
                "revision": facts["revision"].decode().strip(), "source_digest": digest,
                "arguments": arguments, "required_cases": required, "commands": [listing, command],
                "execution_inputs": inputs,
                "postgres_fixture_required": os.environ.get("AWAKEN_TEST_REQUIRE_POSTGRES") == "1",
                "postgres_fixture_configured": "AWAKEN_TEST_DATABASE_URL" in os.environ,
                "s3_fixture_required": os.environ.get("AWAKEN_TEST_REQUIRE_S3") == "1",
                "s3_fixture_configured": all(os.environ.get(name) for name in (
                    "AWAKEN_TEST_S3_ENDPOINT", "AWAKEN_TEST_S3_ACCESS_KEY", "AWAKEN_TEST_S3_SECRET_KEY"))}
    receipt.write_text(json.dumps(document, indent=2) + "\n", encoding="utf-8")
    log = evidence / "results.log"
    with log.open("w", encoding="utf-8") as output, (evidence / "list.json").open("w", encoding="utf-8") as inventory:
        status = _status(subprocess.run(native_command(listing), cwd=ROOT, stdout=inventory, stderr=output).returncode)
        report.unlink(missing_ok=True)
        if status == 0:
            status = _status(subprocess.run(native_command(command), cwd=ROOT, stdout=output,
                                            stderr=subprocess.STDOUT).returncode)
    try:
        shutil.copyfile(report, evidence / "junit.xml")
        observed = qualify((evidence / "list.json").read_text(encoding="utf-8"),
                           (evidence / "junit.xml").read_text(encoding="utf-8"), status, required,
                           runs_ignored=bool(set(RUNS_IGNORED) & set(command)),
                           run_log=log.read_text(encoding="utf-8", errors="replace"))
    except (OSError, ValueError, KeyError, TypeError, ET.ParseError) as error:
        observed = {"errors": [f"nextest left no readable list/JUnit evidence: {error}"], "selected_cases": [],
                    "failing": {}}
    errors = observed["errors"]
    unchanged = source_snapshot()[0] == digest
    if not unchanged:
        errors.append("source changed during the required run")
    if execution_inputs() != inputs:
        errors.append("fixture or backend changed during the required run")
    exit_code = status or int(bool(errors))
    document.update(status="failed" if exit_code else "passed", exit_code=exit_code, command_exit_code=status,
                    source_unchanged=unchanged, selected_cases=observed["selected_cases"], errors=errors)
    receipt.write_text(json.dumps(document, indent=2) + "\n", encoding="utf-8")
    for error in errors:
        print(f"Rust execution: {error}", file=sys.stderr)
    if errors:
        print("Rust execution rule: " + __doc__.split("Rule: ", 1)[1], file=sys.stderr)
        print("\n".join(repro_hints(command, observed["failing"])), file=sys.stderr)
    else:
        print(f"Rust execution: {len(observed['selected_cases'])} selected tests passed without skips")
    return exit_code


def _selected_packages(arguments: list[str]) -> set[str]:
    """The `-p`/`--package` names of one `cargo test`-shaped selection."""
    selected, words = set(), iter(arguments)
    for word in words:
        if word == "--":
            break
        if word in ("-p", "--package"):
            selected.add(next(words, ""))
        elif word.startswith("--package="):
            selected.add(word.split("=", 1)[1])
        elif word.startswith("-p") and len(word) > 2:
            selected.add(word[2:])
    return selected - {""}


def companion_destinations(binary_paths: list[str], built: Path) -> list[Path]:
    """Where a launcher looks for `built`: each test binary's Cargo profile directory.

    A launcher resolves its companion beside its own executable or at Cargo's
    profile level (`<profile>/deps/<test>` -> `<profile>/<binary>`). When Cargo's
    build directory is not the target directory, test executables live under
    the build directory while `cargo build` uplifts the companion into the
    target directory. Only those other profile directories need a copy.
    """
    destinations = []
    for raw in binary_paths:
        executable = Path(raw)
        profile = executable.parent.parent if executable.parent.name in ("deps", "examples") else executable.parent
        destination = profile / built.name
        if destination != built and destination not in destinations:
            destinations.append(destination)
    return destinations


def stage_companions(arguments: list[str], root: Path = ROOT) -> int:
    """Build each declared companion a required selection's launcher reaches, and
    stage it where that selection's test executables resolve it.

    The full gate gets the same binaries from scripts/ci/crate_test.py with one
    build/target directory; a required run (for example a PostgreSQL row) must
    not depend on that directory setting to find them.
    """
    import crate_test

    profile = root / ".config" / "rust-tests.toml"
    if not profile.is_file():
        return 0
    features, companions = crate_test.load_profile(profile)
    selected = _selected_packages(arguments)
    if not companions or not selected:
        return 0
    metadata = crate_test.full_graph_metadata(features, root=root)
    members = crate_test._members(metadata)
    if not selected <= set(members):
        return 0
    reached = set().union(*(crate_test._closure(metadata, members[name]["id"]) for name in selected))
    for row in companions:
        if row["launcher"] not in members or members[row["launcher"]]["id"] not in reached:
            continue
        own = [feature.split("/", 1)[1] for feature in features if feature.split("/", 1)[0] == row["package"]]
        build = ["cargo", "build", "--locked", "-p", row["package"], "--bin", row["binary"],
                 *(["--features", ",".join(own)] if own else []), *crate_test._profile_flags(arguments),
                 "--message-format=json-render-diagnostics"]
        completed = subprocess.run(crate_test.native_command(build), cwd=root, stdout=subprocess.PIPE, text=True)
        if completed.returncode:
            print("\n".join(repro_hints(build, {})), file=sys.stderr)
            return _status(completed.returncode)
        executables = [message.get("executable") for message in map(json.loads, completed.stdout.splitlines())
                       if message.get("reason") == "compiler-artifact"
                       and message.get("target", {}).get("name") == row["binary"] and message.get("executable")]
        if not executables:
            print(f"Rust execution: companion {row['binary']} produced no executable", file=sys.stderr)
            return 1
        built = Path(executables[-1])
        (_, listing, _), _ = required_command(arguments)
        binaries = subprocess.run(
            crate_test.native_command([*listing[:listing.index("--message-format")], "--list-type", "binaries-only",
                                       *listing[listing.index("--message-format"):]]),
            cwd=root, stdout=subprocess.PIPE, text=True)
        if binaries.returncode:
            return _status(binaries.returncode)
        paths = [binary["binary-path"] for binary in json.loads(binaries.stdout).get("rust-binaries", {}).values()]
        for destination in companion_destinations(paths, built):
            shutil.copy2(built, destination)
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("mode", choices=("build", "run"), nargs="?")
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--evidence", type=Path)
    argv = sys.argv[1:]
    split = argv.index("--") if "--" in argv else len(argv)
    args, arguments = parser.parse_args(argv[:split]), argv[split + 1:]
    if args.self_test:
        from _strict_unittest import observed_runner
        return int(not observed_runner(verbosity=2).run(
            unittest.defaultTestLoader.loadTestsFromTestCase(QualifyTests)).wasSuccessful())
    if args.mode is None or not arguments or (args.mode == "run") != (args.evidence is not None):
        parser.error("use: build -- ARGS | run --evidence DIR -- ARGS | --self-test")
    try:
        if args.mode == "build":
            from crate_test import native_command
            build = required_command(arguments)[0][0]
            status = _status(subprocess.run(native_command(build), cwd=ROOT).returncode)
            if status:
                print("\n".join(repro_hints(build, {})), file=sys.stderr)
                return status
            return stage_companions(arguments)
        return run(arguments, args.evidence)
    except ValueError as error:
        print(f"Rust execution: {error}", file=sys.stderr)
        return 2


def junit(*cases: str, uuid: str = "run-1") -> str:
    """A nextest-shaped JUnit report; each case is `name` or `name|<child xml>`."""
    rows = "".join(f'<testcase name="{name}" classname="pkg">{child}</testcase>'
                   for name, _, child in (case.partition("|") for case in cases))
    return (f'<?xml version="1.0"?><testsuites name="nextest-run" uuid="{uuid}" tests="{len(cases)}">'
            f'<testsuite name="pkg">{rows}</testsuite></testsuites>')


def listing(*cases: str, ignored: tuple[str, ...] = ()) -> str:
    """A `nextest list --message-format json` document with one unrelated, filtered-out case."""
    rows = {name: {"ignored": name in ignored, "filter-match": {"status": "matches"}} for name in cases}
    rows["unrelated"] = {"ignored": True, "filter-match": {"status": "mismatch", "reason": "string"}}
    return json.dumps({"rust-suites": {"pkg": {"testcases": rows}}})


class QualifyTests(unittest.TestCase):
    def test_companion_is_staged_only_where_a_separate_build_directory_resolves_it(self) -> None:
        # S1 one build/target directory -> the uplifted companion is already the
        # profile-level artifact: no copy. S2 a separate build directory -> one
        # copy per distinct test profile directory, never per test binary.
        built = Path("/target/debug/hand-bin")
        self.assertEqual(companion_destinations(["/target/debug/deps/a-1", "/target/debug/deps/b-2"], built), [], "S1")
        self.assertEqual(
            companion_destinations(["/build/debug/deps/a-1", "/build/debug/deps/b-2", "/build/debug/examples/e"], built),
            [Path("/build/debug/hand-bin")], "S2")
        self.assertEqual(_selected_packages(["-p", "a", "--package=b", "-pc", "--", "-p", "d"]), {"a", "b", "c"})

    LISTED = listing("one", "two")
    PASSED = junit("one|<system-out>ok</system-out>", "two")

    def rejected(self, report: str, status: int = 0, required=("one",), listed: str = LISTED, **kw) -> list[str]:
        return qualify(listed, report, status, required, **kw)["errors"]

    def test_a_listed_run_with_every_required_case_passes(self) -> None:
        self.assertEqual(self.rejected(self.PASSED, run_log="Starting (run ID: run-1)"), [])

    def test_a_required_case_that_did_not_run_is_rejected(self) -> None:
        self.assertIn("required cases did not run: three", self.rejected(self.PASSED, required=("one", "three")))

    def test_a_skipped_or_ignored_required_case_is_rejected(self) -> None:
        self.assertIn("two: skipped", self.rejected(junit("one", "two|<skipped/>")))
        self.assertIn("selected tests are #[ignore]d: two",
                      self.rejected(junit("one"), listed=listing("one", "two", ignored=("two",))))
        self.assertEqual(self.rejected(junit("one", "two"), listed=listing("one", "two", ignored=("two",)),
                                       runs_ignored=True), [])

    def test_zero_selected_tests_are_rejected(self) -> None:
        self.assertIn("no test ran: the selection is empty", self.rejected(junit(), listed=listing(), required=()))

    def test_a_failed_case_is_rejected_even_when_a_pipe_reported_exit_zero(self) -> None:
        for verdict in ("failure", "error", "flakyFailure", "rerunFailure"):
            with self.subTest(verdict=verdict):
                self.assertIn(f"two: {verdict}", self.rejected(junit("one", f"two|<{verdict}/>"), status=0))
        self.assertIn("nextest exited with status 101", self.rejected(self.PASSED, status=101))

    def test_a_printed_fixture_skip_is_rejected_but_ordinary_words_are_not(self) -> None:
        for marker in ("SKIPPED PostgreSQL fixture: absent", "  skip: AWAKEN_TEST_DATABASE_URL unset",
                       "[skip] no NATS reachable", "Skipping live Worker: AWAKEN_K8S_E2E=1 is required"):
            with self.subTest(marker=marker):
                report = junit("one", f"two|<system-err>x\n{marker}\n</system-err>")
                self.assertIn("two printed a fixture-skip marker", self.rejected(report))
        for word in ("skipper owns a connection", "skipped_count=0", "diagnostic: SKIP is a label"):
            with self.subTest(word=word):
                self.assertEqual(self.rejected(junit("one", f"two|<system-out>{word}</system-out>")), [])

    def test_renamed_duplicated_or_unlisted_cases_are_rejected(self) -> None:
        for report in (junit("one", "renamed"), junit("one", "two", "two"), junit("one")):
            with self.subTest(report=report):
                self.assertTrue(any(e.startswith("nextest listed and ran") for e in self.rejected(report)))

    def test_a_stale_report_from_another_run_is_rejected(self) -> None:
        self.assertIn("the JUnit report does not belong to this run",
                      self.rejected(self.PASSED, run_log="Starting (run ID: run-2)"))

    def test_failing_cases_carry_their_binary_for_the_repro(self) -> None:
        report = junit("one|<failure/>", "two|<system-err>SKIPPED no fixture</system-err>").replace(
            'classname="pkg"', 'classname="pkg::it"', 1)
        self.assertEqual(qualify(listing("one", "two"), report, 0, ("one", "three"))["failing"],
                         {"one": "pkg::it", "two": "pkg", "three": None})

    def test_repro_hints_narrow_the_exact_selection_to_each_case(self) -> None:
        command = required_command(["-p", "pkg", "--lib", "tests::", "--", "--exact"])[0][2]
        environ = {"CARGO_TARGET_DIR": "/t", "AWAKEN_TEST_DATABASE_URL": "postgres://secret@h/db", "HOME": "/h"}
        self.assertEqual(repro_hints(command, {"tests::one": "pkg", "tests::gone": None}, environ), [
            "→ fix: reproduce tests::one: CARGO_TARGET_DIR=/t cargo nextest run --no-tests=fail --locked --profile "
            "required -p pkg --lib tests:: -E 'binary_id(=pkg) & test(=tests::one)' -- --exact "
            "(with the gate's AWAKEN_TEST_DATABASE_URL)",
            "→ fix: reproduce tests::gone: CARGO_TARGET_DIR=/t cargo nextest run --no-tests=fail --locked --profile "
            "required -p pkg --lib tests:: -E 'test(=tests::gone)' -- --exact (with the gate's AWAKEN_TEST_DATABASE_URL)"])
        self.assertNotIn("secret", "".join(repro_hints(command, {"tests::one": "pkg"}, environ)))
        filtered = required_command(["-p", "pkg", "-E", "test(a) | test(b)"])[0][2]
        self.assertEqual(repro_hints(filtered, {"a": "pkg"}, {}),
                         ["→ fix: reproduce this selection: " + shlex.join(filtered)])
        self.assertEqual(len(repro_hints(command, {f"c{n}": "pkg" for n in range(12)}, {})), 11)

    def test_captured_output_is_returned_for_live_fixture_witnesses(self) -> None:
        self.assertEqual(qualify(self.LISTED, self.PASSED, 0)["output"], "ok")

    def test_projection_keeps_the_selection_and_moves_runner_options(self) -> None:
        (build, listed, command), required = required_command(
            ["-p", "pkg", "--lib", "tests::", "--require-case=tests::one", "--", "--exact", "--test-threads=1"])
        self.assertEqual(required, ["tests::one"])
        selection = ["--locked", "--profile", PROFILE, "-p", "pkg", "--lib", "tests::"]
        self.assertEqual(build, ["cargo", "nextest", "run", "--no-run", *selection, "--", "--exact"])
        self.assertEqual(listed, ["cargo", "nextest", "list", "--message-format", "json", "--run-ignored", "all",
                                  *selection, "--", "--exact"])
        self.assertEqual(command, ["cargo", "nextest", "run", "--no-tests=fail", "--test-threads", "1",
                                   *selection, "--", "--exact"])
        self.assertNotIn("--run-ignored", required_command(["-p", "pkg", "--", "--ignored"])[0][1])
        for refused in (["--", "--nocapture"], ["--no-capture"], ["--retries=2"], ["-P", "ci"], ["--require-case="],
                        ["--", "--exact", "--skip", "child"]):
            with self.subTest(refused=refused), self.assertRaises(ValueError):
                required_command(["-p", "pkg", *refused])

    def test_reports_come_from_the_workspace_store_not_the_cargo_target_dir(self) -> None:
        import tempfile
        from unittest import mock
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            with mock.patch.dict(os.environ, {"CARGO_TARGET_DIR": str(root / "private-target")}):
                self.assertEqual(nextest_store(root), root / "target" / "nextest")
                (root / ".config").mkdir()
                (root / ".config" / "nextest.toml").write_text('[store]\ndir = "out/nt"\n', encoding="utf-8")
                self.assertEqual(nextest_store(root), root / "out" / "nt")

    def run_fixture(self, status: int, digests: list[str], *, transfer: str | None = None) -> tuple[int, dict]:
        """Drive run() with nextest replaced by a writer of its two reports; nothing is built."""
        import errno
        import tempfile
        from unittest import mock
        import crate_test
        import rust_test_plan

        def nextest(command, stdout, **_):
            if command[2] == "list":
                stdout.write(listing("one"))
            else:
                report.parent.mkdir(parents=True, exist_ok=True)
                report.write_text(junit("one"), encoding="utf-8")
                stdout.write("Nextest run ID run-1 with nextest profile: required\n")
            stdout.flush()
            return subprocess.CompletedProcess(command, status)
        with tempfile.TemporaryDirectory() as directory:
            # A private CARGO_TARGET_DIR holds no report: nextest writes to the workspace store.
            target, evidence = Path(directory) / "private-target", Path(directory) / "evidence"
            store = Path(directory) / "workspace" / "target" / "nextest"
            report = store / PROFILE / "junit.xml"
            evidence.mkdir()
            snapshots = iter(digests)
            original_rename, original_replace = os.rename, os.replace
            original_copyfile = shutil.copyfile

            def rename_boundary(operation):
                def rename(source, destination, *args, **kwargs):
                    if transfer in ("cross-device", "copy-error") and Path(source) == report and Path(destination) == evidence / "junit.xml":
                        raise OSError(errno.EXDEV, "controlled cross-device report transfer")
                    return operation(source, destination, *args, **kwargs)
                return rename

            def copy_report(source, destination, *args, **kwargs):
                if transfer == "copy-error" and Path(source) == report and Path(destination) == evidence / "junit.xml":
                    raise OSError(errno.EIO, "controlled report copy failure")
                return original_copyfile(source, destination, *args, **kwargs)

            with mock.patch.object(os, "rename", side_effect=rename_boundary(original_rename)), \
                    mock.patch.object(os, "replace", side_effect=rename_boundary(original_replace)), \
                    mock.patch.object(shutil, "copyfile", side_effect=copy_report), \
                    mock.patch.dict(os.environ, {"CARGO_TARGET_DIR": str(target)}), \
                    mock.patch.dict(globals(), nextest_store=lambda root: store), \
                    mock.patch.object(subprocess, "run", side_effect=nextest), \
                    mock.patch.object(crate_test, "native_command", side_effect=lambda command: command), \
                    mock.patch.object(rust_test_plan, "working_subject", return_value=("a", {"revision": b"r"})), \
                    mock.patch.object(rust_test_plan, "source_snapshot", side_effect=lambda: (next(snapshots), b"")):
                code = run(["-p", "pkg", "--require-case=one"], evidence)
            if transfer == "copy-error":
                self.assertTrue(report.is_file(), "failed transfer retains the current source report")
                self.assertFalse((evidence / "junit.xml").exists())
            elif transfer is not None and status == 0:
                self.assertTrue(report.is_file(), "copying evidence retains the current workspace report")
                self.assertEqual((evidence / "junit.xml").read_bytes(), junit("one").encode())
            return code, json.loads((evidence / "results.json").read_text(encoding="utf-8"))

    def test_cross_device_report_transfer_preserves_qualification_and_refuses_copy_failure(self) -> None:
        # Causes: nextest wrote this run's exact report; C1 same device,
        # C2 OS rename/replace reports EXDEV, C3 the actual report copy fails.
        # R1=C1 => copy exact bytes/run ID and qualify, retaining the source;
        # R2=C2+!C3 => the same result: the canonical copy owner never renames.
        # R3=C2+C3 => retain source and finalize the receipt failed/nonzero.
        # Fault both OS rename entry points so a rename-dependent implementation
        # cannot evade R2. Inject C3 at the actual public copyfile boundary,
        # before platform-specific copying, while other files use that same
        # original copy function. The retired move path supplies no evidence.
        # Legacy callers keep transfer=None: their existing outer copyfile fault
        # owns success/failure, so this helper must not impose a successful-copy
        # postcondition on Main's deliberate archive-full cell.
        for transfer in ("same", "cross-device"):
            with self.subTest(transfer=transfer):
                code, receipt = self.run_fixture(0, ["a"], transfer=transfer)
                self.assertEqual((code, receipt["status"], receipt["selected_cases"]), (0, "passed", ["one"]))
                self.assertEqual(receipt["errors"], [])
        code, receipt = self.run_fixture(0, ["a"], transfer="copy-error")
        self.assertEqual((code, receipt["status"], receipt["command_exit_code"]), (1, "failed", 0))
        self.assertTrue(any("controlled report copy failure" in error for error in receipt["errors"]))

    def test_a_source_change_during_the_run_is_rejected_and_nextest_status_is_kept(self) -> None:
        self.assertEqual(self.run_fixture(0, ["a"])[1]["status"], "passed")
        code, receipt = self.run_fixture(0, ["b"])
        self.assertEqual((code, receipt["status"], receipt["source_unchanged"]), (1, "failed", False))
        self.assertIn("source changed during the required run", receipt["errors"])
        self.assertEqual(self.run_fixture(23, ["a"])[0], 23)
        from unittest import mock
        # R1 workspace report and evidence can live on different filesystems:
        # rename would raise EXDEV, while the original strict qualification
        # must still consume the same run's copied list/JUnit evidence.
        with mock.patch.object(Path, "replace", side_effect=OSError(18, "cross-device fixture")):
            self.assertEqual(self.run_fixture(0, ["a"])[1]["status"], "passed")
        # R2 archive failure after nextest success -> Failed, never Passed;
        # R3 the same failure after nextest failure retains its original code.
        for status in (0, 23):
            with mock.patch.object(shutil, "copyfile", side_effect=OSError(28, "archive fixture full")):
                code, receipt = self.run_fixture(status, ["a"])
            self.assertEqual((code, receipt["status"]), (status or 1, "failed"))
            self.assertIn("archive fixture full", receipt["errors"][0])

    def test_execution_inputs_refuse_partial_or_malformed_fixture_identity(self) -> None:
        from unittest import mock
        for values in ({"AWAKEN_TEST_FIXTURE_KIND": "postgres"}, {"AWAKEN_CRASH_BACKEND": "mysql"},
                       {"AWAKEN_TEST_FIXTURE_KIND": "redis", "AWAKEN_TEST_FIXTURE_OWNER": "o"}):
            with self.subTest(values=values), mock.patch.dict(os.environ, values, clear=True), \
                    self.assertRaises(ValueError):
                execution_inputs()


if __name__ == "__main__":
    raise SystemExit(main())
