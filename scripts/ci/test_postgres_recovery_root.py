#!/usr/bin/env python3
"""Exercise the recovery drill's real admission before any Docker effect."""

import os
import json
import re
import contextlib
import io
from pathlib import Path
import shutil
import shlex
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
import _strict_unittest as strict_unittest
from _native_shell import bash_executable
import service_test_plan


DRILL = Path(__file__).resolve().with_name("postgres_recovery_drill.sh")
DEADLINE = DRILL.with_name("deadline.py")
# pg_tests.sh honours these caller overrides (`${NAME:-default}`). Each fixture
# run judges pg_tests.sh's own defaults and the values the test sets, never the
# caller's: a land run exporting AWAKEN_CI_OBJECT_IMAGE skipped the image build
# the startup table asserts. Derived from the script, so a new override is
# isolated the day it is added.
CALLER_OVERRIDES = frozenset(re.findall(r"\$\{([A-Z_][A-Z0-9_]*):-",
                                        DRILL.with_name("pg_tests.sh").read_text(encoding="utf-8")))


def caller_environment():
    """The caller's environment without any pg_tests.sh override."""
    return {name: value for name, value in os.environ.items() if name not in CALLER_OVERRIDES}


def directory_alias(alias, target):
    if os.name == "nt":
        # Git Bash recognizes directory junctions as links (-L). Unlike
        # symbolic links they require no Windows symlink privilege, while
        # preserving both physical-parent admission and linked-leaf refusal.
        import _winapi
        _winapi.CreateJunction(str(target), str(alias))
    else:
        alias.symlink_to(target, target_is_directory=True)


def invoke_fixture(command, **kwargs):
    # Setup/diagnostics are not subsecond startup SLOs. One shared deadline
    # bounds the complete fixture and cleans its process group on timeout;
    # subprocess's longer watchdog diagnoses a failure in that same owner.
    # Git Bash emits UTF-8 even when Windows uses a legacy code page.
    if kwargs.get("text"):
        kwargs.setdefault("encoding", "utf-8")
    return subprocess.run([sys.executable, str(DEADLINE), "60", "--", *command],
                          timeout=75, **kwargs)


def fixture_environment(binary):
    observer = binary / "fixture-resource-observer"
    values = {}
    if os.name == "nt":
        from _native_test_launcher import native_fixture_launcher
        # Native Python cannot execute a shebang fixture. Both commands enter
        # the same private dispatcher; never fall through to a real Docker.
        observer = observer.with_suffix(".exe")
        for executable in (binary / "docker.exe", binary / "python3.exe", observer):
            shutil.copyfile(native_fixture_launcher(), executable)
        values.update(AWAKEN_FIXTURE_PROGRAM=sys.executable,
                      AWAKEN_FIXTURE_SCRIPT=str(binary / "docker"))
    values["AWAKEN_HOST_ADMISSION"] = str(observer)
    values["AWAKEN_TEST_DOCKER_STATE"] = str(binary / "docker-state.json")
    # The fixture gate is its own observed run under the fixture directory, never
    # a child of the gate running this test: its deliberate 75 (P18) used to be
    # recorded in that real run's refusals.jsonl and counted by dx.
    values.update(AWAKEN_BUILD_RUN_DIRECTORY="", AWAKEN_BUILD_RUN_ID="", AWAKEN_BUILD_INVOCATION_ID="",
                  AWAKEN_BUILD_OBSERVATIONS=str(binary / "observations"))
    return values


def recovery_root_argument(value):
    if os.name != "nt" or not str(value):
        return str(value)
    # The real producer exports a Bash path, not a native Windows path. Keep
    # traversal components lexical so the negative partition stays meaningful.
    return subprocess.check_output(
        [bash_executable(), "-c", 'cygpath -u -- "$1"', "fixture-path", str(value)],
        text=True, encoding="utf-8", timeout=15,
    ).strip()


