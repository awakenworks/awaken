#!/usr/bin/env python3
"""Decision-table tests for the static queue and its real deadline worker."""
from __future__ import annotations

import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from _strict_unittest import main

ROOT = Path(__file__).resolve().parents[2]


GATE_FIXTURE_SCRIPTS = (
    'check-all.sh', '_provider_environment.sh', '_parallel_checks.sh', 'parallel_check.py', 'deadline.py',
    '_deadline.sh', 'check-rust.sh', '_cargo_target.sh', '_rust_test_execution.sh', '_build_observation.sh',
    'ci_performance.py', '_stage_record.py', '_atomic_record.py', 'formal_run_evidence.py', 'formal_sources.py',
    'formal_plan.py', 'formal_anchors.py', 'formal_kani_options.py', '_affected_replay.py',
    '_crate_boundary_workspace.py', '_crate_dependency_fitness.py', '_environment_failure.py',
)


def frontend_gate_fixture(root: Path) -> tuple[Path, Path]:
    scripts = root / "scripts/ci"
    scripts.mkdir(parents=True)
    for name in GATE_FIXTURE_SCRIPTS:
        shutil.copyfile(ROOT / "scripts/ci" / name, scripts / name)
    (root / "Cargo.toml").write_text('[workspace]\nmembers=[]\n')
    binary = root / "bin"
    binary.mkdir()
    git = binary / "git"
    git.write_text('#!/bin/sh\nprintf "%040d\\n" 1\n')
    git.chmod(0o755)
    return scripts, binary


