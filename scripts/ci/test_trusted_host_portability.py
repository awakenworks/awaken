#!/usr/bin/env python3
"""Execute the real portability selector with inert substrate/test commands."""

from __future__ import annotations

import os
from pathlib import Path
import re
import subprocess
import tempfile
import tomllib
import unittest

from _native_shell import bash_executable

ROOT = Path(__file__).resolve().parents[2]
GATE = "scripts/ci/check-trusted-host-portability.sh"
PREFIX = "host::tests::resource_activation::"
PUBLICATION = (
    PREFIX + "managed_terminal_repository_publication_pushes_exact_commit_and_replays",
    PREFIX + "terminal_repository_publication_closed_source_converges_without_git",
)
NAMESPACE_PROCESSES = (
    "namespace::tests::opaque_processes_and_runtime_projections_share_the_workspace_root",
    "namespace::tests::spawn_agent_launches_an_opaque_process_confined_by_bwrap",
)
CLAIMED_MATERIALIZATION = (
    "t15_c02_revocation_before_resolution_and_cached_replay_are_rejected",
    "t15_c02_blocked_resolution_keeps_its_single_in_flight_read_observed",
    "t15_c02_revocation_during_blocked_resolution_rejects_material_and_receipt",
    "current_authority_materializes_each_claimed_route_exactly_once",
    "ownership_loss_during_receipt_response_never_releases_plaintext_or_repeats_the_effect",
)


def select(system: str, arguments: tuple[str, ...], *, gate_source: str | None = None) -> tuple[int, list[list[str]]]:
    # Only composition is under test. The real libtest evidence owner separately
    # rejects missing required cases, unavailable fixtures and skipped assertions.
    bash = bash_executable()
    with tempfile.TemporaryDirectory(prefix="awaken-portability-selection-") as raw:
        root = Path(raw)
        ci = root / "scripts/ci"
        ci.mkdir(parents=True)
        (root / GATE).write_text(gate_source if gate_source is not None else (ROOT / GATE).read_text(encoding="utf-8"), encoding="utf-8")
        (ci / "_cargo_target.sh").write_text("""awaken_configure_cargo_target() { :; }
awaken_unset_ambient_api_keys() { :; }
awaken_append_repo_tools() { :; }
uname() { printf '%s\n' "$TEST_SYSTEM"; }
cargo() { :; }
node() { printf '%s\n' test-owned-helper; }
python3() { :; }
cygpath() { printf '%s\n' "$2"; }
bwrap() { :; }
run_required_rust_tests() {
  printf '%s\t' "$@" >> selected.tsv
  printf '\n' >> selected.tsv
}
""", encoding="utf-8")
        for name in ("_provider_environment.sh", "_rust_test_execution.sh"):
            (ci / name).write_text("# Test-owned inert dependencies.\n", encoding="utf-8")
        (ci / '_build_observation.sh').write_text('awaken_begin_build_observation() { :; }\n', encoding='utf-8')
        result = subprocess.run(
            [bash, GATE, *arguments], cwd=root,
            env=dict(os.environ, TEST_SYSTEM=system),
            capture_output=True, text=True, timeout=30,
        )
        recorded = root / "selected.tsv"
        calls = [line.rstrip("\t").split("\t") for line in recorded.read_text().splitlines()] if recorded.exists() else []
        return result.returncode, calls