def write_startup_docker(path):
    """One fake Docker boundary for real producer startup and cleanup tests."""
    path.write_text(f"#!{sys.executable}\n" + '''import hashlib, json, os, subprocess, sys
from pathlib import Path
args = sys.argv[1:]
if args and (args[0] == "-c" or args[0].endswith(".py")):
    # This producer test mocks its storage/container substrate. Keep capacity
    # eligible through the explicit fixture observer, rather than making an
    # empty fake Docker test depend on the host's real free disk. Real gates
    # still execute their unchanged disk threshold through the real Python.
    if Path(args[0]).name == "gate_tools.py" and args[1:2] == ["disk"]:
        args = [args[0], "resources", "--profile", "cargo"]
    # Windows CRT execv does not quote whitespace-bearing argv. Enter Python
    # through subprocess so -c code, spaces, and quotes remain single arguments.
    sys.exit(subprocess.run([sys.executable, *args]).returncode)
if "--profile" in args:
    eligible = os.environ.get("AWAKEN_TEST_REFUSE_RESOURCES") != "1"
    print(json.dumps({"schema_version": 1, "profile": "cargo", "eligible": eligible,
                      "problems": [] if eligible else ["fixture pressure"]}))
    sys.exit(0 if eligible else 75)
mode = os.environ.get("AWAKEN_TEST_STARTUP_FAILURE", "create")
if report := os.environ.get("AWAKEN_TEST_DOCKER_CALLS"):
    with open(report, "a") as out:
        out.write(json.dumps(args) + "\\n")
state_path = Path(os.environ.get("AWAKEN_TEST_DOCKER_STATE", str(Path(__file__).with_name("docker-state.json"))))
state = json.loads(state_path.read_text()) if state_path.exists() else {"containers": {}, "volumes": {}}
if args[0] == "info":
    sys.exit(0)
if args[0] == "ps":
    if mode == "cleanup-discover":
        sys.exit(23)
    owner = next((arg.removeprefix("label=io.awaken.ci.postgres-run=")
                  for arg in args if arg.startswith("label=io.awaken.ci.postgres-run=")), None)
    for identifier, item in state["containers"].items():
        if owner is None or item["owner"] == owner:
            print(identifier)
    sys.exit(0)
if args[0] == "rm":
    if mode == "cleanup-remove":
        sys.exit(31)
    result = 0
    for selected in (arg for arg in args[1:] if not arg.startswith("-")):
        identifier = next((key for key, item in state["containers"].items()
                           if selected in (key, item["name"])), None)
        if identifier is None:
            result = 1
            continue
        state["containers"].pop(identifier)
        if "--volumes" in args or "-v" in args:
            state["volumes"] = {key: item for key, item in state["volumes"].items()
                                if item["container"] != identifier or not item["anonymous"]}
    state_path.write_text(json.dumps(state))
    sys.exit(result)
if args[:2] == ["image", "inspect"]:
    # The gate's tool precheck asks this before any phase runs. Answer it
    # decisively: a probe that neither confirms nor denies the image is
    # undecidable, and an undecidable probe now refuses the gate outright --
    # correctly, but it would refuse before these startup phases could run.
    # The object-image modes make the pinned object-store images absent.
    if mode.startswith("object-image") and any(a.startswith("awaken-ci-") for a in args):
        print("Error: No such image: " + args[-1], file=sys.stderr)
        sys.exit(1)
    print("[]")
    sys.exit(0)
if args[0] == "build":
    sys.exit(0 if mode == "object-image-build" else 9)
if args[0] == "run":
    name = args[args.index("--name") + 1]
    owner = next(arg.removeprefix("io.awaken.ci.postgres-run=")
                 for arg in args if arg.startswith("io.awaken.ci.postgres-run="))
    identifier = hashlib.sha256(name.encode()).hexdigest()
    state["containers"][identifier] = {"name": name, "owner": owner}
    mount = next((value for value in args if value.endswith(":/recovery-base")), None)
    if mount is not None:
        state["volumes"]["data-" + identifier] = {"container": identifier, "anonymous": True}
    state_path.write_text(json.dumps(state))
    if mount is None:
        sys.exit(73 if mode in ("object-create", "object-image-build") else 0)
    base = Path(mount.removesuffix(":/recovery-base"))
    if report := os.environ.get("AWAKEN_TEST_ALLOCATION"):
        Path(report).write_text(json.dumps({
            "root": str(base.parent), "base": base.is_dir(),
            "wal": (base.parent / "wal").is_dir(),
        }))
    sys.exit(73 if mode == "create" else 0)
if args[0] == "port":
    print("invalid" if mode == "port" else "127.0.0.1:49152")
    sys.exit(0)
if args[0] == "exec":
    sys.exit(0 if mode == "object-create" or mode.startswith("object-image") else 1)
if args[0] in ("inspect", "logs"):
    print("fixture " + args[0])
    sys.exit(79 if mode == "create" else 0)
sys.exit(73)
''')
    path.chmod(0o755)
    python = path.with_name("python3")
    python.write_text("#!/usr/bin/env bash\nexec "
                      + shlex.quote(sys.executable.replace("\\", "/")) + " "
                      + shlex.quote(str(path).replace("\\", "/")) + ' "$@"\n')
    python.chmod(0o755)
    observer = path.with_name("fixture-resource-observer")
    observer.write_text('#!/bin/sh\nprintf \'%s\\n\' \'{"schema_version":1,"profile":"cargo","eligible":true,"problems":[]}\'\n')
    observer.chmod(0o755)


