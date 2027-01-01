"""Decision-table tests for the qualification shared by CI and packaging."""

import copy
import contextlib
import hashlib
import io
import json
import os
import re
import shlex
import shutil
import tempfile
from pathlib import Path
import subprocess
import sys
import unittest
import _strict_unittest as strict_unittest
from _native_shell import bash_executable
from unittest import mock

import check_feature_coverage
import formal_ledger

from formal_profile import guardrail_results, profile_result, resolve_obligations


def fixture():
    row = {
        "id": "run.safe", "formalizable": True,
        "claim_scope": "repository_safety", "proof_grade": "production_kernel_proved",
        "proof_harnesses": ["safe"], "production_entrypoints": ["crates/owner/src/lib.rs"],
    }
    feature = {
        "id": "run", "criticality": "P0",
        "requirements": [{"kind": "safety", "repository_controlled": True,
                          "obligation_prefixes": ["run"], "obligations": ["run.safe"]}],
    }
    return {"features": [feature]}, {"obligations": [row]}


class ProfileTests(unittest.TestCase):
    def test_evidence_namespaces_require_their_existing_product_journeys(self):
        # J1 explicit obligation / exact namespace + existing product journey
        # => complete. J2 remove its edge => reject the disconnected proof even
        # when model and Rust files still exist. J3 remove the journey stage =>
        # reject the disconnected feature. Cross J1-J3 with Worker authority,
        # Memory invalidation and retained Memory participants: a neighboring
        # `worker` / `memory` prefix cannot consume the underscore namespace.
        # Shared baseline and journey-stage controls run once per distinct
        # graph. This exercises the canonical checker with only JSON varied;
        # it verifies assurance wiring, not Rust refinement or model validity.
        checker = check_feature_coverage
        original_load = checker.load_json
        current = original_load(checker.FEATURES)
        with mock.patch.object(sys, "argv", [str(checker.__file__), "--require-complete"]), contextlib.redirect_stdout(io.StringIO()):
            checker.main()  # J1: one green baseline for all linked namespaces.
        checked_stages = set()
        for feature_id, requirement_id, field, edge, obligation in [
            ("worker.remote_execution", "remote_protocol", "obligations",
             "worker_authority.independent_evidence_never_extends_expired_proof",
             "worker_authority.independent_evidence_never_extends_expired_proof"),
            ("resource.memory", "memory_consistency", "obligation_prefixes",
             "memory_invalidation", "memory_invalidation.listener_cleanup_is_owned_and_joined"),
            ("resource.memory", "memory_consistency", "obligation_prefixes",
             "memory_participant", "memory_participant.live_provider_retains_pending_and_failed_operations"),
        ]:
            for rule in ("missing-obligation", "missing-stage"):
                if rule == "missing-stage":
                    if feature_id in checked_stages:
                        continue
                    checked_stages.add(feature_id)
                with self.subTest(obligation=obligation, rule=rule):
                    features = copy.deepcopy(current)
                    feature = next(row for row in features["features"] if row["id"] == feature_id)
                    requirement = next(row for row in feature["requirements"] if row["id"] == requirement_id)
                    self.assertIn(edge, requirement[field])
                    if rule == "missing-obligation":
                        requirement[field].remove(edge)
                    elif rule == "missing-stage":
                        for journey in features["product_journeys"]:
                            journey["stages"] = [stage for stage in journey["stages"] if stage != feature_id]
                    def load(path):
                        return features if path == checker.FEATURES else original_load(path)
                    errors = io.StringIO()
                    with mock.patch.object(checker, "load_json", side_effect=load), mock.patch.object(sys, "argv", [str(checker.__file__), "--require-complete"]), contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(errors):
                        with self.assertRaises(SystemExit) as stopped:
                            checker.main()
                        self.assertEqual(stopped.exception.code, 1)
                        self.assertIn(obligation if rule == "missing-obligation" else feature_id, errors.getvalue())

    def test_assumption_and_boundary_ledgers_reject_their_own_drift(self):
        # A1 an evidenced external assumption reopened => completion gap; A2 one
        # that loses its fail-closed contract => refusal naming it. B1 a residual
        # boundary row removed => its exact missing RID; B2 an invented row =>
        # its exact extra RID. Only the JSON varies; each checker runs as-is.
        checker = check_feature_coverage
        original_load = checker.load_json
        current = original_load(checker.ASSUMPTIONS)
        first = current["assumptions"][0]["id"]
        for rule, change, expected in (
            ("A1", lambda row: row.update(status="open"),
             "completion required but gaps remain: requirements=0, assumptions=1"),
            ("A2", lambda row: row.pop("fail_closed_behavior"), f"{first} has no fail_closed_behavior"),
        ):
            assumptions = copy.deepcopy(current)
            change(assumptions["assumptions"][0])

            def load(path, assumptions=assumptions):
                return assumptions if path == checker.ASSUMPTIONS else original_load(path)
            errors = io.StringIO()
            with self.subTest(rule=rule), mock.patch.object(checker, "load_json", side_effect=load), \
                    mock.patch.object(sys, "argv", [str(checker.__file__), "--require-complete"]), \
                    contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(errors):
                with self.assertRaises(SystemExit) as stopped:
                    checker.main()
                self.assertEqual(stopped.exception.code, 1)
                self.assertIn(expected, errors.getvalue())

        import check_proof_boundaries as boundaries
        original_read = boundaries.read
        ledger = original_read("formal/proof-boundaries.json")
        removed = copy.deepcopy(ledger)
        missing = removed["boundaries"].pop()["requirement_id"]
        invented = copy.deepcopy(ledger)
        invented["boundaries"].append(dict(invented["boundaries"][0], requirement_id="invented.requirement.boundary"))
        for rule, value, expected in (
            ("B1", removed, f"missing ['{missing}']"),
            ("B2", invented, "extra ['invented.requirement.boundary']"),
        ):
            def read(path, value=value):
                return value if path == "formal/proof-boundaries.json" else original_read(path)
            with self.subTest(rule=rule), mock.patch.object(boundaries, "read", side_effect=read):
                with self.assertRaises(SystemExit) as stopped:
                    boundaries.main()
                self.assertIn(expected, str(stopped.exception.code))

    def test_readme_does_not_duplicate_live_proof_measurements(self):
        # D1 source/model changes make copied proof counts and state-space tables
        # stale; D2 the ledger CLI and exact-invocation reports remain canonical.
        # Require D2 and reject both old D1 forms. This is a documentation drift
        # gate, not evidence that the displayed invocation actually passed.
        root = Path(__file__).resolve().parents[2]
        text = (root / "formal/README.md").read_text()
        self.assertIn("check_formal_coverage.py --json", text)
        self.assertIn("target/test-timings/formal-run.json", text)
        self.assertIsNone(re.search(r"(?m)^- .*: [0-9]+/[0-9]+\.", text))
        self.assertNotIn("| Model | Generated | Distinct |", text)

    def test_requirement_selection_is_exact_and_deduplicated(self):
        # C1 criticality=P0/P1/P2; C2 safety/other; C3 self/external owner.
        # R1 only P0+safety+self contributes. A mandatory anchor keeps the
        # denominator nonempty, independently exposing all 12 selection rows.
        for criticality in ("P0", "P1", "P2"):
            for kind in ("safety", "functional"):
                for controlled in (True, False):
                    with self.subTest(criticality=criticality, kind=kind, controlled=controlled):
                        features, coverage = fixture()
                        candidate = copy.deepcopy(features["features"][0])
                        candidate.update(id="candidate", criticality=criticality)
                        candidate["requirements"][0].update(
                            kind=kind, repository_controlled=controlled,
                            obligation_prefixes=["candidate"], obligations=["candidate.safe"],
                        )
                        features["features"].append(candidate)
                        coverage["obligations"].append(dict(coverage["obligations"][0], id="candidate.safe"))
                        selected = criticality == "P0" and kind == "safety" and controlled
                        result = profile_result(features, coverage)
                        self.assertEqual(result["required_obligations"], 1 + selected)
                        self.assertTrue(result["eligible"])

    def test_missing_duplicate_external_and_empty_denominators_fail(self):
        # C1 valid baseline; C2 each independently malformed reference/domain.
        # R1 C1=>qualification; R2 any C2=>error, never vacuous eligibility.
        def duplicate(f, c):
            c["obligations"].append(dict(c["obligations"][0]))
        def missing(f, c):
            f["features"][0]["requirements"][0]["obligations"] = ["missing"]
        def prefix(f, c):
            f["features"][0]["requirements"][0]["obligation_prefixes"] = ["ru"]
        def empty(f, c):
            f["features"] = []
        def external(f, c):
            c["obligations"][0].update(formalizable=False, claim_scope="external_assumption")
        def empty_requirement(f, c):
            f["features"][0]["requirements"][0].update(obligation_prefixes=[], obligations=[])
        for mutation in (duplicate, missing, prefix, empty, external, empty_requirement):
            with self.subTest(mutation=mutation.__name__):
                features, coverage = fixture()
                mutation(features, coverage)
                with self.assertRaises(ValueError):
                    profile_result(features, coverage)

    def test_proof_grade_does_not_promote_models_traces_or_missing_harnesses(self):
        # C1 direct/model/theorem/trace/unknown; C2 direct inputs complete.
        # R1 direct+C2 qualifies structurally (not proof-run success); R2 model
        # and theorem remain gaps; R3 trace relabeling/unknown/incomplete errors.
        for grade in ("production_kernel_proved", "abstract_model_checked",
                      "abstract_theorem_proved", "implementation_refined", "invented"):
            with self.subTest(grade=grade):
                features, coverage = fixture()
                coverage["obligations"][0]["proof_grade"] = grade
                if grade in {"implementation_refined", "invented"}:
                    with self.assertRaises(ValueError):
                        profile_result(features, coverage)
                else:
                    result = profile_result(features, coverage)
                    self.assertEqual(result["eligible"], grade == "production_kernel_proved")
                    self.assertEqual(result["gaps"], [] if result["eligible"] else ["run.safe"])
        for field in ("proof_harnesses", "production_entrypoints"):
            features, coverage = fixture()
            coverage["obligations"][0].pop(field)
            with self.subTest(field=field), self.assertRaises(ValueError):
                profile_result(features, coverage)

    def test_direct_grade_rejects_stale_whole_row_abstract_claims(self):
        # Causes: C1 direct/non-direct grade; C2 bounds describe either the
        # whole row as still abstract/model-linked or only an explicit residual
        # subsystem boundary. Effects: R1 direct+C2-whole rejects contradictory
        # authority; R2 direct+C2-residual remains valid; R3 a model grade may
        # accurately retain its abstract description. This lint changes no
        # proof result and does not infer scope from ordinary words such as
        # "abstract state" or from a named external limitation.
        features, coverage = fixture()
        row = coverage["obligations"][0]
        for obsolete in (
            "The whole obligation remains abstract-model checked.",
            "The whole obligation is not upgraded.",
        ):
            row["bounds"] = [obsolete]
            with self.subTest(obsolete=obsolete), self.assertRaisesRegex(
                ValueError, "contradicts"
            ):
                profile_result(features, coverage)

        row["bounds"] = [
            "Fair scheduling and external termination remain abstract or external evidence."
        ]
        self.assertTrue(profile_result(features, coverage)["eligible"])

        row["proof_grade"] = "abstract_model_checked"
        row["bounds"] = ["The row remains abstract_model_checked."]
        self.assertFalse(profile_result(features, coverage)["eligible"])

    def test_prefix_does_not_capture_similar_names_or_external_assumptions(self):
        # C1 exact dotted prefix; C2 lexical neighbor; C3 external member.
        # Only formalizable C1 is selected; explicit identities remain exact.
        rows = {"run.safe": {"formalizable": True},
                "runner.safe": {"formalizable": True},
                "run.external": {"formalizable": False}}
        self.assertEqual(resolve_obligations({"obligation_prefixes": ["run"]}, rows, "owner"), {"run.safe"})

    def test_target_guardrail_profiles_reuse_exact_feature_requirements(self):
        # Cause/effect graph: C1 exact feature/requirement coordinate exists;
        # C2 it is repository-controlled safety; C3 its obligation is direct;
        # C4 deployment assumptions are declared. E1 produces one deduplicated
        # diagnostic without owning target status. E2 C3 false retains the exact
        # gap. E3 missing/duplicate/malformed coordinates or C2 false reject.
        #
        # | Rule | C1 | C2 | C3 | C4 | Effect |
        # |---|---|---|---|---|---|
        # | G1 | T | T | T | T | eligible + assumption |
        # | G2 | T | T | F | T | exact gap |
        # | G3 | F | * | * | * | reject |
        # | G4 | T | F | * | * | reject |
        features, coverage = fixture()
        features["features"][0]["requirements"][0]["assumptions"] = ["external.runtime"]
        features["guardrail_promotions"] = [{
            "id": "G42",
            "requirements": [{"feature": "run", "requirement": None}],
        }]
        # The fixture requirement needs a stable id because target profiles use
        # exact coordinates instead of repeating obligation prefixes.
        features["features"][0]["requirements"][0]["id"] = "safety"
        features["guardrail_promotions"][0]["requirements"][0]["requirement"] = "safety"
        direct = profile_result(features, coverage)["guardrails"]["G42"]
        self.assertTrue(direct["eligible"], "G1/E1")
        self.assertEqual(direct["deployment_assumptions"], ["external.runtime"], "G1/E1")

        coverage["obligations"][0]["proof_grade"] = "abstract_model_checked"
        modeled = profile_result(features, coverage)["guardrails"]["G42"]
        self.assertEqual(modeled["gaps"], ["run.safe"], "G2/E2")

        for mutation in (
            lambda value: value["guardrail_promotions"][0]["requirements"][0].update(requirement="missing"),
            lambda value: value["guardrail_promotions"][0]["requirements"].append(
                {"feature": "run", "requirement": "safety"}
            ),
            lambda value: value["guardrail_promotions"][0]["requirements"][0].update(extra=True),
            lambda value: value["features"][0]["requirements"][0].update(kind="functional"),
        ):
            candidate = copy.deepcopy(features)
            mutation(candidate)
            with self.subTest(mutation=mutation), self.assertRaises(ValueError):
                guardrail_results(candidate, {"run.safe": coverage["obligations"][0]})

    def test_strict_formal_runner_requires_exact_g42_and_g43_guardrails(self):
        # Cause/effect decision table: C1 the sole coverage invocation exists;
        # C2 evidence completeness is required; C3 exact G42 is required once;
        # C4 exact G43 is required once. R1 all true=>the strict runner is wired;
        # R2 any false, duplicate, renamed, or parallel invocation=>this source
        # test fails before tools run. Runtime proof execution remains owned by
        # check_formal.sh and its exact-SHA formal-run receipt.
        root = Path(__file__).resolve().parents[2]
        source = (root / "scripts/ci/check_formal.sh").read_text()
        invocations = []
        for command in source.replace("\\\n", " ").splitlines():
            tokens = shlex.split(command, comments=True)
            if tokens[:2] == ["python3", "scripts/ci/check_formal_coverage.py"]:
                invocations.append(tokens)
        self.assertEqual(
            invocations,
            [[
                "python3",
                "scripts/ci/check_formal_coverage.py",
                "--require-complete",
                "--require-guardrail",
                "G42",
                "--require-guardrail",
                "G43",
            ]],
            "R1 requires one exact fail-closed G42/G43 qualification boundary",
        )

    def test_replacement_chain_gate_uses_the_qualified_tlc_budget(self):
        # Chain-gate cause/effect table: C1 the four-generation configuration
        # has exactly one official call; C2 that call uses the existing process
        # deadline; C3 heap/workers match the green mutation baseline. E1 the
        # full model may publish evidence only after completing within the
        # reviewed 1800s/4096MiB/eight-worker budget; E2 a missing, duplicate,
        # unbounded, or weaker call is rejected before a long formal run.
        # R1=C1+C2+C3 -> E1; R2=otherwise -> E2. The deadline helper's real
        # exit-124 and process-group cleanup are owned by test_deadline.py.
        root = Path(__file__).resolve().parents[2]
        gate = (root / "scripts/ci/check_formal.sh").read_text()
        commands = [
            shlex.split(line, comments=True)
            for line in gate.replace("\\\n", " ").splitlines()
            if "formal/tla/SessionExecutionReplacementChain.cfg" in line
            and not line.lstrip().startswith("#")
        ]
        self.assertEqual(len(commands), 1, "R2: exactly one official Chain call")
        # C2 includes the existing required executor's transitive import: the
        # same deadline owner is required, without sourcing it twice here.
        from formal_plan import script_closure
        self.assertIn("scripts/ci/_deadline.sh",
                      script_closure(root, ("scripts/ci/check_formal.sh",)),
                      "R2: reuse the shared deadline owner")
        self.assertEqual(commands[0], [
            "tlc_model", "run_with_deadline", "1800", "java",
            "-Xmx4096m",
            "-XX:+UseParallelGC", "-jar", "$tla_jar", "-workers", "8",
            "-metadir", "$tlc_state_root/session-execution-replacement-chain",
            "-config", "formal/tla/SessionExecutionReplacementChain.cfg",
            "formal/tla/SessionExecutionReplacement.tla",
        ], "R2: official Chain command must match the green mutation baseline")

    def test_tlc_queue_runs_models_concurrently_without_changing_any_verdict(self):
        """The TLC runner's decision table, on stand-in models.

        | Rule | cause                                   | effect                                   |
        |------|-----------------------------------------|------------------------------------------|
        | Q1   | AWAKEN_TLC_JOBS=N                        | never more than N models at once         |
        | Q2   | a model under run_with_deadline         | runs alone, before the pool: its budget  |
        |      |                                         | was qualified without contention         |
        | Q3   | a model authored with -workers          | runs in its own lane, one at a time, so  |
        |      |                                         | at most one large heap exists; with one  |
        |      |                                         | job it starts before one-worker models   |
        | Q4   | (always)                                | output replayed in authored order        |
        | Q5   | models fail                             | the first authored failure's own status, |
        |      |                                         | stage tlc, naming its configuration      |
        | Q6   | AWAKEN_TLC_JOBS is not a positive count | refused with 2 before any model runs     |
        """
        root = Path(__file__).resolve().parents[2]
        gate = (root / "scripts/ci/check_formal.sh").read_text()
        start = gate.index("tlc_queue=()\n")
        end = gate.index("\n}\n", gate.index("tlc_run_queue() {")) + 3
        runner = gate[start:end]
        self.assertIn('tlc_model java -XX:+UseParallelGC -jar "$tla_jar" -workers 8 \\\n'
                      '    -metadir "$tlc_state_root/session-realization-mutex"', gate)
        with tempfile.TemporaryDirectory() as temporary:
            events = Path(temporary) / "events"
            script = Path(temporary) / "run.sh"
            script.write_text(
                "set -euo pipefail\nformal_tier=full\nformal_tmp_root=" + shlex.quote(temporary) + "\n"
                'events=' + shlex.quote(str(events)) + "\n"
                'model() { printf "start %s %s\\n" "$1" "$(date +%s%N)" >> "$events"; sleep 0.3;'
                ' printf "end %s %s\\n" "$1" "$(date +%s%N)" >> "$events"; echo "output of $1";'
                ' case "$1" in fail*) return "${1#fail}";; esac; }\n'
                'java() { model "${@: -1}"; }\n'
                'run_with_deadline() { shift; "$@"; }\n'
                + runner +
                "tlc_model java -x a\ntlc_model java -x fail12\ntlc_model run_with_deadline 300 java -workers 8 d1\n"
                "tlc_model java -workers 8 w1\ntlc_model java -x b\ntlc_model java -x fail13\n"
                "tlc_model java -workers auto w2\ntlc_model java -x c\ntlc_model run_with_deadline 600 java d2\n"
                "tlc_run_queue\n")

            def run(jobs):
                events.unlink(missing_ok=True)
                result = subprocess.run(["bash", str(script)], capture_output=True, text=True,
                                        env=dict(os.environ, AWAKEN_TLC_JOBS=jobs))
                rows = [line.split() for line in events.read_text().splitlines()] if events.exists() else []
                return result, rows

            result, rows = run("3")
            self.assertEqual(result.returncode, 12, result.stderr)  # Q5
            self.assertIn("TLC model failed (exit 12)", result.stderr)
            self.assertEqual([line.removeprefix("output of ") for line in result.stdout.split()
                              if line not in ("output", "of")],
                             ["a", "fail12", "d1", "w1", "b", "fail13", "w2", "c", "d2"], "Q4")
            spans = {}
            for kind, name, stamp in rows:
                spans.setdefault(name, [0, 0])[kind == "end"] = int(stamp)
            def overlapping(name):
                begin, finish = spans[name]
                return [other for other, (b, f) in spans.items() if other != name and b < finish and begin < f]
            self.assertEqual(overlapping("d1") + overlapping("d2"), [], "Q2 deadline-bound models run alone")
            starts = sorted(spans, key=lambda name: spans[name][0])
            self.assertEqual(starts[:2], ["d1", "d2"], "Q2 deadline-bound models run first")
            # Q1 the most models running at one instant, by a sweep over every start and end.
            moments = sorted([(begin, 1) for begin, _ in spans.values()] + [(finish, -1) for _, finish in spans.values()],
                             key=lambda event: (event[0], event[1]))
            running = peak = 0
            for _, change in moments:
                running += change
                peak = max(peak, running)
            self.assertEqual(peak, 3, "Q1 the pool runs up to, and never more than, three models")
            self.assertNotIn("w2", overlapping("w1"), "Q3 the large-heap models never run together")
            # Q3 on one job the launch order is the start order: deadline-bound,
            # then -workers models, then the rest, each in authored order.
            result, rows = run("1")
            self.assertEqual([name for kind, name, _ in rows if kind == "start"],
                             ["d1", "d2", "w1", "w2", "a", "fail12", "b", "fail13", "c"], "Q3")
            result, rows = run("0")
            self.assertEqual((result.returncode, rows), (2, []), "Q6")

    def test_tlc_parallel_parsers_keep_standard_module_scratch_per_model(self):
        """TLC parser cause/effect table: P1 two ordinary models run together;
        P2 a deadline model carries the former shared Java tmp setting.
        Each parses a same-named standard module into its own directory and
        returns 0; neither process can remove or overwrite the other's input.
        P1/P2 without isolation would share scratch and fail the sentinel.
        The queue still owns budgets, ordering, and the original model result.
        """
        root = Path(__file__).resolve().parents[2]
        gate = (root / "scripts/ci/check_formal.sh").read_text()
        start = gate.index("tlc_queue=()\n")
        end = gate.index("\n}\n", gate.index("tlc_run_queue() {")) + 3
        runner = gate[start:end]
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary)
            script = work / "run.sh"
            script.write_text(
                "set -euo pipefail\nformal_tier=full\n"
                "formal_tmp_root=" + shlex.quote(str(work / "tmp")) + "\n"
                'tlc_state_root="$formal_tmp_root/tlc-states"\n'
                'run_with_deadline() { shift; "$@"; }\n'
                'java() {\n'
                '  local arg model="${@: -1}" scratch="$tlc_state_root/shared"\n'
                '  for arg in "$@"; do\n'
                '    case "$arg" in -Djava.io.tmpdir=*) scratch="${arg#*=}";; esac\n'
                '  done\n'
                '  mkdir -p "$scratch"\n'
                '  printf "%s\\n" "$model" > "$scratch/Standard.tla"\n'
                '  sleep 0.2\n'
                '  [ "$(cat "$scratch/Standard.tla")" = "$model" ]\n'
                '}\n'
                + runner
                + 'tlc_model run_with_deadline 30 java -Djava.io.tmpdir="$tlc_state_root" '
                '-jar fixture.jar -metadir "$tlc_state_root/c" -config c.cfg c.tla\n'
                'tlc_model java -jar fixture.jar -metadir "$tlc_state_root/a" -config a.cfg a.tla\n'
                'tlc_model java -jar fixture.jar -metadir "$tlc_state_root/b" -config b.cfg b.tla\n'
                'tlc_run_queue\n'
            )
            result = subprocess.run(["bash", str(script)], capture_output=True, text=True,
                                    env=dict(os.environ, AWAKEN_TLC_JOBS="2"))
            self.assertEqual(result.returncode, 0, result.stderr)
            scratch = work / "tmp/tlc-states/java-tmp"
            self.assertEqual(
                {entry.name: (entry / "Standard.tla").read_text().strip()
                 for entry in scratch.iterdir()},
                {"0": "c.tla", "1": "a.tla", "2": "b.tla"},
            )

    def test_tlc_runner_reuses_only_an_identical_recorded_pass(self):
        """The TLC verdict store, through the real runner and tlc_verdicts.py.

        | Rule | cause                                         | effect                                  |
        |------|-----------------------------------------------|-----------------------------------------|
        | V1   | pr run, empty store                           | every model runs; only passes recorded, |
        |      |                                               | never the first or a later failure      |
        | V2   | pr run, every input unchanged                 | passed models reused in their authored  |
        |      |                                               | place; the failing model runs again     |
        | V3   | a module the model reaches changed            | that model runs again; others reused    |
        | V4   | the full tier, or AWAKEN_TLC_VERDICTS=0       | every model runs; the store is not read |
        | V5   | the store cannot be written                   | every model runs; the verdict is the    |
        |      |                                               | models' own, nothing else fails         |
        """
        root = Path(__file__).resolve().parents[2]
        gate = (root / "scripts/ci/check_formal.sh").read_text()
        start = gate.index("tlc_queue=()\n")
        end = gate.index("\n}\n", gate.index("tlc_run_queue() {")) + 3
        runner = gate[start:end]
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary)
            (work / "scripts/ci").mkdir(parents=True)
            (work / "scripts/ci/tlc_verdicts.py").symlink_to(root / "scripts/ci/tlc_verdicts.py")
            tla = work / "formal/tla"
            tla.mkdir(parents=True)
            (tla / "Kernel.tla").write_text("---- MODULE Kernel ----\nK == 1\n====\n")
            for name in ("A", "B", "C", "D"):
                extends = "EXTENDS Kernel\n" if name == "A" else ""
                (tla / f"{name}.tla").write_text(f"---- MODULE {name} ----\n{extends}====\n")
                (tla / f"{name}.cfg").write_text("INVARIANT I\n")
            (work / "tla2tools.jar").write_bytes(b"jar")
            events = work / "events"
            java = work / "bin/java"
            java.parent.mkdir()
            java.write_text("#!/bin/sh\n"
                            'if [ "$1" = -version ]; then echo "openjdk version 21" >&2; exit 0; fi\n'
                            'for last; do :; done\n'
                            'echo "ran $last" >> ' + shlex.quote(str(events)) + "\n"
                            'echo "output of $last"\n'
                            'case "$last" in *B.tla) exit 12;; *D.tla) exit 13;; esac\n')
            java.chmod(0o755)
            script = work / "run.sh"
            models = "".join(
                f'tlc_model {prefix}java -jar "$tla_jar" -metadir "$tlc_state_root/{name}" '
                f"-config formal/tla/{name}.cfg formal/tla/{name}.tla\n"
                for prefix, name in (("", "A"), ("", "B"), ("run_with_deadline 300 ", "C"), ("", "D")))
            script.write_text(
                "set -euo pipefail\nformal_tier=\"$TIER\"\n"
                "formal_tmp_root=" + shlex.quote(str(work / "tmp")) + "\n"
                'tlc_state_root="$formal_tmp_root/tlc-states"\n'
                "original_java=" + shlex.quote(str(java)) + "\n"
                "tla_jar=" + shlex.quote(str(work / "tla2tools.jar")) + "\n"
                'PATH="' + str(java.parent) + ':$PATH"\n'
                'run_with_deadline() { shift; "$@"; }\n' + runner + models + "tlc_run_queue\n")
            store = work / "store"

            def run(tier="pr", **env):
                events.unlink(missing_ok=True)
                result = subprocess.run(
                    ["bash", str(script)], cwd=work, capture_output=True, text=True,
                    env=dict(os.environ, TIER=tier, AWAKEN_TLC_JOBS="2",
                             AWAKEN_TLC_VERDICT_DIR=str(store), **env))
                ran = sorted(Path(line.split()[1]).stem for line in events.read_text().splitlines()) \
                    if events.exists() else []
                return result, ran

            result, ran = run()
            self.assertEqual((result.returncode, ran), (12, ["A", "B", "C", "D"]), "V1 " + result.stderr)
            self.assertEqual(len([entry for entry in store.iterdir() if entry.suffix == ".json"]), 2, "V1 only the two passes are recorded, not a later failure")
            result, ran = run()
            self.assertEqual((result.returncode, ran), (12, ["B", "D"]), "V2 " + result.stderr)
            lines = result.stdout.splitlines()
            self.assertTrue(lines[0].startswith("TLC verdict reused: formal/tla/A.cfg"), lines)
            self.assertEqual(lines[1], "output of formal/tla/B.tla", "V2 authored order")
            self.assertTrue(lines[2].startswith("TLC verdict reused: formal/tla/C.cfg"), lines)
            self.assertIn("TLC: 4 models, 2 reused from recorded passes, 2 checked", result.stdout)
            self.assertIn("TLC model failed (exit 12)", result.stderr)
            (tla / "Kernel.tla").write_text("---- MODULE Kernel ----\nK == 2\n====\n")
            result, ran = run()
            self.assertEqual((result.returncode, ran), (12, ["A", "B", "D"]), "V3 " + result.stderr)
            for label, outcome in (("V4 full tier", run("full")),
                                   ("V4 opted out", run(AWAKEN_TLC_VERDICTS="0"))):
                self.assertEqual((outcome[0].returncode, outcome[1]), (12, ["A", "B", "C", "D"]), label)
                self.assertNotIn("reused", outcome[0].stdout, label)
            (work / "not-a-directory").write_text("")
            store = work / "not-a-directory"
            result, ran = run()
            self.assertEqual((result.returncode, ran), (12, ["A", "B", "C", "D"]), "V5 " + result.stderr)
            self.assertIn("not recorded", result.stderr, "V5")

    def test_k8s_observation_gate_uses_the_qualified_tlc_budget(self):
        # KCI cause/effect table: C1 the complete three-generation/two-container
        # configuration has exactly one official call; C2 it keeps the reviewed
        # 300s/4096MiB/eight-worker budget (the former 1024MiB/one-worker run
        # exceeded 300s). R1 C1+C2 => the full model is checked within budget;
        # R2 a missing, duplicate, unbounded or weaker call fails here.
        root = Path(__file__).resolve().parents[2]
        gate = (root / "scripts/ci/check_formal.sh").read_text()
        commands = [shlex.split(line, comments=True)
                    for line in gate.replace("\\\n", " ").splitlines()
                    if "formal/tla/K8sProcessObservation.cfg" in line
                    and not line.lstrip().startswith("#")]
        self.assertEqual(commands, [[
            "tlc_model", "run_with_deadline", "300", "java",
            "-Xmx4096m",
            "-XX:+UseParallelGC", "-jar", "$tla_jar", "-workers", "8",
            "-metadir", "$tlc_state_root/k8s-process-observation",
            "-config", "formal/tla/K8sProcessObservation.cfg",
            "formal/tla/K8sProcessObservation.tla",
        ]], "R2: one qualified K8s model call")

    def test_native_witness_commands_follow_their_current_owners(self):
        # C1 a stale selected filter can exit0 with no Rust test; C2 one empty
        # target can accompany real tests in the SAME Cargo call; C3 ownership
        # moved, and a neighboring match cannot replace the original witness.
        # R1 every direct witness uses the original required executor, which
        # rejects C1 and aggregates C2. R2 the original Host Loom, CLI source
        # translation and Coordinator rollout remain at their current owners.
        # R3 their caller-owned floors survive; a missing/ignored/renamed case
        # fails the existing executor even if another test matches the filter.
        # This source expectation copies no case inventory and runs no Rust;
        # the executor's existing list/run/NoTests/skip cases own that law.
        from nextest_execution import required_command as selection_commands
        root = Path(__file__).resolve().parents[2]
        source = (root / "scripts/ci/check_formal.sh").read_text()
        commands = [shlex.split(line, comments=True)
                    for line in source.replace("\\\n", " ").splitlines()]
        self.assertIn(["source", "scripts/ci/_rust_test_execution.sh"], commands,
                      "R1 reuse the existing execution/evidence owner")
        self.assertFalse(any(command[index:index + 2] == ["cargo", "test"]
                             for command in commands for index in range(len(command) - 1)),
                         "R1 every direct witness must reject an empty whole call")
        witnesses = [command[command.index("run_required_rust_tests") + 1:]
                     for command in commands if "run_required_rust_tests" in command]
        moved = [selection_commands(arguments) for arguments in witnesses
                 if any(value.startswith("binding_batch_") for value in arguments)
                 or "rollout" in arguments]
        expected = [
            ["-p", "awaken-run-executor-acp", "--features", "loom", "--lib", "binding_batch_tests"],
            ["-p", "awaken-cli", "--lib", "binding_batch_rejection_preserves_every_existing_and_absent_entry"],
            ["-p", "awaken-coordinator", "--lib", "rollout"],
        ]
        self.assertEqual([commands for commands, _ in moved],
                         [selection_commands(arguments)[0] for arguments in expected],
                         "R2 preserve the authored owner/feature/target/filter/exact argv")
        for _, required in moved:
            self.assertTrue(required, "R3 original cases are required by their caller")
            self.assertEqual(len(required), len(set(required)), "R3 no duplicated floor")

    def test_absent_guardrail_profiles_preserve_legacy_qualification(self):
        # Cause/effect graph: C1 promotion field is absent or an empty list;
        # C2 promotion field has the wrong type. E1 legacy feature requirements
        # remain valid without inventing guardrail diagnostics. E2 malformed
        # opt-in configuration fails before feature requirement indexing.
        #
        # | Rule | C1 | C2 | Effect |
        # |---|---|---|---|
        # | L1 | T | F | qualify with empty guardrails |
        # | L2 | F | T | reject malformed configuration |
        for declaration in (None, []):
            features, coverage = fixture()
            if declaration is not None:
                features["guardrail_promotions"] = declaration
            with self.subTest(declaration=declaration):
                self.assertEqual(profile_result(features, coverage)["guardrails"], {}, "L1/E1")

        features, coverage = fixture()
        features["guardrail_promotions"] = {}
        with self.assertRaises(ValueError):
            profile_result(features, coverage)

    def test_kani_loop_override_cannot_disable_or_redirect_checks(self):
        # L1 a harness tagged with a real memcmp profile is planned with exactly
        # that profile's argv. L2 a tag cannot carry Kani or CBMC options: a
        # check-disabling flag, a nonliteral/zero/foreign loop, a trailing
        # option or an unknown key is refused before any batch exists -- the
        # only option source is an audited profile, never the tag text.
        import formal_plan
        from formal_kani_options import serialize
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "crates/a/src").mkdir(parents=True)
            (root / "crates/a/Cargo.toml").write_text('[package]\nname = "a"\nversion = "0.0.0"\n')
            source = root / "crates/a/src/lib.rs"

            def tagged(tag: str) -> None:
                source.write_text(f"#[cfg(kani)]\n/// @obligation run.safe\n/// @kani {tag}\n#[kani::proof]\nfn proof() {{}}\n")

            tagged("profile=unwind-memcmp-2-v1")
            [batch] = formal_plan.batches(root, "full")
            self.assertEqual(batch.argv(), ["a", *serialize("unwind-memcmp-2-v1", "a", ["--exact", "--harness", "proof"])], "L1")
            for mutation in (
                "profile=unwind-memcmp-2-v1 --no-unwinding-checks",
                "profile=unwind-memcmp-2-v1 cbmc-args=--no-assertions",
                "profile=unwind-memcmp-0-v1",
                "profile=$PROFILE",
                "profile=unwind-memcmp-2-v1 profile=solver-z3-v1",
                "features=x;--no-assertions",
                "unwindset=foreign.0:16",
            ):
                tagged(mutation)
                with self.subTest(mutation=mutation), self.assertRaises(formal_plan.PlanError):
                    formal_plan.batches(root, "full")

    def test_plan_self_test_holds_under_a_land_replay(self):
        # land.py's re-check of main exports the failing run's replay to the
        # whole formal group (2026-11-19: every such re-check failed A1 and
        # reported main itself broken). The decision table measures its own
        # fixture diff, so it must hold with a replay that selects nothing.
        with tempfile.TemporaryDirectory() as directory:
            replay = Path(directory) / "replayed.paths"
            replay.write_bytes(b"docs/elsewhere.md\0")
            environment = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
            environment["AWAKEN_AFFECTED_REPLAY_PATHS"] = str(replay)
            run = subprocess.run([sys.executable, str(Path(__file__).with_name("formal_plan.py")), "--self-test"],
                                 capture_output=True, text=True, env=environment, timeout=300)
            self.assertEqual(run.returncode, 0, run.stderr)

    def test_erasure_profiles_follow_their_actual_frame_callers(self):
        # Scope decision table: E1 the successor preserves every field, list
        # length and both ordered optional rows through check_successor's tuple
        # frame; its real compiler and linked GOTO emit no SlicePartialEq
        # equal_same_length. E2 selection/action clone and compare complete
        # ErasureProgress rows, so their existing equality loop remains live.
        # E1 -> retain the five live pins 3/3/4/3/3 without requesting a missing
        # whole-vector function. E2 -> retain Eq4 and the existing complete argv
        # (also pinned by P3 below). Both retain the same production inputs,
        # globals 3/8, CaDiCaL, allocation/Drop and unwinding assertions. Missing
        # requested symbols still fail in the original driver's B2/B5 tests;
        # this profile scope rule never grants an allow-missing exception.
        import formal_plan
        from formal_kani_options import PROFILES
        successor = "erasure-checkpoint-successor-v1"
        selection = "erasure-progress-selection-v1"
        loops = PROFILES[successor].loops
        self.assertEqual([bound for _, bound in loops], [3, 3, 4, 3, 3], "E1 live bounds")
        self.assertFalse(any("equal_same_length" in symbol for symbol, _ in loops), "E1")
        equality = [(symbol, bound) for symbol, bound in PROFILES[selection].loops
                    if "equal_same_length" in symbol]
        self.assertEqual(len(equality), 1, "E2 retains exactly one whole-frame loop")
        self.assertEqual(equality[0][1], 4, "E2 original bound")
        planned = formal_plan.batches(Path(__file__).resolve().parents[2], "full")
        members = {profile: sorted(name for batch in planned
                                  if batch.selection.profile == profile for name in batch.names)
                   for profile in (successor, selection)}
        self.assertEqual(members[successor], [
            "erasure_verification::erasure_checkpoint_successor_preserves_all_completed_targets",
        ], "E1 only the tuple-frame caller")
        self.assertEqual(members[selection], [
            "erasure_verification::erasure_checkpoint_action_requires_all_targets_and_accountability",
            "erasure_verification::erasure_progress_selects_exact_first_pending_target",
        ], "E2 both whole-frame callers keep their original shared profile")

    def test_checked_profiles_bind_runtime_and_checker(self):
        # Cause/effect rules: P1 a known profile serializes one canonical argv
        # around the harness filter -- `-Z unstable-options`, its fixed solver,
        # the filter, then its unchanged bounds. Rust prototypes are explicitly
        # marked for per-harness semantic binding; C builtin identities stay
        # literal. A solver-only profile is
        # the solver and the filter. P2 an unknown profile, or a
        # package-bound profile used from another package, is refused before
        # any Cargo call. P3 the pinned argv of every profile: a changed loop,
        # bound, order or solver changes the digest, so it cannot drift silently.
        # P4 the actual shell runner hands every planned batch to Cargo verbatim
        # (only its Cargo/deadline port replaced by an argument recorder); a
        # failing or empty plan starts no batch and fails the gate. The isolated
        # runner receives the same existing formal artifact directory as the
        # full gate, so diagnostics cannot be skipped by this fixture.
        import formal_kani_options as options
        root = Path(__file__).resolve().parents[2]
        gate = (root / "scripts/ci/check_formal.sh").read_text()
        frozen = {
            "resume-validator-empty-object-v1": "b529eb5a54c1c51037d60360cc9d0f13df0f818c8736d183ed8baf666462c447",
            "erasure-progress-selection-v1": "95e06441f692e92fb485db8228dbf8c653dc1e76924ef0f28695a56430d523f8",
            "erasure-checkpoint-successor-v1": "1ebe2d10bfcffb6af6c1546e5edab8d13b9d7991f4c703a1594e64bad8934727",
            "fingerprint-fnv-hex-v1": "61a6161828525438e6dd18db14dac55645c7c551154a2b26dffe589cc63c1008",
            "fingerprint-sha256-hex-v1": "f39b1b6dedee755b5ba0e62275de319573f5e980e914793aa39ad486b4774e91",
            "activity-admission-height-v1": "c305af11febf35c6151344008c95f92c07a44faff4e7da56274a7ccfd4a57211",
            "activity-terminal-height-v1": "8914cec9d420ec1867134c2019c5aad401dcbba1bff496dffc271c3430125577",
            "retained-accepted-two-replay-v1": "cc4c0a0719d8dbcf68f25db66e1f76167e7dcf2d804432a6d5caa42ffbf39c47",
            "unwind-memcmp-2-v1": "7a47708ca2fa05ed3db19ffd5d390f8b60287aaff91947ce238a4c182a31530b",
            "unwind-memcmp-64-v1": "46eaff90bd3f7b0d469920c6345f769512f3c33ea4de6b29777ecd0f5e6e6588",
            "unwind-memcmp-65-v1": "d6e88e38c1eab25178f2325c4f55ed94596a4b02999dcdf40d05d8861d15c0d6",
            "minisat-unwind-memcmp-16-v1": "8407b4e9522cef116eac9248c14f3bc4c8dc3283572588127627ec018b5a6de6",
            "solver-cadical-v1": "089b9f686c4cc920ae364668d934123efed8d2c59c153b0599433eb95938dc3d",
            "solver-kissat-v1": "300a4cc29798d5984126f705cf0ff7f13b08a4f20fa31de0e8750eab2ecea038",
            "solver-minisat-v1": "a2ad2c3fc1b6f395326c604172d2521a1d31d7b1d3d41ad2dc8d3bf4e96cc1d4",
            "solver-z3-v1": "62e2845cd585558b237717cd6ebc4b2eb5298b83ef95a777af5c035f07ea08ee",
        }
        self.assertEqual(set(frozen), set(options.PROFILES), "P3 every profile is pinned")
        selection = ["--exact", "--harness", "module::harness"]
        for name, profile in options.PROFILES.items():
            package = profile.package or "any-package"
            with self.subTest(profile=name):
                argv = options.serialize(name, package, selection)
                solver = ["--solver", profile.solver] if profile.solver else []
                if profile.loops:
                    wire = argv[argv.index("--unwindset") + 1].split(",")
                    self.assertEqual(len(wire), len(profile.loops), "P1 no omitted or duplicated override")
                    for encoded, (prototype, bound) in zip(wire, profile.loops, strict=True):
                        identity, encoded_bound = encoded.rsplit(":", 1)
                        self.assertEqual(encoded_bound, str(bound), "P1 preserve bounds")
                        self.assertEqual(identity.removeprefix("@"), prototype, "P1 preserve full semantic prototype")
                        self.assertEqual(identity.startswith("@"), prototype.startswith("_R"), "P1 only Rust identities bind")
                    self.assertEqual(argv[:argv.index("--unwindset")], ["-Z", "unstable-options", *solver, *selection, "--cbmc-args"], "P1")
                else:
                    self.assertEqual(argv, [*solver, *selection], "P1")
                pinned = hashlib.sha256(json.dumps(options.serialize(name, package, []),
                                                   separators=(",", ":")).encode()).hexdigest()
                self.assertEqual(pinned, frozen[name], "P3")
                if profile.package is not None:
                    with self.assertRaisesRegex(ValueError, "is bound to package"):
                        options.serialize(name, "foreign-package", selection)
        with self.assertRaisesRegex(ValueError, "unknown Kani profile"):
            options.serialize("unknown-v1", "any-package", selection)

        runner = gate[gate.index("  run_kani() {"):gate.index("  # Present and exactly the pinned version")]
        loop = gate[gate.index('  kani_plan="$('):gate.index("  done\n", gate.index('  kani_plan="$(')) + 7]
        pinned_z3 = re.search(r'readonly z3_version="([^"]+)"', gate).group(1)
        solver_bin = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, solver_bin, True)
        (solver_bin / "z3").write_text(f"#!/bin/sh\necho '{pinned_z3}'\n")
        (solver_bin / "z3").chmod(0o755)
        z3_check = gate[gate.index("  z3_is_pinned() {"):gate.index("  }\n", gate.index("  z3_is_pinned() {")) + 4]
        planned = ["pkg-a --exact --harness a::one --harness a::two",
                   "pkg-b --lib --features x -Z unstable-options --solver z3 --exact --harness b --cbmc-args --unwindset memcmp.0:2"]
        for label, plan, status in (
            ("batches", "printf '%s\\n' " + " ".join(shlex.quote(line) for line in planned), 0),
            ("failing plan", "return 3", 3),
            ("empty plan", "return 0", 1),
        ):
            shell = (f"set -euo pipefail\nz3_version='{pinned_z3}'; kani_jobs=1; kani_batch_timeout_seconds=600; "
                     f"formal_artifact_dir={shlex.quote((solver_bin).as_posix())}; "
                     "CARGO_TARGET_DIR=/tmp/checked-profile-test; missing=0\n"
                     "formal_selection=(--tier full); formal_affected=''\n"
                     "awaken_configure_kani_driver_target() { :; }\n"
                     "run_with_deadline() { printf 'CALL'; printf ' %s' \"$@\"; printf '\\n'; }\n"
                     f"python3() {{ {plan}; }}\n" + runner + z3_check + loop)
            with self.subTest(runner=label):
                result = subprocess.run([bash_executable(), "-c", shell], cwd=root, text=True, capture_output=True,
                                        env=dict(os.environ, PATH=f"{solver_bin}{os.pathsep}{os.environ['PATH']}",
                                                 AWAKEN_FORMAL_VERBOSE="1"))
                self.assertEqual(result.returncode, status, result.stderr)
                calls = [line for line in result.stdout.splitlines() if line.startswith("CALL ")]
                if status:
                    self.assertEqual(calls, [], "P4 no batch starts without a plan")
                else:
                    self.assertEqual(calls, [
                        f"CALL 600 cargo kani -p {line.split()[0]} --output-format terse --verbose -Z unstable-options --output-into-files -j 1 "
                        + " ".join(line.split()[1:]) for line in planned
                    ], "P4 every planned batch reaches Cargo verbatim")

    def test_a_narrowed_plan_with_no_harness_is_nothing_to_verify_not_vacuous(self):
        # N1 narrowed+empty -> 0 "nothing to verify", unjudged; N2 unnarrowed+empty -> 1;
        # N3/N4 a batch ran -> vacuity judges it (fails 1 / passes 0).
        gate = (Path(__file__).resolve().parents[2] / "scripts/ci/check_formal.sh").read_text(encoding="utf-8")
        section = gate[gate.index('  kani_plan="$('):gate.index('\nelse\n  echo "skipped Kani')]
        for label, affected, plan, vacuity, status in (("N1", "b", "", 0, 0), ("N2", "", "", 0, 1),
                                                       ("N3", "b", "p --harness a", 1, 1), ("N4", "b", "p --harness a", 0, 0)):
            shell = (f"set -euo pipefail\nmissing=0; formal_artifact_dir=.; formal_selection=(); formal_affected={affected!r}\n"
                     f"run_kani() {{ :; }}\npython3() {{ case $2 in kani) printf %s {shlex.quote(plan)};; "
                     f"check) echo JUDGED; return {vacuity};; esac; }}\n" + section)
            with self.subTest(label), tempfile.TemporaryDirectory() as work:
                result = subprocess.run([bash_executable(), "-c", shell], cwd=work, text=True, capture_output=True)
                self.assertEqual((result.returncode, "JUDGED" in result.stdout), (status, bool(plan)), label)
                self.assertEqual("nothing to verify" in result.stdout, label == "N1", label)

    def test_live_checker_and_release_consume_the_same_qualification(self):
        # One real ledger is consumed through the CLI and release imports.
        # R1 their denominator, numerator and exact gaps agree, with no mocked
        # qualification function or hardcoded counter acting as the oracle.
        root = Path(__file__).resolve().parents[2]
        sys.path.insert(0, str(root / "scripts/release"))
        import verification_manifest
        self.assertIs(verification_manifest.profile_result, profile_result)
        features = json.loads((root / "formal/features.json").read_text())
        coverage = formal_ledger.load(root)
        result = profile_result(features, coverage)
        checked = json.loads(subprocess.check_output(
            [sys.executable, str(root / "scripts/ci/check_formal_coverage.py"), "--json"], text=True
        ))["verified_profile"]
        self.assertEqual(checked["required"], result["required_obligations"])
        for key in ("directly_proved_or_refined", "eligible", "gaps"):
            self.assertEqual(checked[key], result[key])


    def test_tlc_queue_bounds_jvm_heap_workers_and_memory_concurrency(self):
        """Decision table for TLC OOM bounds:
        M1 ordinary model without -Xmx -> injects -Xmx1024m before -jar
        M2 -workers model without -Xmx -> injects -Xmx4096m before -jar
        M3 explicit -Xmx model -> preserves caller heap without duplicate -Xmx
        M4 -workers auto -> bounded to clamp(nproc/4, 1, 8) (at least 1, at most 8)
        M5 low MemAvailable without AWAKEN_TLC_JOBS -> concurrency drops to 1
        """
        root = Path(__file__).resolve().parents[2]
        gate = (root / "scripts/ci/check_formal.sh").read_text()
        start = gate.index("tlc_queue=()\n")
        end = gate.index("\n}\n", gate.index("tlc_run_queue() {")) + 3
        runner = gate[start:end]
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary)
            calls = work / "calls"
            meminfo = work / "meminfo"
            meminfo.write_text("MemAvailable: 5242880 kB\n")
            script = work / "run.sh"
            script.write_text(
                "set -euo pipefail\nformal_tier=full\n"
                "formal_tmp_root=" + shlex.quote(str(work / "tmp")) + "\n"
                'tlc_state_root="$formal_tmp_root/tlc-states"\n'
                'nproc() { printf "%s\\n" "$FAKE_CPUS"; }\n'
                'java() { printf "%s\\n" "$*" >> ' + shlex.quote(str(calls)) + '; }\n'
                + runner
                + 'tlc_model java -XX:+UseParallelGC -jar fixture.jar -config a.cfg a.tla\n'
                'tlc_model java -XX:+UseParallelGC -jar fixture.jar -workers auto -config b.cfg b.tla\n'
                'tlc_model java -Xmx2048m -XX:+UseParallelGC -jar fixture.jar -workers 4 -config c.cfg c.tla\n'
                'tlc_run_queue\n'
            )
            for cpus, expected_workers in (("1", "1"), ("4", "1"), ("32", "8"), ("64", "8")):
                calls.unlink(missing_ok=True)
                env = {k: v for k, v in os.environ.items() if k != "AWAKEN_TLC_JOBS"}
                env.update(FAKE_CPUS=cpus, AWAKEN_TLC_MEMINFO_PATH=str(meminfo),
                           AWAKEN_TLC_PROC_VERSION_PATH=str(work / "non-wsl"))
                result = subprocess.run([bash_executable(), str(script)], capture_output=True, text=True, env=env)
                self.assertEqual(result.returncode, 0, result.stderr)
                lines = {line.split()[-1]: line.split() for line in calls.read_text().splitlines()}
                self.assertIn("-Xmx1024m", lines["a.tla"], "M1")
                self.assertIn("-Xmx4096m", lines["b.tla"], "M2")
                self.assertEqual(lines["b.tla"][lines["b.tla"].index("-workers") + 1], expected_workers, f"M4 cpus={cpus}")
                self.assertEqual([a for a in lines["c.tla"] if a.startswith("-Xmx")], ["-Xmx2048m"], "M3")

            # M6: WSL2 clamps explicit oversized -workers to max(2, cpus - 2).
            wsl_version = work / "wsl-version"
            wsl_version.write_text("Linux version 6.6.87.2-microsoft-standard-WSL2\n")
            wsl_script = work / "run-wsl.sh"
            wsl_script.write_text(
                "set -euo pipefail\nformal_tier=full\n"
                "formal_tmp_root=" + shlex.quote(str(work / "tmp-wsl")) + "\n"
                'tlc_state_root="$formal_tmp_root/tlc-states"\n'
                'nproc() { echo 8; }\n'
                'java() { printf "%s\\n" "$*" >> ' + shlex.quote(str(calls)) + '; }\n'
                + runner
                + 'tlc_model java -XX:+UseParallelGC -jar fixture.jar -workers 8 -config heavy.cfg heavy.tla\n'
                'tlc_run_queue\n'
            )
            calls.unlink(missing_ok=True)
            env_wsl = {k: v for k, v in os.environ.items() if k != "AWAKEN_TLC_JOBS"}
            env_wsl.update(AWAKEN_TLC_MEMINFO_PATH=str(meminfo), AWAKEN_TLC_PROC_VERSION_PATH=str(wsl_version))
            res_wsl = subprocess.run([bash_executable(), str(wsl_script)], capture_output=True, text=True, env=env_wsl)
            self.assertEqual(res_wsl.returncode, 0, res_wsl.stderr)
            wsl_tokens = calls.read_text().strip().split()
            self.assertEqual(wsl_tokens[wsl_tokens.index("-workers") + 1], "6", "M6 WSL2 clamps -workers 8 on 8 vCPU to 6")

    def test_kani_batch_queue_bounds_memory_and_serializes_same_package(self):
        """Decision table for Kani package-disjoint batch queue:
        K1 low MemAvailable (8 GiB) -> drops default batch jobs to 1 (serial)
        K2 high MemAvailable (24 GiB, 32 CPUs) -> runs disjoint packages in parallel
        K3 multiple batches of the same package -> NEVER overlap (prevents Kani 0.67 GOTO race)
        K4 output lines -> replayed in exact planned order despite out-of-order completion
        K5 failing batch -> propagates nonzero exit code and formal_failure_* metadata
        """
        root = Path(__file__).resolve().parents[2]
        gate = (root / "scripts/ci/check_formal.sh").read_text(encoding="utf-8")
        loop = gate[gate.index('  kani_plan="$('):gate.index("  done\n", gate.index('  kani_plan="$(')) + 7]
        planned = [
            "pkg-a --harness h1",
            "pkg-a --harness h2",
            "pkg-b --harness h3",
            "pkg-c --harness h4",
        ]
        plan_cmd = "printf '%s\\n' " + " ".join(shlex.quote(line) for line in planned)
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary)
            mem_low = work / "mem_low"
            mem_high = work / "mem_high"
            mem_low.write_text("MemAvailable: 8388608 kB\n")
            mem_high.write_text("MemAvailable: 25165824 kB\n")
            overlap_dir = work / "locks"
            overlap_dir.mkdir()
            active_file = work / "max_parallel"

            # K1: low memory drops concurrency to 1
            script_low = (
                "set -euo pipefail\n"
                f"formal_artifact_dir={shlex.quote(str(work))}; missing=0\n"
                "formal_selection=(--tier full); formal_affected=''\n"
                "nproc() { echo 32; }\n"
                f"python3() {{ {plan_cmd}; }}\n"
                "run_kani() { printf 'OUT %s %s\\n' \"$1\" \"$3\"; }\n"
                + loop
                + 'printf "JOBS=%s\\n" "$kani_batch_jobs"\n'
            )
            env_base = {
                k: v
                for k, v in os.environ.items()
                if k not in ("AWAKEN_KANI_BATCH_JOBS", "AWAKEN_ADMISSION_PROFILE")
            }
            res_low = subprocess.run(
                [bash_executable(), "-c", script_low],
                cwd=work, text=True, capture_output=True,
                env=dict(env_base, AWAKEN_KANI_MEMINFO_PATH=str(mem_low)),
            )
            self.assertEqual(res_low.returncode, 0, res_low.stderr)
            self.assertIn("JOBS=1", res_low.stdout, "K1 low MemAvailable must drop to 1")

            # K2/K3/K4: high memory runs disjoint packages concurrently, never overlaps same package, replays in order
            script_high = (
                "set -euo pipefail\n"
                f"formal_artifact_dir={shlex.quote(str(work))}; missing=0\n"
                "formal_selection=(--tier full); formal_affected=''\n"
                "nproc() { echo 32; }\n"
                f"python3() {{ {plan_cmd}; }}\n"
                "run_kani() {\n"
                "  local pkg=\"$1\" harness=\"$3\"\n"
                f"  local lock={shlex.quote(str(overlap_dir))}/\"$pkg.lock\"\n"
                "  if ! mkdir \"$lock\" 2>/dev/null; then\n"
                "    echo \"OVERLAP:$pkg\" >&2\n"
                "    return 99\n"
                "  fi\n"
                f"  local count=$(find {shlex.quote(str(overlap_dir))} -mindepth 1 -maxdepth 1 -type d | wc -l)\n"
                f"  printf '%s\\n' \"$count\" >> {shlex.quote(str(active_file))}\n"
                "  case \"$harness\" in h1) sleep 0.25;; h2) sleep 0.05;; h3) sleep 0.15;; h4) sleep 0.02;; esac\n"
                "  printf 'OUT %s %s\\n' \"$pkg\" \"$harness\"\n"
                "  rmdir \"$lock\"\n"
                "}\n"
                + loop
                + 'printf "JOBS=%s\\n" "$kani_batch_jobs"\n'
            )
            res_high = subprocess.run(
                [bash_executable(), "-c", script_high],
                cwd=work, text=True, capture_output=True,
                env=dict(env_base, AWAKEN_KANI_MEMINFO_PATH=str(mem_high)),
            )
            self.assertEqual(res_high.returncode, 0, res_high.stderr + res_high.stdout)
            self.assertIn("JOBS=5", res_high.stdout, "K2 24 GiB + 32 CPUs -> 5 workers")
            max_seen = max(int(x) for x in active_file.read_text().splitlines() if x.strip())
            self.assertGreaterEqual(max_seen, 2, "K2 disjoint packages must execute concurrently")
            outs = [line for line in res_high.stdout.splitlines() if line.startswith("OUT ")]
            self.assertEqual(outs, ["OUT pkg-a h1", "OUT pkg-a h2", "OUT pkg-b h3", "OUT pkg-c h4"], "K4 deterministic order")

            # K5: failing batch propagates exit code and failure metadata
            script_fail = (
                "set -euo pipefail\n"
                f"formal_artifact_dir={shlex.quote(str(work))}; missing=0\n"
                "formal_selection=(--tier full); formal_affected=''\n"
                "formal_failure_kind=''; formal_failure_stage=''; formal_failure_subject=''; formal_failure_deadline_seconds=''\n"
                "trap 'printf \"META=%s|%s|%s\\n\" \"$formal_failure_kind\" \"$formal_failure_stage\" \"$formal_failure_subject\"' EXIT\n"
                f"python3() {{ {plan_cmd}; }}\n"
                "run_kani() {\n"
                "  if [ \"$1\" = pkg-b ]; then\n"
                "    formal_failure_kind=memory-bound; formal_failure_stage=cargo-kani; formal_failure_subject=pkg-b\n"
                "    return 17\n"
                "  fi\n"
                "  return 0\n"
                "}\n"
                + loop
            )
            res_fail = subprocess.run(
                [bash_executable(), "-c", script_fail],
                cwd=work, text=True, capture_output=True,
                env=dict(env_base, AWAKEN_KANI_BATCH_JOBS="3"),
            )
            self.assertEqual(res_fail.returncode, 17, res_fail.stderr + res_fail.stdout)
            self.assertIn("META=memory-bound|cargo-kani|pkg-b", res_fail.stdout, "K5 metadata preserved")

            # K6: qualification profile respects 16 GiB admission floor, caps <= 3 below 32 GiB,
            # and allows 4 lanes on high-headroom bare-metal hosts (>=24 CPUs, >=32 GiB).
            mem_qual_low = work / "mem_qual_low"
            mem_qual_mid = work / "mem_qual_mid"
            mem_qual_high = work / "mem_qual_high"
            mem_qual_bare = work / "mem_qual_bare"
            mem_qual_low.write_text("MemAvailable: 18874368 kB\n")   # 18 GiB -> 1 lane
            mem_qual_mid.write_text("MemAvailable: 20971520 kB\n")   # 20 GiB -> 2 lanes
            mem_qual_high.write_text("MemAvailable: 25165824 kB\n")  # 24 GiB -> 3 lanes
            mem_qual_bare.write_text("MemAvailable: 35651584 kB\n")  # 34 GiB + 32 CPUs -> 4 lanes
            for label, memfile, expected_jobs in (
                ("low", mem_qual_low, "1"),
                ("mid", mem_qual_mid, "2"),
                ("high", mem_qual_high, "3"),
                ("bare", mem_qual_bare, "4"),
            ):
                res_q = subprocess.run(
                    [bash_executable(), "-c", script_low],
                    cwd=work, text=True, capture_output=True,
                    env=dict(env_base, AWAKEN_ADMISSION_PROFILE="qualification", AWAKEN_KANI_MEMINFO_PATH=str(memfile)),
                )
                self.assertEqual(res_q.returncode, 0, res_q.stderr)
                self.assertIn(f"JOBS={expected_jobs}", res_q.stdout, f"K6 qualification {label}")

    def test_kani_batch_quiets_verbose_chatter_on_pass_and_dumps_on_failure(self):
        """Log-noise decision table for run_kani:
        L1 pass + default (non-verbose) -> emits concise PASS + summary lines only
        L2 pass + AWAKEN_FORMAL_VERBOSE=1 -> streams full verbose compiler/CBMC output
        L3 fail + default (non-verbose) -> dumps full transcript and retains log file
        """
        root = Path(__file__).resolve().parents[2]
        gate = (root / "scripts/ci/check_formal.sh").read_text(encoding="utf-8")
        runner = gate[gate.index("  run_kani() {"):gate.index("  # Present and exactly the pinned version")]
        noisy_output = (
            "   Compiling awaken-fixture v0.1.0\n"
            "[info] Reachable Items: 42000\n"
            "Manual Harness Summary:\n"
            "VERIFICATION RESULT: SUCCESSFUL\n"
            "Complete - 3 successfully verified harnesses, 0 failures, 3 total.\n"
        )
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary)
            base_env = {k: v for k, v in os.environ.items() if k != "AWAKEN_FORMAL_VERBOSE"}

            def invoke(exit_code: int, verbose: str | None) -> subprocess.CompletedProcess[str]:
                artifacts = work / f"art-{exit_code}-{verbose or 'default'}"
                artifacts.mkdir()
                shell = (
                    "set -uo pipefail\n"
                    f"formal_artifact_dir={shlex.quote(artifacts.as_posix())}\n"
                    "kani_jobs=1; kani_batch_timeout_seconds=60\n"
                    "formal_failure_kind=''; formal_failure_stage=''; formal_failure_subject=''; formal_failure_deadline_seconds=''\n"
                    "awaken_configure_kani_driver_target() { :; }\n"
                    f"run_with_deadline() {{ printf %s {shlex.quote(noisy_output)}; return {exit_code}; }}\n"
                    + runner
                    + "\nrun_kani awaken-fixture --harness h1\n"
                )
                env = dict(base_env)
                if verbose is not None:
                    env["AWAKEN_FORMAL_VERBOSE"] = verbose
                return subprocess.run([bash_executable(), "-c", shell], cwd=work, text=True, capture_output=True, env=env)

            quiet_pass = invoke(0, None)
            self.assertEqual(quiet_pass.returncode, 0, quiet_pass.stderr)
            self.assertIn("Kani: awaken-fixture PASS", quiet_pass.stdout)
            self.assertIn("VERIFICATION RESULT: SUCCESSFUL", quiet_pass.stdout)
            self.assertIn("Complete - 3 successfully verified harnesses", quiet_pass.stdout)
            self.assertNotIn("Reachable Items", quiet_pass.stdout)
            self.assertNotIn("Compiling awaken-fixture", quiet_pass.stdout)

            verbose_pass = invoke(0, "1")
            self.assertEqual(verbose_pass.returncode, 0, verbose_pass.stderr)
            self.assertIn("Reachable Items: 42000", verbose_pass.stdout)
            self.assertIn("Compiling awaken-fixture", verbose_pass.stdout)

            failed = invoke(1, None)
            self.assertEqual(failed.returncode, 1)
            self.assertIn("Reachable Items: 42000", failed.stdout)
            self.assertIn("Compiling awaken-fixture", failed.stdout)


if __name__ == "__main__":
    strict_unittest.main()