class PortabilitySelectionTests(unittest.TestCase):
    def test_required_runner_passes_native_evidence_path_to_windows_python(self) -> None:
        # Causes: the Bash owner creates a POSIX evidence path; the child Python
        # is native on Windows or POSIX on Linux. Effects: Windows receives a
        # converted path, Linux receives the original path, while the Bash owner
        # retains its original directory. R1=MINGW -> native Python argument;
        # R2=Linux -> unchanged argument. Removing conversion fails R1.
        source = (ROOT / "scripts/ci/_rust_test_execution.sh").read_text(encoding="utf-8")
        for system in ("MINGW64_NT-10.0", "Linux"):
            with self.subTest(system=system), tempfile.TemporaryDirectory(prefix="awaken-evidence-path-") as raw:
                root = Path(raw)
                ci = root / "scripts/ci"
                ci.mkdir(parents=True)
                (ci / "_rust_test_execution.sh").write_text(source, encoding="utf-8")
                (ci / "_deadline.sh").write_text(
                    'run_with_deadline() { printf "%s\\n" "$*" >> calls.log; }\n', encoding="utf-8"
                )
                script = r'''
source scripts/ci/_rust_test_execution.sh
uname() { printf '%s\n' "$TEST_SYSTEM"; }
cygpath() { test "$1" = -m || return 2; printf 'C:/converted/%s\n' "${2##*/}"; }
CARGO_TARGET_DIR=$(mktemp -d)
run_required_rust_tests --locked -p example --lib
'''
                result = subprocess.run(
                    [bash_executable(), "-c", script], cwd=root,
                    env=dict(os.environ, TEST_SYSTEM=system), capture_output=True, text=True, timeout=30,
                )
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                calls = (root / "calls.log").read_text(encoding="utf-8").splitlines()
                self.assertEqual(len(calls), 2)
                evidence = calls[1].split("--evidence ", 1)[1].split(" -- ", 1)[0]
                if system.startswith("MINGW"):
                    self.assertTrue(evidence.startswith("C:/converted/rust-execution."), evidence)
                else:
                    self.assertTrue(evidence.startswith("/"), evidence)
                self.assertIn("execution evidence: /", result.stdout)

    def test_windows_job_selection_excludes_only_its_private_child(self) -> None:
        # Causes: a required Windows package contains three named authority
        # assertions and one ignored subprocess participant. Effects: every
        # required case remains selected; only the participant is skipped.
        # R1=Windows -> exact skip; deleting it makes nextest reject the suite.
        code, calls = select("MINGW64_NT-10.0", ())
        self.assertEqual(code, 0)
        selected = [call for call in calls if call[:4] == ["--locked", "-p", "awaken-process-win32", "--lib"]]
        self.assertEqual(len(selected), 1)
        self.assertEqual(selected[0][-3:], ["--", "--skip", "sys::lifetime_tests::child"])
        self.assertEqual(
            set(selected[0][4:-3]),
            {
                "--require-case=sys::tests::invalid_object_query_preserves_the_native_error_instead_of_empty_job",
                "--require-case=sys::tests::poisoned_member_observation_refuses_a_successful_stop",
                "--require-case=sys::members::tests::active_members_and_changed_membership_cannot_be_confirmed_as_quiescent",
            },
        )

    def assert_claimed_materialization_plan(self, calls: list[list[str]]) -> None:
        selected = [call for call in calls if call[:2] == ["-p", "awaken-credential-materializer"]]
        prefix = "tests::revocation_wait::"
        self.assertEqual(selected, [["-p", "awaken-credential-materializer", "--lib", prefix,
                                     *("--require-case=" + prefix + name for name in CLAIMED_MATERIALIZATION)]])

    def assert_realization_owner_plan(self, calls: list[list[str]]) -> None:
        # The source owner supplies the package and prompt identities. A crate
        # extraction must fail this cheap matrix before a long native build can
        # discover an empty selection. The required runner checks live outcomes.
        realization = ROOT / "crates/platform/execution/awaken-session-realization"
        source = realization / "src/managed_input_layout/resource_prompt_tests.rs"
        package = tomllib.loads((realization / "Cargo.toml").read_text(encoding="utf-8"))["package"]["name"]
        prompt = [call for call in calls if call[3] == source.stem]
        self.assertEqual(len(prompt), 1)
        self.assertEqual(prompt[0][:3], ["-p", package, "--lib"])
        names = re.findall(r"^fn (resource_prompt_\w+)\(", source.read_text(encoding="utf-8"), re.MULTILINE)
        self.assertTrue(names, "the prompt decision tables must exist")
        owner = source.with_name("resource_prompt.rs")
        self.assertIn('#[path = "resource_prompt_tests.rs"]\nmod resource_prompt_tests;',
                      owner.read_text(encoding="utf-8"))
        module = "::".join(owner.relative_to(realization / "src").with_suffix("").parts) + "::" + source.stem
        self.assertCountEqual(prompt[0][4:], ["--require-case=" + module + "::" + name for name in names])

        host = ROOT / "crates/platform/execution/awaken-session-executor"
        composed = host / "src/realization_composed_tests/session_environment.rs"
        self.assertIn('mod tests;', composed.read_text(encoding="utf-8"))
        fixture = host / "src/session_environment/tests/shared_environment.rs"
        name = "native_process_and_agent_channel_share_one_live_environment"
        self.assertIn("async fn " + name + "(", fixture.read_text(encoding="utf-8"))
        module = "::".join(composed.relative_to(host / "src").with_suffix("").parts)
        identity = module + "::tests::shared_environment::" + name
        environment = [call for call in calls if call[3].endswith("::" + name)]
        self.assertEqual(environment, [["-p", "awaken-session-executor", "--lib", identity,
                                       "--require-case=" + identity, "--", "--exact"]])

    def assert_terminal_plan(self, calls: list[list[str]], supervision: bool) -> None:
        # N1 Windows/macOS/default Linux: do not claim a Namespace process.
        # N2 the Linux substrate lane must execute BOTH real provider paths;
        # ignoring the rows in ordinary unit runs cannot remove qualification.
        process = [call for call in calls
                   if call[:4] == ["-p", "awaken-sandbox-local", "--lib", "namespace::tests::"]]
        self.assertEqual(len(process), int(supervision))
        if supervision:
            self.assertEqual(process[0][4:], [*("--require-case=" + name for name in NAMESPACE_PROCESSES),
                                             "--", "--ignored"])
            source = (ROOT / "crates/platform/sandbox/awaken-sandbox-local/src/namespace/tests.rs").read_text(encoding="utf-8")
            for identity in NAMESPACE_PROCESSES:
                name = identity.rsplit("::", 1)[1]
                row = re.search(r'#\[cfg\(target_os = "linux"\)\]\s*#\[tokio::test\]\s*'
                                r'#\[ignore = "required real Namespace substrate[^\n]+\]\s*'
                                r'async fn ' + name + r'\(\) \{([^}]+)', source)
                self.assertIsNotNone(row, name)
                self.assertIn('assert!(bwrap_usable().await', row[1], name)
                self.assertNotIn('return;', row[1], name)
        host_calls = [call for call in calls if call[:3] == ["-p", "awaken-session-executor", "--lib"]]
        portable = [call for call in host_calls if call[3] == "terminal_"]
        self.assertEqual(len(portable), 1, "portable terminal cases must execute once")
        self.assertEqual(portable[0][4:], ["--", "--skip", PUBLICATION[0], "--skip", PUBLICATION[1]])
        namespace = [call for call in host_calls if call[3] == "terminal_repository_publication"]
        self.assertEqual(len(namespace), int(supervision))
        if supervision:
            self.assertEqual(namespace[0][4:], [*("--require-case=" + name for name in PUBLICATION), "--", "--ignored"])

    def test_default_os_rows_only_select_portable_terminal_behavior(self) -> None:
        # P1 Windows, P2 macOS, P3 default Linux: no Namespace claim.
        for system in ("MINGW64_NT-10.0", "Darwin", "Linux"):
            with self.subTest(system=system):
                code, calls = select(system, ())
                self.assertEqual(code, 0)
                self.assert_terminal_plan(calls, False)
                self.assert_realization_owner_plan(calls)
                self.assert_claimed_materialization_plan(calls)

    def test_linux_supervision_requires_both_real_publication_cases(self) -> None:
        # P4 Linux plus explicit substrate gate: both names and ignored mode.
        code, calls = select("Linux", ("--linux-supervision",))
        self.assertEqual(code, 0)
        self.assert_terminal_plan(calls, True)
        self.assert_realization_owner_plan(calls)
        self.assert_claimed_materialization_plan(calls)

    def test_each_claimed_materialization_floor_cannot_disappear_or_select_only_ignored(self) -> None:
        source = (ROOT / GATE).read_text(encoding="utf-8")
        code, calls = select("MINGW64_NT-10.0", ())
        self.assertEqual(code, 0)
        self.assert_claimed_materialization_plan(calls)
        for name in CLAIMED_MATERIALIZATION:
            floor = "--require-case=tests::revocation_wait::" + name
            self.assertEqual(source.count(floor), 1)
            with self.subTest(removed=name):
                code, calls = select("MINGW64_NT-10.0", (), gate_source=source.replace(floor, ""))
                self.assertEqual(code, 0)
                with self.assertRaises(AssertionError):
                    self.assert_claimed_materialization_plan(calls)
        original = "--require-case=tests::revocation_wait::" + CLAIMED_MATERIALIZATION[-1]
        code, calls = select("MINGW64_NT-10.0", (), gate_source=source.replace(original, original + " -- --ignored"))
        self.assertEqual(code, 0)
        with self.assertRaises(AssertionError):
            self.assert_claimed_materialization_plan(calls)

    def test_non_linux_supervision_fails_before_any_test_selection(self) -> None:
        # P5/P6 unsupported OS: fail before even the portable run starts.
        for system in ("MINGW64_NT-10.0", "Darwin"):
            with self.subTest(system=system):
                code, calls = select(system, ("--linux-supervision",))
                self.assertEqual(code, 2)
                self.assertEqual(calls, [])

    def test_invalid_or_duplicate_options_fail_before_selection(self) -> None:
        # P7/P8 unknown or repeated option cannot silently weaken the matrix.
        for arguments in (("--unknown",), ("--linux-supervision", "--linux-supervision")):
            with self.subTest(arguments=arguments):
                code, calls = select("Linux", arguments)
                self.assertEqual(code, 2)
                self.assertEqual(calls, [])


def self_test() -> None:
    result = unittest.TextTestRunner().run(unittest.defaultTestLoader.loadTestsFromTestCase(PortabilitySelectionTests))
    if not result.wasSuccessful():
        raise AssertionError("TrustedHost portability selection matrix failed")


if __name__ == "__main__":
    unittest.main()