class RecoveryRootTests(unittest.TestCase):
    def test_fixture_python_preserves_native_argument_boundaries(self):
        # The same PATH dispatcher used by the producer must preserve Python's
        # entire -c program and its whitespace/quote-bearing positional values.
        with tempfile.TemporaryDirectory(prefix="awaken-pg-python-argv-") as tmp:
            binary = Path(tmp).resolve()
            write_startup_docker(binary / "docker")
            environment = dict(caller_environment(), **fixture_environment(binary),
                               PATH=f"{binary}{os.pathsep}{os.environ['PATH']}")
            arguments = ["space value", 'embedded "quote"', "trailing\\"]
            result = invoke_fixture(
                [bash_executable(), "-c", 'python3 -c "$1" "${@:2}"', "fixture-python",
                 "import json, sys; print(json.dumps(sys.argv[1:]))", *arguments],
                env=environment, text=True, capture_output=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(json.loads(result.stdout), arguments)

    def test_producer_allocates_and_cleans_only_its_own_directory(self):
        # P1 absolute/trailing-slash/symlink TMPDIR x failed Docker startup (75):
        # the real pg_tests producer allocates base+wal under that physical
        # parent and removes only this new root. An inherited caller-owned
        # AWAKEN_RECOVERY_ROOT must remain byte-for-byte untouched (P2).
        with tempfile.TemporaryDirectory(prefix="awaken-recovery-producer-test-") as tmp:
            fixture = Path(tmp).resolve()
            parent = fixture / "configured parent"
            parent.mkdir()
            alias = fixture / "parent-alias"
            directory_alias(alias, parent)
            caller = fixture / "caller-owned"
            caller.mkdir()
            (caller / "sentinel").write_bytes(b"preserved")
            binary = fixture / "bin"
            binary.mkdir()
            report = fixture / "allocation.json"
            docker = binary / "docker"
            write_startup_docker(docker)
            fixture_values = fixture_environment(binary)
            for selected in (parent, f"{parent}///", alias):
                with self.subTest(rule="P1/P2", parent=str(selected)):
                    report.unlink(missing_ok=True)
                    result = invoke_fixture(
                        [bash_executable(), str(DRILL.with_name("pg_tests.sh")), "--require-docker"],
                        env=dict(caller_environment(), TMPDIR=str(selected),
                                 **fixture_values,
                                 PATH=f"{binary}{os.pathsep}{os.environ['PATH']}",
                                 CARGO_TARGET_DIR=str(fixture / "target"),
                                 AWAKEN_ADMISSION_PROFILE="cargo",
                                 AWAKEN_RECOVERY_ROOT=str(caller),
                                 AWAKEN_TEST_ALLOCATION=str(report)),
                        text=True, capture_output=True,
                    )
                    self.assertEqual(result.returncode, 75, result.stderr)
                    self.assertIn("Docker could not create", result.stderr)
                    allocated = json.loads(report.read_text())
                    self.assertTrue(allocated["base"] and allocated["wal"])
                    path = Path(allocated["root"])
                    self.assertEqual(path.parent, parent)
                    self.assertFalse(path.exists(), "P1 cleanup after failed startup")
                    self.assertEqual((caller / "sentinel").read_bytes(), b"preserved")
                    state = json.loads(Path(fixture_values["AWAKEN_TEST_DOCKER_STATE"]).read_text())
                    self.assertEqual(state, {"containers": {}, "volumes": {}}, "P1 anonymous data volume removed")

    def test_startup_failures_report_phases_and_diagnose_before_cleanup(self):
        # Cause/effect table: C1 create fails (possibly accepted remotely), C2
        # port response malformed, C3 final TCP readiness never arrives; C4
        # diagnostics also fail. Effects: E1 exit 75 (substrate unavailable, so
        # check-all and land.py rerun later and eject no lane; C4 never turns it
        # into another status); E2 trace the
        # exact failed phase/status even when output was suppressed; E3 inspect
        # and logs precede cleanup, only for the attempted container; E4 C4 never
        # masks C1. P13=C1+C4, P14=C2, P15=C3 => E1-E3 (and E4 for P13).
        # P16: C5 object creation fails after PG is ready => diagnose both exact
        # attempted containers before cleanup. C6 host image storage is shared
        # => E5 MinIO requests its own 4 GiB tmpfs instead of inheriting host free
        # capacity. Assert the real Docker invocation, not a parallel config.
        # This fixture is deliberately volatile; MinIO power-loss persistence
        # is outside this PG PITR and S3 copy/restore test's evidence boundary.
        # No cargo or real Docker is run; invoke the canonical producer itself.
        # P17 startup and diagnostics keep the producer's normal 30s operation
        # limit; only the intentionally never-ready poll uses a 1s budget.
        # Ambient host capacity is a separate cause, fixed eligible by this
        # fixture; it cannot impersonate one of the four startup failures.
        with tempfile.TemporaryDirectory(prefix="awaken-pg-diagnostics-") as tmp:
            fixture = Path(tmp).resolve()
            binary = fixture / "bin"
            binary.mkdir()
            write_startup_docker(binary / "docker")
            fixture_values = fixture_environment(binary)
            state_path = Path(fixture_values["AWAKEN_TEST_DOCKER_STATE"])
            foreign_id = "f" * 64
            foreign = {"containers": {foreign_id: {"name": "foreign-fixture", "owner": "2" * 32}},
                       "volumes": {"foreign-data": {"container": foreign_id, "anonymous": True}}}
            calls = fixture / "calls.jsonl"
            for mode, phase, status in (("create", "postgres-create", 73),
                                        ("port", "postgres-port", 0),
                                        ("ready", "postgres-ready", 1),
                                        ("object-create", "object-create", 73),
                                        ("object-image-build", "object-create", 73),
                                        ("object-image-fail", "object-image-build-minio", 9)):
                with self.subTest(mode=mode):
                    calls.unlink(missing_ok=True)
                    state_path.write_text(json.dumps(foreign))
                    result = invoke_fixture(
                        [bash_executable(), str(DRILL.with_name("pg_tests.sh")), "--require-docker"],
                        env=dict(caller_environment(), TMPDIR=str(fixture),
                                 **fixture_values,
                                 PATH=f"{binary}{os.pathsep}{os.environ['PATH']}",
                                 CARGO_TARGET_DIR=str(fixture / "target"),
                                 AWAKEN_ADMISSION_PROFILE="cargo",
                                 AWAKEN_TEST_STARTUP_FAILURE=mode,
                                 AWAKEN_TEST_DOCKER_CALLS=str(calls),
                                 AWAKEN_PG_READY_TIMEOUT_SECONDS="1",
                                 AWAKEN_PG_OPERATION_TIMEOUT_SECONDS="30"),
                        text=True, capture_output=True,
                    )
                    self.assertEqual(result.returncode, 75, result.stderr)
                    self.assertIn("PostgreSQL substrate unavailable on this host; exiting 75",
                                  result.stderr)
                    self.assertIn(f"stage={phase} event=start", result.stderr)
                    self.assertIn(f"stage={phase} event=finish status={status}", result.stderr)
                    commands = [json.loads(line) for line in calls.read_text().splitlines()]
                    verbs = [command[0] for command in commands]
                    self.assertLess(verbs.index("inspect"), verbs.index("rm"))
                    self.assertLess(verbs.index("logs"), verbs.index("rm"))
                    removals = [c for c in commands if c[0] == "rm"]
                    self.assertTrue(all("--volumes" in command for command in removals))
                    self.assertEqual(json.loads(state_path.read_text()), foreign,
                                     "owned containers/data removed; foreign container/data retained")
                    creations = [c for c in commands if c[0] == "run"]
                    created = {c[c.index("--name") + 1] for c in creations}
                    for verb in ("inspect", "logs"):
                        diagnosed = {c[-1] for c in commands if c[0] == verb}
                        self.assertEqual(diagnosed, created, "P13-P16 exact attempted containers")
                    builds = [c for c in commands if c[0] == "build"]
                    if mode.startswith("object-image"):
                        # P19 an absent pinned image is built from its recipe on the
                        # host network; a failed build is the host's (75), not a lane's.
                        expected = [("awaken-ci-minio:release-2024-12-18-88182336ab57",
                                     "scripts/ci/fixtures/object-store/minio.Dockerfile"),
                                    ("awaken-ci-mc:release-2024-11-21-0312010a9d0a",
                                     "scripts/ci/fixtures/object-store/mc.Dockerfile")]
                        # A failed server build stops before the client is built.
                        expected = expected[:1] if mode == "object-image-fail" else expected
                        self.assertEqual([(c[c.index("--tag") + 1], c[c.index("--file") + 1])
                                          for c in builds], expected, "P19 builds")
                        self.assertTrue(all(c[c.index("--network") + 1] == "host" for c in builds))
                        if mode == "object-image-fail":
                            self.assertIn("could not build awaken-ci-minio", result.stderr)
                            self.assertEqual(len(creations), 1, "P19 no object store without its image")
                    else:
                        self.assertEqual(builds, [], "a present pinned image is not rebuilt")
                    if mode in ("object-create", "object-image-build"):
                        self.assertEqual(len(creations), 2, "P16 PG then MinIO")
                        self.assertEqual(creations[1][creations[1].index("--tmpfs") + 1],
                                         "/data:rw,nosuid,nodev,noexec,size=4g", "P16/E5")
                    self.assertNotIn("Config.Env", result.stderr)
                    self.assertFalse(list(fixture.glob("awaken-pg-recovery.*")))

            # P18 a valid host observation explicitly refuses resources -> exact
            # 75, no container creation/allocation. Unlike P13-P16 this fails
            # before a substrate exists, so diagnostics/cleanup cannot mask it.
            observer = binary / "fixture-resource-observer"
            observer.write_text('#!/bin/sh\nprintf \'%s\\n\' \'{"schema_version":1,"profile":"cargo","eligible":false,"problems":["fixture pressure"]}\'\nexit 75\n')
            calls.unlink(missing_ok=True)
            result = invoke_fixture(
                [bash_executable(), str(DRILL.with_name("pg_tests.sh")), "--require-docker"],
                env=dict(caller_environment(), TMPDIR=str(fixture),
                         **fixture_values,
                         PATH=f"{binary}{os.pathsep}{os.environ['PATH']}",
                         CARGO_TARGET_DIR=str(fixture / "target"),
                         AWAKEN_TEST_REFUSE_RESOURCES="1", AWAKEN_ADMISSION_PROFILE="cargo",
                         AWAKEN_TEST_DOCKER_CALLS=str(calls)),
                text=True, capture_output=True,
            )
            self.assertEqual(result.returncode, 75, result.stdout + result.stderr)
            commands = [json.loads(line) for line in calls.read_text().splitlines()]
            self.assertFalse(any(command[0] in ("run", "rm", "exec") for command in commands))
            self.assertFalse(list(fixture.glob("awaken-pg-recovery.*")))

    def test_caller_overrides_never_reach_a_fixture_gate(self):
        # P20 a caller exporting every pg_tests.sh override (an object-image
        # mirror, a port, a database URL, short budgets) leaves the startup
        # table exactly as pg_tests.sh's own defaults decide it.
        self.assertTrue({"AWAKEN_CI_OBJECT_IMAGE", "AWAKEN_CI_OBJECT_CLIENT_IMAGE",
                         "AWAKEN_TEST_DATABASE_URL"} <= CALLER_OVERRIDES, CALLER_OVERRIDES)
        with mock.patch.dict(os.environ, {name: "1" for name in CALLER_OVERRIDES}):
            self.assertFalse(CALLER_OVERRIDES & caller_environment().keys())
            self.test_startup_failures_report_phases_and_diagnose_before_cleanup()

    def test_cleanup_failure_retains_resources_and_original_failure(self):
        # C7 discovery fails or C8 removal fails after a real producer readiness
        # failure. E6 preserve the original 75, expose 23/31 in its cleanup phase,
        # and retain the uncertain container/anonymous volume/recovery root.
        # Every Docker effect is simulated; parent disk capacity is fixed by the
        # same fixture observer, never borrowed from the executing workstation.
        for mode, phase, status in (("cleanup-discover", "cleanup-discover", 23),
                                    ("cleanup-remove", "cleanup-remove", 31)):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory(prefix="awaken-pg-cleanup-failure-") as tmp:
                fixture = Path(tmp).resolve()
                binary = fixture / "bin"
                binary.mkdir()
                write_startup_docker(binary / "docker")
                values = fixture_environment(binary)
                allocation = fixture / "allocation.json"
                result = invoke_fixture(
                    [bash_executable(), str(DRILL.with_name("pg_tests.sh")), "--require-docker"],
                    env=dict(caller_environment(), TMPDIR=str(fixture), **values,
                             PATH=f"{binary}{os.pathsep}{os.environ['PATH']}",
                             CARGO_TARGET_DIR=str(fixture / "target"), AWAKEN_ADMISSION_PROFILE="cargo",
                             AWAKEN_TEST_STARTUP_FAILURE=mode, AWAKEN_TEST_ALLOCATION=str(allocation),
                             AWAKEN_PG_READY_TIMEOUT_SECONDS="1", AWAKEN_PG_OPERATION_TIMEOUT_SECONDS="30"),
                    text=True, capture_output=True,
                )
                self.assertEqual(result.returncode, 75, result.stdout + result.stderr)
                self.assertIn("stage=postgres-ready event=finish status=1", result.stderr)
                self.assertIn(f"stage={phase} event=finish status={status}", result.stderr)
                self.assertIn("retaining its owned recovery directory", result.stderr)
                state = json.loads(Path(values["AWAKEN_TEST_DOCKER_STATE"]).read_text())
                self.assertEqual(len(state["containers"]), 1)
                self.assertEqual(len(state["volumes"]), 1)
                self.assertTrue(Path(json.loads(allocation.read_text())["root"]).is_dir())

    def test_configured_parent_and_exact_owned_leaf_control_admission(self):
        # Causes: C1 the selected TMPDIR (absolute, trailing slash, relative or
        # symlink alias); C2 an exact six-ASCII-alphanumeric allocation leaf;
        # C3 a direct root with direct base/wal directories. Effects: E1 admit
        # only C1+C2+C3 and propagate the first Docker failure; E2 otherwise
        # reject before writing content or invoking Docker. The fixture owns
        # every directory; no actual Docker operation runs in this unit test.
        # Decision table: R1 all C1 representations x C2+C3 => E1; R2 each
        # malformed/outside/descendant leaf => E2; R3 absent or symlinked root,
        # base or wal => E2. A six-character traversal suffix is deliberately
        # included: shell case '?' matches '/' and is not a safe leaf grammar.
        with tempfile.TemporaryDirectory(prefix="awaken-recovery-root-test-") as tmp:
            fixture = Path(tmp).resolve()
            parent = fixture / "configured parent"
            parent.mkdir()
            alias = fixture / "parent-alias"
            directory_alias(alias, parent)
            binary = fixture / "bin"
            binary.mkdir()
            docker = binary / "docker"
            docker.write_text(
                '#!/bin/sh\nprintf "called\\n" >> "$AWAKEN_TEST_DOCKER_CALLS"\nexit 73\n'
            )
            docker.chmod(0o755)
            calls = fixture / "docker-calls"
            owned = parent / "awaken-pg-recovery.A1b2C3"
            owned.mkdir()
            for leaf in ("base", "wal"):
                (owned / leaf).mkdir()

            def invoke(root, selected_parent):
                calls.unlink(missing_ok=True)
                env = dict(
                    os.environ,
                    PATH=f"{binary}{os.pathsep}{os.environ['PATH']}",
                    TMPDIR=str(selected_parent),
                    AWAKEN_RECOVERY_ROOT=recovery_root_argument(root),
                    AWAKEN_TEST_DOCKER_CALLS=str(calls),
                )
                return invoke_fixture(
                    [bash_executable(), str(DRILL), "fixture-pg", "fixture-objects", "fixture-image"],
                    cwd=fixture, env=env, text=True, capture_output=True,
                )

            for selected_parent in (parent, f"{parent}/", "configured parent", alias):
                with self.subTest(rule="R1", parent=str(selected_parent)):
                    result = invoke(owned, selected_parent)
                    self.assertEqual(result.returncode, 73, result.stderr)
                    self.assertTrue(calls.exists(), "R1 admitted actual Docker boundary")
                    (owned / "content-before-target.txt").unlink()

            outside = fixture / "awaken-pg-recovery.A1b2C3"
            malformed = [
                parent / "awaken-pg-recovery.short",
                parent / "awaken-pg-recovery.toolong",
                parent / "awaken-pg-recovery.A1b2C_",
                owned / "child",
                outside,
                parent,
            ]
            for root in malformed:
                root.mkdir(exist_ok=True)
                for leaf in ("base", "wal"):
                    (root / leaf).mkdir(exist_ok=True)
            # Keep the lexical traversal in the input; every target is still
            # inside our private fixture, even if a broken guard accepts it.
            (parent / "awaken-pg-recovery.A").mkdir()
            traversal = f"{parent}/awaken-pg-recovery.A/../."
            for root in [*malformed, traversal, "", parent / "awaken-pg-recovery.Absent"]:
                with self.subTest(rule="R2", root=str(root)):
                    result = invoke(root, parent)
                    self.assertEqual(result.returncode, 2, result.stderr)
                    self.assertFalse(calls.exists(), "R2 no Docker effects")

            for leaf in (None, "base", "wal"):
                path = owned if leaf is None else owned / leaf
                retained = path.with_name(path.name + "-retained")
                path.rename(retained)
                for symlink in (False, True):
                    if symlink:
                        directory_alias(path, retained)
                    try:
                        with self.subTest(rule="R3", leaf=leaf, symlink=symlink):
                            result = invoke(owned, parent)
                            self.assertEqual(result.returncode, 2, result.stderr)
                            self.assertFalse(calls.exists(), "R3 no Docker effects")
                            self.assertFalse((retained / "content-before-target.txt").exists())
                    finally:
                        # A killed mutant may have crossed the boundary. Keep
                        # that assertion as the failure, never a later fixture
                        # rename error, and clean only our private fixture.
                        if path.is_symlink():
                            path.unlink()
                        elif os.name == "nt" and path.is_junction():
                            path.rmdir()
                        (retained / "content-before-target.txt").unlink(missing_ok=True)
                        (owned / "content-before-target.txt").unlink(missing_ok=True)
                retained.rename(path)



@unittest.skipIf(os.name == "nt", service_test_plan.TRACE_UNIX_ONLY)
class OwnedFocusedGateTests(unittest.TestCase):
    # These cases reuse the ORIGINAL real-shell/table trace with its stand-in
    # leaf tools. They qualify routing, ownership and result composition only;
    # neither the trace nor its successful leaves are real PG/Rust execution.
    SELECTORS = {
        "--critical": "critical_durability_evidence",
        "--storage-observations": "storage_observation_evidence",
    }

    def trace(self, arguments, *, phase_status=0, cleanup_status=0,
              caller_url=True, setup_failure=None):
        owned = "--require-docker" in arguments
        # Inject an outcome at the existing bounded leaf seam, not at CLI,
        # dispatch, fixture setup or cleanup. Assert endpoint ORIGIN without
        # printing a URL/credential. An inherited caller URL cannot satisfy an
        # explicit owned request, while a borrowed request keeps its exact URL.
        marker = 'log "$@"; exit 0; }\n'
        self.assertEqual(service_test_plan.LOG.count(marker), 1)
        endpoint_check = (
            '[[ "${AWAKEN_TEST_DATABASE_URL:-}" == postgres://*@127.0.0.1:55432/awaken ]]'
            if owned else '[ "${AWAKEN_TEST_DATABASE_URL:-}" = postgres://fixture ]'
        )
        leaf = (
            'log "$@"; if [ -n "${AWAKEN_SERVICE_SUITE:-}" ]; then\n'
            '  [ "${AWAKEN_TEST_REQUIRE_POSTGRES:-}" = 1 ] || exit 86\n'
            f'  {endpoint_check} || exit 87\n'
            f'  exit {phase_status}\n'
            'fi; exit 0; }\n'
        )
        log = service_test_plan.LOG.replace(marker, leaf, 1)
        docker = service_test_plan.STUBS["docker"]
        if setup_failure is not None:
            conditions = {
                "docker-info": '[ "$1" = info ]',
                "postgres-create": '[ "$1" = run ] && [[ " $* " == *" --name awaken-ci-pg-"* ]]',
                "object-create": '[ "$1" = run ] && [[ " $* " == *" --name awaken-ci-object-"* ]]',
                "object-policy": '[[ " $* " == *":/policy.json:ro "* ]]',
            }
            boundary = 'log docker "$@"\n'
            self.assertEqual(docker.count(boundary), 1)
            docker = docker.replace(
                boundary, boundary + f'if {conditions[setup_failure]}; then exit 73; fi\n', 1,
            )
        if cleanup_status:
            # The same real cleanup selects this full ID through its original
            # owner-label discovery. Only its final rm leaf fails here; the
            # stateful RecoveryRootTests above own foreign/volume preservation.
            docker += (
                'case "$1" in\n'
                f'  ps) printf "%s\\n" "{"a" * 64}" ;;\n'
                f'  rm) exit {cleanup_status} ;;\n'
                'esac\n'
            )
        original_run = service_test_plan.subprocess.run

        def invoke(command, **kwargs):
            # Intervene only on the existing trace's subprocess input; the
            # same original producer/stand-ins still own all execution.
            if not caller_url:
                kwargs["env"].pop("AWAKEN_TEST_DATABASE_URL", None)
            return original_run(command, **kwargs)

        with mock.patch.object(service_test_plan, "LOG", log), \
                mock.patch.dict(service_test_plan.STUBS, {"docker": docker}), \
                mock.patch.object(service_test_plan.subprocess, "run", side_effect=invoke), \
                contextlib.redirect_stderr(io.StringIO()):
            return service_test_plan.trace(DRILL.parents[2], "postgres", arguments)

    def expected(self, selector):
        rows = [row for row in service_test_plan.group_rows("postgres", DRILL.parents[2])
                if row.phase == self.SELECTORS[selector]]
        return [(row.id, "".join(f"{key}={value} " for key, value in row.env), command)
                for row in rows for command in service_test_plan.runner_commands(row)]

    def test_owned_focus_uses_original_fixture_then_only_exact_selected_rows(self):
        # F3 both modifier orders x both requested phases -> original PG and
        # MinIO/policy become ready BEFORE selected rows; only that phase's
        # original argv/env/floors run, then original owner-label cleanup. No
        # object seed/rotation/verify/PITR or broader full-gate claim is made.
        # F1/F4 remain independently covered by original full+borrowed TRACED
        # equivalence: do not add these runs to its every-row-once inventory.
        for selector in self.SELECTORS:
            for arguments in ([selector, "--require-docker"], ["--require-docker", selector]):
                for caller_url in (False, True):
                    with self.subTest(arguments=arguments, caller_url=caller_url):
                        status, lines = self.trace(arguments, caller_url=caller_url)
                        self.assertEqual(status, 0)
                        selected = [(ident, env, command) for ident, env, command in lines if ident]
                        self.assertEqual(selected, self.expected(selector))
                        creations = [(i, command) for i, (_, _, command) in enumerate(lines)
                                     if command.startswith("docker run ") and " --name " in command]
                        self.assertEqual(len(creations), 2, "the original PG + MinIO fixture")
                        self.assertIn("awaken-ci-pg-<run>", creations[0][1])
                        self.assertIn("awaken-ci-object-<run>", creations[1][1])
                        policy = [i for i, (_, _, command) in enumerate(lines)
                                  if command.startswith("docker run ") and "/policy.json:ro" in command]
                        self.assertEqual(len(policy), 1)
                        phases = [i for i, (ident, _, _) in enumerate(lines) if ident]
                        cleanup = [i for i, (_, _, command) in enumerate(lines)
                                   if command.startswith("docker ps ")
                                   and "label=io.awaken.ci.postgres-run=<owner>" in command]
                        self.assertEqual(len(cleanup), 1)
                        self.assertLess(creations[-1][0], policy[0])
                        self.assertLess(policy[0], phases[0])
                        self.assertGreater(cleanup[0], phases[-1])

    def test_borrowed_focus_never_starts_or_cleans_a_fixture(self):
        # F1 exact caller URL -> same required selected rows, zero Docker
        # probes/creates/cleanup. The bounded leaf also checks that setup did
        # not replace the caller endpoint with the producer's own address.
        for selector in self.SELECTORS:
            with self.subTest(selector=selector):
                status, lines = self.trace([selector])
                self.assertEqual(status, 0)
                self.assertEqual([line for line in lines if line[0]], self.expected(selector))
                self.assertFalse(any(command.startswith("docker ") for _, _, command in lines))

    def test_borrowed_focus_without_url_refuses_before_docker(self):
        # F2 a missing borrowed URL is an explicit2, never an implicit owned
        # fallback. Reuse the same trace/stand-ins: even a regression cannot
        # reach a real daemon or an actual Cargo test.
        for selector in self.SELECTORS:
            with self.subTest(selector=selector):
                status, lines = self.trace([selector], caller_url=False)
                self.assertEqual(status, 2)
                self.assertFalse(any(ident or command.startswith("docker ")
                                     for ident, _, command in lines))

    def test_owned_setup_failure_precedes_every_focus_row(self):
        # F6 required Docker unavailable ->1 without a substrate. F7 PG/MinIO
        # create fails ->75 (substrate unavailable: the host's pinned images,
        # not the change, so check-all and land.py rerun later), and the
        # least-privilege policy (a repository input) fails ->1; each with
        # original cleanup and zero selected row. An earlier setup failure
        # cannot be mislabeled as a test outcome.
        expected_status = {
            "docker-info": 1, "postgres-create": 75, "object-create": 75, "object-policy": 1,
        }
        for selector in self.SELECTORS:
            for failure, expected in expected_status.items():
                with self.subTest(selector=selector, failure=failure):
                    status, lines = self.trace(
                        [selector, "--require-docker"], setup_failure=failure,
                    )
                    self.assertEqual(status, expected)
                    self.assertFalse(any(ident for ident, _, _ in lines))
                    cleanup = any(command.startswith("docker ps ") for _, _, command in lines)
                    self.assertEqual(cleanup, failure != "docker-info")
                    if failure == "docker-info":
                        self.assertFalse(any(command.startswith("docker run ")
                                             for _, _, command in lines))

    def test_invalid_combinations_refuse_before_any_substrate(self):
        # F5 modifier duplication, mixed focus, affected+focus and unrelated
        # owned modes must reject2 before Docker, even with a caller URL. This
        # extends only the two requested combinations, not the runner's API.
        for arguments in (
            ["--critical", "--storage-observations"],
            ["--critical", "--require-docker", "--require-docker"],
            ["--affected", "fixture-base", "--critical", "--require-docker"],
            ["--require-docker", "--storage"],
            ["--self-test", "--require-docker"],
        ):
            with self.subTest(arguments=arguments):
                status, lines = self.trace(arguments)
                self.assertEqual(status, 2)
                self.assertFalse(any(ident or command.startswith("docker ")
                                     for ident, _, command in lines))

    def test_focus_failures_and_cleanup_compose_without_false_green(self):
        # F8 ordinary23/timeout124 sweep the remaining selected rows and keep
        # the first outcome; resource75 stops before a second row. F9 cleanup31
        # rejects phase0, but cannot replace23/124/75. Each path still reaches
        # original cleanup discovery; its failed rm uses original --volumes.
        for selector in self.SELECTORS:
            for phase_status in (0, 23, 124, 75):
                for cleanup_status in (0, 31):
                    with self.subTest(selector=selector, phase=phase_status, cleanup=cleanup_status):
                        status, lines = self.trace(
                            [selector, "--require-docker"],
                            phase_status=phase_status, cleanup_status=cleanup_status,
                        )
                        self.assertEqual(status, phase_status or cleanup_status)
                        selected = [ident for ident, _, _ in lines if ident]
                        expected = [ident for ident, _, _ in self.expected(selector)]
                        if phase_status:
                            # A failing build leaf never reaches that row's
                            # execution leaf; do not count build as a run.
                            expected = expected[::2]
                        if phase_status == 75:
                            expected = expected[:1]
                        self.assertEqual(selected, expected)
                        self.assertTrue(any(command.startswith("docker ps ")
                                            for _, _, command in lines))
                        if cleanup_status:
                            self.assertTrue(any(command == "docker rm --force --volumes " + "a" * 64
                                                for _, _, command in lines))


class CoordinatorDurabilitySelectionTests(unittest.TestCase):
    def test_exact_library_case_and_execution_evidence_are_required(self):
        # S1 other coordinator rows may coexist; exactly one canonical row needs
        # the required runner and lib/locked/required/ignored/exact. S2 missing,
        # duplicate or wrong-target rows and selector mutations refuse; guard unchanged.
        producer = DRILL.with_name("pg_tests.sh")
        table = DRILL.with_name("service_suites.toml")
        rows = table.read_text(encoding="utf-8")
        original = producer.read_text(encoding="utf-8")
        from service_test_plan import load
        selected = [row for row in load(rows) if row.id == "postgres.critical.coordinator"]
        self.assertEqual(len(selected), 1)
        self.assertEqual(selected[0].runner, "pg_required_test")
        command = shlex.join(selected[0].args)
        case = "application_access_store::tests::provisioned_postgres_application_access_durability_release_gate"
        required = "--require-case=" + case
        arguments = selected[0].args
        for token in ("--lib", "--locked", case, required, "--ignored", "--exact"):
            self.assertIn(token, arguments)
        with tempfile.TemporaryDirectory(prefix="awaken-pg-selector-") as directory:
            root = Path(directory)
            scripts = root / "scripts/ci"
            shutil.copytree(DRILL.parent, scripts, ignore=shutil.ignore_patterns("__pycache__"))
            target = scripts / "pg_tests.sh"
            # This decision table owns the producer's selector only. The
            # recovery drill has separate real admission and cleanup tests;
            # avoid nesting those suites in every selector mutation.
            drill = scripts / "postgres_recovery_drill.sh"
            drill.write_text('#!/usr/bin/env bash\n[ "$#" -eq 1 ] && [ "$1" = --self-test ]\n',
                             encoding="utf-8", newline="\n")
            drill.chmod(0o755)
            environment = {name: value for name, value in os.environ.items()
                           if not name.startswith("AWAKEN_PG_")}
            environment["TMPDIR"] = root.as_posix()
            # Prove the unmodified command reaches and passes the guard
            # before interpreting any rejected mutation as evidence.
            result = invoke_fixture([bash_executable(), str(target), "--self-test"],
                                    cwd=root, env=environment, capture_output=True,
                                    text=True, stdin=subprocess.DEVNULL)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            for omitted in ("--lib", "--locked", required, "--ignored", "--exact"):
                with self.subTest(omitted=omitted):
                    replacement = command.replace(omitted + " ", "", 1)
                    self.assertEqual(rows.count("\n" + command + "\n"), 1)
                    (scripts / table.name).write_text(rows.replace("\n" + command + "\n", "\n" + replacement + "\n", 1),
                                                      encoding="utf-8", newline="\n")
                    result = invoke_fixture([bash_executable(), str(target), "--self-test"],
                                            cwd=root, env=environment, capture_output=True,
                                            text=True, stdin=subprocess.DEVNULL)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("ApplicationAccess durability conformance", result.stderr)
            # Keep the selector guard while removing only the runtime budget
            # clamp. The producer's real boundary table must detect the overrun.
            (scripts / table.name).write_text(rows, encoding="utf-8", newline="\n")
            clamp = '    [ "$seconds" -le "$remaining" ] || seconds=$remaining\n'
            self.assertEqual(original.count(clamp), 1)
            target.write_text(original.replace(clamp, "", 1), encoding="utf-8", newline="\n")
            result = invoke_fixture([bash_executable(), str(target), "--self-test"],
                                    cwd=root, env=environment, capture_output=True,
                                    text=True, stdin=subprocess.DEVNULL)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("stage deadline must fit the remaining gate budget", result.stderr)
            # Expired execution must retain the independent diagnostic budget.
            diagnostic = ' && "$stage" != diagnostic-*'
            self.assertEqual(original.count(diagnostic), 2)
            target.write_text(original.replace(diagnostic, ""), encoding="utf-8", newline="\n")
            result = invoke_fixture([bash_executable(), str(target), "--self-test"],
                                    cwd=root, env=environment, capture_output=True,
                                    text=True, stdin=subprocess.DEVNULL)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("retain bounded diagnostics after its execution budget", result.stderr)


if __name__ == "__main__":
    strict_unittest.main()