@unittest.skipIf(os.name == "nt", "canonical Bash gate runs in Linux")
class ParallelTests(unittest.TestCase):
    def run_queue(self, root: Path, body: str, jobs: int = 2) -> subprocess.CompletedProcess[str]:
        script = f'''set -u
source {shlex.quote(str(ROOT / 'scripts/ci/_parallel_checks.sh'))}
parallel_checks_init {jobs} {shlex.quote(str(root / 'evidence'))} || exit $?
parallel_checks_result() {{ printf '%s|%s\\n' "$1" "$2" >> {shlex.quote(str(root / 'results'))}; }}
{body}
parallel_checks_drain
'''
        return subprocess.run(["bash", "-c", script], cwd=root, capture_output=True, text=True, timeout=20)

    def test_parallel_barrier_and_complete_failure_aggregation(self) -> None:
        # Q1 two independently submitted checks must both reach the barrier;
        # Q2 a later failed job retains its exact exit code; Q3 all jobs drain.
        # A sequential replacement cannot satisfy the first positive control.
        # SX5: the generated child carries the shared wait spelling in its
        # Python comment. Its raw fixture string changes; the barrier, deadline,
        # child code and observed queue results remain these existing oracles.
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "barrier.py").write_text('''import pathlib,sys,time
p=pathlib.Path(sys.argv[1]); p.write_text('ready')
other=pathlib.Path(sys.argv[2]); until=time.monotonic()+5
# awaken-allow(wait): both actual child processes acknowledge the shared barrier.
while not other.exists() and time.monotonic()<until: time.sleep(0.01)
assert other.exists(), 'both jobs must run concurrently'
''')
            result = self.run_queue(root, """parallel_checks_submit first python3 barrier.py first second
parallel_checks_submit second python3 barrier.py second first
parallel_checks_submit failure sh -c 'exit 23'
""")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertCountEqual((root / "results").read_text().splitlines(), ["first|0", "second|0", "failure|23"])
            self.assertTrue(all((root / "evidence" / f"{index}.json").is_file() for index in range(3)))

    def test_finished_worker_frees_capacity_while_oldest_is_still_running(self) -> None:
        # SX5: the child program's wait annotation is source metadata; the
        # actual third-worker fact still owns this capacity-release assertion.
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "wait_for_third.py").write_text('''import pathlib,time
until=time.monotonic()+5
# awaken-allow(wait): third is the actual next admitted worker's completion signal.
while not pathlib.Path('third').exists() and time.monotonic()<until: time.sleep(0.01)
assert pathlib.Path('third').exists(), 'a completed second worker must free its slot'
''')
            result = self.run_queue(root, """parallel_checks_submit oldest python3 wait_for_third.py
parallel_checks_submit second true
parallel_checks_submit third touch third
""")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertCountEqual((root / "results").read_text().splitlines(), ["oldest|0", "second|0", "third|0"])

    def test_missing_or_corrupt_receipt_cannot_become_green(self) -> None:
        for replacement in ("rm evidence/0.json", "printf '{}' > evidence/0.json"):
            with self.subTest(replacement=replacement), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                result = self.run_queue(root, f"parallel_checks_submit observed true\nwait \"${{parallel_pids[0]}}\"\n{replacement}\n")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual((root / "results").read_text().strip(), "observed|1")

    def test_capacity_is_not_silently_unbounded(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            # With one slot, submit(second) must observe and retire first before
            # second can run. The child observes the real parent callback fact.
            result = self.run_queue(root, """parallel_checks_submit first true
parallel_checks_submit second sh -c 'test -s results'
test -s results || exit 55
""", jobs=1)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual((root / "results").read_text().splitlines(), ["first|0", "second|0"])
        for jobs in (0, 33):
            with tempfile.TemporaryDirectory() as temporary:
                self.assertEqual(self.run_queue(Path(temporary), "", jobs=jobs).returncode, 2)

    def test_worker_timeout_and_signal_are_failures_with_child_cleanup(self) -> None:
        from _process_group_fixture import cleanup_fixture_group

        for signal_worker in (False, True):
            with self.subTest(signal_worker=signal_worker), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                marker = root / "pid"
                receipt = root / "receipt.json"
                child = ("import os,pathlib,time,sys;p=pathlib.Path(sys.argv[1]);"
                         "pending=p.with_suffix('.pending');pending.write_text(str(os.getpid()));"
                         "pending.replace(p);time.sleep(120)")
                process = subprocess.Popen([sys.executable, str(ROOT / "scripts/ci/parallel_check.py"), "--receipt", str(receipt), "--timeout", "1", "--", sys.executable, "-c", child, str(marker)], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                try:
                    until = time.monotonic() + 5
                    # awaken-allow(wait): the actual child PID exists before cancellation.
                    while not marker.exists() and process.poll() is None and time.monotonic() < until:
                        time.sleep(0.01)
                    self.assertTrue(marker.exists())
                    if signal_worker:
                        process.terminate()
                    output = process.communicate(timeout=10)
                    self.assertEqual(process.returncode, 143 if signal_worker else 124, output)
                    self.assertNotEqual(json.loads(receipt.read_text())["status"], 0)
                    with self.assertRaises(ProcessLookupError):
                        os.kill(int(marker.read_text()), 0)
                finally:
                    cleanup_fixture_group(marker, process)

    def test_resource_refusal_stops_dependent_gate_work_with_exact_evidence(self):
        # G1 a selected sequential gate returns 75 => preserve 75 and its
        # failure kind; zero later browser execution and no full receipt.
        # G2 full-gate host observation refuses before admission => 75, zero
        # Cargo/body calls. G3 the Rust full artifact/host preflight refuses ->
        # 75 survives both entrypoints and starts no build. These run the actual
        # manifest over owned stubs;
        # they prove failure composition, not passing product qualification.
        # G3 has two real manifest stages: an admitted prior runner self-test,
        # then resource refusal75. The fixture used to omit test.sh, yielding
        # failed127 before failed75. Supply only that explicit prerequisite
        # port; it is not evidence that the real crate runner's tests passed.
        # Unknown/ordinary argv cannot use the stub as a passing runner.
        # G4: an earlier independent self-test failed with 23; the later
        # admission refusal still stops dependent work but cannot erase 23.
        for mode in ('frontend', 'full', 'rust', 'rust-after-failure'):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                scripts = root / 'scripts/ci'; scripts.mkdir(parents=True)
                for name in GATE_FIXTURE_SCRIPTS:
                    shutil.copyfile(ROOT / 'scripts/ci' / name, scripts / name)
                (scripts / 'check-rust.sh').chmod(0o755)
                (root / 'Cargo.toml').write_text('[workspace]\nmembers=[]\n')
                tools = scripts / 'gate_tools.py'
                # The per-group disk floor passes; the group's own resource and disk qualification refuse.
                tools.write_text('import sys\nraise SystemExit(75 if "resources" in sys.argv'
                                 ' or ("disk" in sys.argv and "--disk-only" not in sys.argv) else 0)\n')
                gate = scripts / 'check-frontend.sh'
                gate.write_text('#!/bin/sh\necho fixture-resource-refusal >&2\nexit 75\n')
                gate.chmod(0o755)
                binary = root / 'bin'; binary.mkdir()
                for name, body in {
                        'git': '#!/bin/sh\nprintf "%040d\\n" 1\n',
                        'pnpm': '#!/bin/sh\ntouch "$FORBIDDEN_BODY"\n',
                        'cargo': '#!/bin/sh\ntouch "$FORBIDDEN_BODY"\n'}.items():
                    path = binary / name; path.write_text(body); path.chmod(0o755)
                env = dict(os.environ, PATH=str(binary)+os.pathsep+os.environ['PATH'],
                           FORBIDDEN_BODY=str(root/'unexpected'),
                           AWAKEN_TEST_TIMINGS_FILE=str(root/'timings.tsv'))
                for name in ('AWAKEN_CARGO_ADMITTED', 'AWAKEN_FULL_GATE_CANDIDATE', 'AWAKEN_FULL_GATE_LOG'):
                    env.pop(name, None)
                prior = scripts / 'test.sh'
                prior_status = 23 if mode == 'rust-after-failure' else 0
                prior.write_text('#!/bin/sh\nif [ "$#" -eq 1 ] && [ "$1" = --self-test ]; then '
                                 f'exit {prior_status}; fi\ntouch "$FORBIDDEN_BODY"\nexit 2\n')
                prior.chmod(0o755)
                for arguments in ([], ['--unknown'], ['--selftest'], ['-p', 'fixture']):
                    refused = subprocess.run([str(prior), *arguments], env=env,
                                             capture_output=True, text=True, timeout=5)
                    self.assertEqual(refused.returncode, 2)
                    self.assertTrue((root/'unexpected').exists())
                    (root/'unexpected').unlink()
                args = ['--full-gate', '--record'] if mode == 'full' else ['--group', 'rust' if mode.startswith('rust') else mode]
                # The copy runs, not the repository's check-all.sh: it executes
                # the files copied above (this test's named subjects) and the
                # stubs written here, never check-all.sh's own callees.
                gate = scripts / 'check-all.sh'
                result = subprocess.run(['bash', str(gate), *args],
                                        env=env, capture_output=True, text=True, timeout=10)
                self.assertEqual(result.returncode, prior_status or 75, result.stdout+result.stderr)
                self.assertFalse((root/'unexpected').exists())
                self.assertFalse((scripts/'gate_record.json').exists())
                if mode != 'full':
                    import csv
                    with (root/'timings.tsv').open() as stream:
                        rows = list(csv.DictReader(stream, delimiter='\t'))
                    if mode.startswith('rust'):
                        self.assertEqual(len(rows), 2)
                        self.assertEqual((rows[0]['check'], rows[0]['status'], rows[0]['exit_code'], rows[0]['failure_kind']),
                                         ('crate test runner self-test', 'failed' if prior_status else 'passed', str(prior_status),
                                          'execution-failed' if prior_status else 'none'))
                        self.assertEqual((rows[1]['check'], rows[1]['status'], rows[1]['exit_code'], rows[1]['failure_kind']),
                                         ('rust', 'failed', '75', 'resource-unavailable'))
                    else:
                        self.assertEqual(len(rows), 1)
                        self.assertEqual((rows[0]['exit_code'], rows[0]['failure_kind']),
                                         ('75', 'resource-unavailable'))

    def test_a_host_failure_is_a_refusal_and_a_change_failure_is_not(self):
        """check-all's host-cause table on the frontend group's real step path.

        | Rule | the failing step's output ends with          | gate exit | timing failure_kind  |
        |------|----------------------------------------------|-----------|----------------------|
        | H1   | No space left on device (os error 28)        | 75        | resource-unavailable |
        | H2   | a registry GET that timed out (ETIMEDOUT)    | 75        | resource-unavailable |
        | N1   | an assertion failure                         | its own 3 | execution-failed     |
        | O1   | a timeout (124) while the kernel OOM-killed  | 75        | resource-unavailable |
        | D1   | (the per-group disk floor refuses first)     | 75        | no step ran          |
        """
        rows = (("H1", "error: could not write: No space left on device (os error 28)", 0, 75),
                ("H2", "[WARN] GET https://registry.npmjs.org/x.tgz error (ETIMEDOUT).", 0, 75),
                ("N1", "AssertionError: 1 != 2", 0, 3),
                ("O1", "deadline: killed after 600s", 0, 75),
                ("D1", "unreachable", 75, 75))
        for rule, output, disk_floor, expected in rows:
            with self.subTest(rule=rule), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                scripts, binary = frontend_gate_fixture(root)
                (scripts / 'gate_tools.py').write_text(
                    f'import sys\nraise SystemExit({disk_floor} if "--disk-only" in sys.argv else 0)\n')
                (scripts / 'deadline.py').write_text('raise SystemExit(3)\n')
                frontend = scripts / 'check-frontend.sh'
                vmstat = root / 'vmstat'; vmstat.write_text('oom_kill 7\n')
                oom = 'echo "oom_kill 8" > "$AWAKEN_VMSTAT_FILE"\n' if rule == "O1" else ''
                frontend.write_text(f'#!/bin/sh\ntouch "$STEP_RAN"\necho {shlex.quote(output)}\n{oom}'
                                    f'exit {3 if rule == "N1" else 124 if rule == "O1" else 1}\n')
                frontend.chmod(0o755)
                env = dict(os.environ, PATH=str(binary) + os.pathsep + os.environ['PATH'],
                           STEP_RAN=str(root / 'ran'), AWAKEN_TEST_TIMINGS_FILE=str(root / 'timings.tsv'),
                           AWAKEN_VMSTAT_FILE=str(root / 'vmstat'))
                for name in ('AWAKEN_CARGO_ADMITTED', 'AWAKEN_FULL_GATE_CANDIDATE', 'AWAKEN_FULL_GATE_LOG'):
                    env.pop(name, None)
                result = subprocess.run(['bash', str(scripts / 'check-all.sh'), '--group', 'frontend'],
                                        env=env, capture_output=True, text=True, timeout=30)
                self.assertEqual(result.returncode, expected, result.stdout + result.stderr)
                import csv
                with (root / 'timings.tsv').open() as stream:
                    timing = list(csv.DictReader(stream, delimiter='\t'))
                if rule == "D1":
                    self.assertFalse((root / 'ran').exists(), "D1 no step runs below the disk floor")
                    self.assertEqual(timing, [])
                    continue
                self.assertIn(output, result.stdout, "the step's output still reaches the gate log")
                # The frontend step's row; a 75 also stops the group before its next step.
                self.assertEqual((timing[0]['check'], timing[0]['exit_code'], timing[0]['failure_kind']),
                                 ('frontend', str(expected), 'resource-unavailable' if expected == 75 else 'execution-failed'),
                                 rule)
                if expected == 75:
                    self.assertEqual(len(timing), 1, f"{rule} a host refusal starts no dependent step")
                if expected == 75:
                    self.assertIn("host failure, not the change", result.stderr)

    def test_frontend_browsers_share_one_owned_bundle_and_preserve_the_gate_result(self):
        # B1 one admitted build -> both authored browser commands, the same
        # snapshot, and no change to the enclosing environment.
        # B2 Hand exists but CLI fails after emitting a path -> no browser runs.
        # B3 refusal 75 -> preserve 75 or the earlier independent failure.
        # B4 successful child without a receipt fails closed; B5 owned TERM
        # cleans the partial bundle and keeps 143. B6 cleanup failure reports 74
        # only if no earlier failure exists. B7 another gate prepares no browser.
        rows = (
            ("prepared", "frontend", 0, 0, False, 0, ["local", "namespace"]),
            ("partial", "frontend", 23, 0, False, 23, []),
            ("refused", "frontend", 75, 0, False, 75, []),
            ("refused", "frontend", 75, 19, False, 19, []),
            ("empty", "frontend", 0, 0, False, 74, []),
            ("signal", "frontend", 0, 0, False, 143, []),
            ("prepared", "frontend", 0, 0, True, 74, ["local", "namespace"]),
            ("partial", "frontend", 23, 0, True, 23, []),
            ("prepared", "e2e", 0, 0, False, 0, []),
        )
        for mode, group, build_status, earlier, cleanup_fails, expected, browsers in rows:
            with self.subTest(mode=mode, group=group, earlier=earlier, cleanup=cleanup_fails), \
                    tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                scripts, binary = frontend_gate_fixture(root)
                # Probe the actual enclosing shell after both browser calls,
                # even when the separately selected E2E group is not admitted.
                gate = scripts / "check-all.sh"
                successor = 'run e2e "deterministic-e2e"'
                probe = """if [ "$requested_group" = frontend ]; then
  printf '%s\\n' "$AWAKEN_E2E_AWAKEN_BIN" "$CARGO_TARGET_DIR" > parent-environment
fi
"""
                text = gate.read_text()
                self.assertEqual(text.count(successor), 1)
                gate.write_text(text.replace(successor, probe + successor))
                (scripts / "gate_tools.py").write_text("")
                (scripts / "deadline.py").write_text("""
import os, signal, sys
from pathlib import Path
assert sys.argv[1:-1] == [
    '--admit', '3600', '--', 'env', '-u', 'AWAKEN_E2E_AWAKEN_BIN',
    'node', 'e2e/cargo_binary.mjs', '--production-bundle',
]
assert os.environ['CARGO_TARGET_DIR'] == os.environ['AWAKEN_E2E_CARGO_TARGET_DIR']
bundle = Path(sys.argv[-1])
with Path('builds').open('a') as trace:
    trace.write(str(bundle) + '\\n')
(bundle / 'awaken-sandbox').touch()
mode = os.environ['FIXTURE_MODE']
if mode == 'signal':
    os.kill(int(os.environ['FIXTURE_GATE_PID']), signal.SIGTERM)
elif mode != 'empty':
    print(bundle / 'awaken')
if mode == 'prepared':
    (bundle / 'awaken').touch()
raise SystemExit(int(os.environ['FIXTURE_BUILD_STATUS']))
""")
                frontend = scripts / "check-frontend.sh"
                frontend.write_text(f"#!/bin/sh\nexit {earlier}\n")
                frontend.chmod(0o755)
                coverage = scripts / "e2e-coverage.sh"
                coverage.write_text('#!/bin/sh\n[ "$AWAKEN_E2E_AWAKEN_BIN" = "$FIXTURE_AMBIENT_BIN" ]\n')
                coverage.chmod(0o755)
                release_dir = root / "scripts" / "release"
                release_dir.mkdir(parents=True, exist_ok=True)
                release_dry_run = release_dir / "verify_release_images_local.sh"
                release_dry_run.write_text("#!/bin/sh\nexit 0\n")
                release_dry_run.chmod(0o755)
                npm = binary / "npm"
                npm.write_text("#!/bin/sh\nexit 0\n")
                npm.chmod(0o755)
                pnpm = binary / "pnpm"
                pnpm.write_text("""#!/bin/sh
[ -f "$AWAKEN_E2E_AWAKEN_BIN" ] || exit 90
[ -f "$(dirname -- "$AWAKEN_E2E_AWAKEN_BIN")/awaken-sandbox" ] || exit 91
printf '%s|%s\\n' "${SESSION_ENVIRONMENT_TIER:-local}" "$AWAKEN_E2E_AWAKEN_BIN" >> browsers
""")
                pnpm.chmod(0o755)
                rm = binary / "rm"
                rm.write_text(f"""#!/bin/sh
case "$*" in *web-native.*)
  [ "$FIXTURE_CLEANUP_FAILS" = no ] || exit 1
esac
exec {shlex.quote(shutil.which('rm'))} "$@"
""")
                rm.chmod(0o755)
                env = dict(os.environ, PATH=str(binary) + os.pathsep + os.environ["PATH"], TMPDIR=tmp,
                           FIXTURE_MODE=mode, FIXTURE_BUILD_STATUS=str(build_status),
                           FIXTURE_CLEANUP_FAILS="yes" if cleanup_fails else "no",
                           CARGO_TARGET_DIR=str(root / "default target"),
                           AWAKEN_E2E_CARGO_TARGET_DIR=str(root / "explicit target"),
                           FIXTURE_AMBIENT_BIN=str(root / "ambient"),
                           AWAKEN_E2E_AWAKEN_BIN=str(root / "ambient"),
                           AWAKEN_TEST_TIMINGS_FILE=str(root / "timings.tsv"))
                env.pop("SESSION_ENVIRONMENT_TIER", None)
                result = subprocess.run(
                    ["bash", "-c", 'export FIXTURE_GATE_PID=$$; exec bash "$@"',
                     "test", str(scripts / "check-all.sh"), "--group", group],
                    env=env, capture_output=True, text=True, timeout=30,
                )
                self.assertEqual(result.returncode, expected, result.stdout + result.stderr)
                builds = (root / "builds").read_text().splitlines() if (root / "builds").exists() else []
                self.assertEqual(len(builds), int(group == "frontend"))
                browser_log = root / "browsers"
                lines = browser_log.read_text().splitlines() if browser_log.exists() else []
                self.assertEqual(lines, [f"{browser}|{builds[0]}/awaken" for browser in browsers])
                self.assertEqual(any(Path(bundle).exists() for bundle in builds), cleanup_fails)
                if group == "frontend" and build_status != 75 and mode != "signal":
                    self.assertEqual((root / "parent-environment").read_text().splitlines(),
                                     [env["FIXTURE_AMBIENT_BIN"], env["CARGO_TARGET_DIR"]])
                if cleanup_fails:
                    self.assertIn("could not remove the owned browser bundle", result.stderr)


if __name__ == "__main__":
    main()
