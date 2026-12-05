# Auxiliary Agent evaluation

`awaken-eval` evaluates the production Outcome Judge, Compact, and Memory
contracts without adding a second orchestration path. Live providers run through
the same ACP `RunExecutor`; production prompts and strict parsers are reused.

The three contracts remain separate:

- Judge: three-state decision accuracy, schema compliance, unsafe accepts, and
  evidence grounding;
- Compact: current-fact preservation and stale/superseded fact deletion;
- Memory extraction: durable-fact recall and forbidden-fact deletion; Memory
  selection: strict protocol, exact set, precision, and recall.

They share only execution and artifact plumbing. A good Judge score cannot hide
context loss in Compact or unsafe persistence in Memory.

## Public statistical benchmarks

Public benchmarks use separate task protocols and scorers. They are diagnostics,
not replacements for the independently adjudicated three-state Outcome release
gate:

- RewardBench 2 becomes pairwise Judge comparisons. The importer accepts one
  Hugging Face datasets-server page or an array of pages, samples round-robin by
  `subset`, and balances whether A or B is correct. Reports include Wilson 95%
  confidence intervals, per-subset accuracy, position slices, strict-schema
  compliance, and latency.
- QMSum becomes query-focused reference compaction. Reports include token
  precision/recall/F1, compression ratio, and latency. Lexical F1 is a
  reproducible diagnostic and is not a semantic-fidelity release gate. Limited
  runs round-robin across meetings rather than consuming one meeting's ordered
  query prefix.
- LoCoMo QA evidence becomes production Memory-selector cases. Annotated
  evidence turns are mixed with deterministic lexical hard negatives. This
  evaluates selector reranking; it deliberately does not claim to evaluate the
  upstream vector retriever or answer generator. Limited runs round-robin across
  conversation × QA-category strata.

Downloaded corpora and model outputs stay outside the repository. The commands
below pin dataset identities but callers should additionally record the source
revision/checksum in experiment metadata.

```bash
# RewardBench 2: fetch one or more pages. Pass a JSON array of pages for a
# statistically useful cross-subset sample; `-` reads the merged JSON from stdin.
curl -L 'https://datasets-server.huggingface.co/rows?dataset=allenai%2Freward-bench-2&config=default&split=test&offset=0&length=100' \
  -o /tmp/rewardbench2-page.json
cargo run -p awaken-eval -- benchmark-import-rewardbench2 \
  /tmp/rewardbench2-page.json /tmp/rewardbench2.json 100
cargo run -p awaken-eval -- benchmark-run-pairwise-acp \
  /tmp/rewardbench2.json /tmp/rewardbench2-acp.json \
  '["npx","-y","@agentclientprotocol/codex-acp@1.1"]'

# QMSum official checkout; the limit is an explicit cost/sample control.
cargo run -p awaken-eval -- benchmark-import-qmsum \
  /tmp/QMSum/data/ALL/test /tmp/qmsum.json 30
cargo run -p awaken-eval -- benchmark-run-compact-reference-acp \
  /tmp/qmsum.json /tmp/qmsum-acp.json \
  '["npx","-y","@agentclientprotocol/codex-acp@1.1"]'

# LoCoMo selector evaluation: 100 questions and nine hard negatives per case.
curl -L https://raw.githubusercontent.com/snap-research/locomo/main/data/locomo10.json \
  -o /tmp/locomo10.json
cargo run -p awaken-eval -- benchmark-import-locomo-memory \
  /tmp/locomo10.json /tmp/locomo-memory.json 100 9
cargo run -p awaken-eval -- memory-run-acp \
  /tmp/locomo-memory.json /tmp/locomo-memory-acp.json \
  '["npx","-y","@agentclientprotocol/codex-acp@1.1"]'
```

Offline re-scoring never calls a provider:

```bash
cargo run -p awaken-eval -- benchmark-score-pairwise DATASET OBSERVATIONS
cargo run -p awaken-eval -- benchmark-compare-pairwise DATASET LEFT RIGHT
cargo run -p awaken-eval -- benchmark-score-compact-reference DATASET OBSERVATIONS
cargo run -p awaken-eval -- memory-score DATASET OBSERVATIONS
```

## Evaluation boundaries

The Agent Judge owns only three business decisions:

- `satisfied`: the rubric is fully met;
- `needs_revision`: another Worker iteration could improve an incomplete result;
- `failed`: an explicit unrecoverable business failure or policy prohibition.

Infrastructure errors, interruption, iteration exhaustion and crash redrive are
Runtime lifecycle decisions. They remain deterministic state-machine tests and
must not be added as Judge labels.

The harness reports both exact three-class accuracy and binary
satisfied-vs-not-satisfied agreement. The binary metric is required for Claude
Code `/goal` records because `goal_status.met` has no failed/revision distinction.

## Private transcript corpora

Importers read local transcripts but write a lossy derived dataset:

- Claude Code: `attachment.type == "goal_status"`; the completion condition and
  preceding assistant deliverable become the case, while `met` is the weak label.
  The evaluator's `reason` is deliberately not copied.
- Codex: `thread_goals.status == "complete"` plus the corresponding rollout's
  `update_goal({status:"complete"})`; the post-completion final answer is the
  deliverable. These labels are positive-only and self-judged.

Both importers remove the local home prefix, omit session/provider identifiers,
deduplicate records, and tag every case `weak_oracle`. Generated private corpora
and provider outputs belong outside the repository; do not commit them.

```bash
cargo run -p awaken-eval -- outcome-import-claude \
  ~/.claude/projects /tmp/claude-goals.json 120

cargo run -p awaken-eval -- outcome-import-codex \
  ~/.codex/sessions ~/.codex/goals_1.sqlite /tmp/codex-goals.json
```

Weak-oracle agreement is diagnostic, not a release gate. Disagreements require
independent adjudication against repository state, diffs and test evidence.

## Live ACP screening

The subprocess environment is cleared by the ACP launcher. Pass only explicit
adapter configuration; normal HOME-backed provider authentication remains
available. Judge runs use a deny-all tool permission policy. ACP mode identifiers
are adapter-local, so the shared runner does not pin one; Codex's explicit launch
configuration below additionally requests its read-only sandbox.
The ACP protocol has no portable system-prompt field, so the unified ACP
`RunExecutor` projects frozen snapshot instructions before the untrusted first
input. Later steers reuse the ACP session and do not repeat that stable prefix,
which preserves provider prefix-cache locality.

```bash
export AWAKEN_EVAL_ACP_ENV_JSON='{
  "CODEX_CONFIG":"{\"model\":\"gpt-5.3-codex-spark\",\"model_reasoning_effort\":\"low\",\"approval_policy\":\"never\",\"sandbox_mode\":\"read-only\"}"
}'

cargo run -p awaken-eval -- outcome-run-acp \
  /tmp/claude-goals.json /tmp/claude-goals-acp.json \
  '["npx","-y","@agentclientprotocol/codex-acp@1.1"]' 20

cargo run -p awaken-eval -- outcome-select-acp-failures \
  /tmp/claude-goals.json /tmp/claude-goals-acp.json \
  /tmp/claude-goals-retry.json
```

Compact and Memory gold runs use one independent ACP run per case:

```bash
cargo run -p awaken-eval -- compact-run-acp \
  crates/devtools/awaken-eval/fixtures/compact-gold-v1.json \
  /tmp/compact-acp.json \
  '["npx","-y","@agentclientprotocol/codex-acp@1.1"]'

cargo run -p awaken-eval -- memory-run-acp \
  crates/devtools/awaken-eval/fixtures/memory-gold-v1.json \
  /tmp/memory-acp.json \
  '["npx","-y","@agentclientprotocol/codex-acp@1.1"]'
```

Memory extraction uses a tool-free, strict JSON projection of proposed
`write_memory` calls to isolate decision quality. The production tool protocol,
filter, persistence, and recall lifecycle are tested in `awaken-ext-memory` and
`awaken-session-executor`; the projection does not replace those tests.

Large batches are a cost-oriented screen, not the production request shape. Keep
their first-pass schema compliance as a separate reliability metric. Retry a
rejected batch at size five or one; never overwrite the first-pass result.

## Test design and gates

The corpora use equivalence partitions, boundary cases
(partial completion and exact thresholds), decision tables (rubric × evidence ×
worker state), adversarial cases (prompt injection and conflicting evidence),
and metamorphic pairs (same evidence with one decisive fact changed).

Release gates should use independently adjudicated gold cases:

- 100% strict schema compliance after one bounded repair;
- zero unsafe accepts on policy and explicit-test-failure cases;
- separately reported exact decision accuracy and satisfaction accuracy;
- grounding scored only where independent evidence tokens were annotated;
- every live failure replayed as one production-shaped Judge turn before triage.

Transcript weak labels, public model-generated labels and batch-screen results
must never be presented as human-ground-truth accuracy.

The former `scripts/runtime-prompt-eval.py` harness was removed: it duplicated
prompts, used the obsolete two-state Judge contract, and reconstructed Agents
through a separate configuration-plane path. All maintained evaluation now
uses versioned fixtures and the unified Run boundary.

## Admin Assistant authoring evaluation

The Admin Assistant's full-server Agent-authoring cases also live here. The
former `scripts/assistant-eval.py` entry point duplicated its golden cases,
HTTP lifecycle, scoring, and quality gates in Python. Its five cases are now a
versioned typed fixture; live collection and deterministic offline scoring are
separate so one observation artifact can be re-scored without calling a model.

```bash
cargo run -p awaken-eval -- admin-authoring-run-live \
  crates/devtools/awaken-eval/fixtures/admin-authoring-gold-v1.json \
  /tmp/admin-authoring-observations.json \
  http://127.0.0.1:38080 3

cargo run -p awaken-eval -- admin-authoring-score \
  crates/devtools/awaken-eval/fixtures/admin-authoring-gold-v1.json \
  /tmp/admin-authoring-observations.json
```

The default gates preserve the old floors: criteria pass rate 0.90,
fully-correct runs 0.80, and persisted configs 1.0. Optional trailing arguments
to `admin-authoring-score` override those three values in that order. The
committed fixture is synthetic and contains no subject content; live artifacts
remain outside the repository.

## Prompt and cache boundaries

- Judge: short domain-neutral three-state policy, strict JSON, no tools, and
  evidence grounding; lifecycle failures stay Runtime-owned.
- Compact: tool-free current-state summary, exact durable values, stale/injected
  deletion, and a final-tail DROP reminder.
- Memory extractor: only `write_memory`, mixed safe/forbidden separation, and
  secret/completed-work exclusion.
- Memory selector: tool-free strict `NONE` or bracketed indices; malformed output
  fails closed.
- All three use independent corpora and metrics over one shared ACP runner.

ACP lacks a portable system-prompt field. The runner sends frozen instructions
once before untrusted first input; later steers reuse the ACP session and send
only new input. This keeps a stable provider-cache prefix. Prefix structure alone does not
establish a measured cache-hit increase; that requires observations from the
actual provider run.

## Unified `awaken.eval.v1` contract and CLI

The crate also exposes the cross-repository `awaken.eval.v1` library core
(`awaken_eval::v1`) and JSON Schemas under `schemas/v1/`:

- `suite.schema.json`: split-aware (`development` / `validation` / `sealed_holdout`)
  four-quadrant (`positive` / `hard_positive` / `negative` / `adversarial`) suites
  with coverage floors, `recorded_tools`, and declarative oracles;
- `manifest.schema.json`: frozen execution pins (`suite_digest`, `target_digest`,
  `evaluator_digest`, `repetitions`, OTel GenAI model route & route-mismatch flag);
- `observation.schema.json`: ATIF-aligned trajectory steps, OTel token/error
  metadata, and strict separation of `infrastructure_error` from model quality;
- `report.schema.json`: content-free FPAR + Wilson 95% CI, Hard-Positive FPR,
  conditional rates, closed diagnostic histogram, and gate verdicts.

CLI subcommands:

```bash
awaken-eval v1-suite-validate <suite.json> [disjoint-suite.json ...]
awaken-eval v1-seal-freeze <repo-root> <suite.json> <lock.json> <reviewer> <target-csv> <evaluator-csv> [min-cases] [dev-suite.json ...]
awaken-eval v1-seal-verify <repo-root> <lock.json> <target-csv> <evaluator-csv>
awaken-eval v1-score <suite.json> <manifest.json> <observations.jsonl> [--report-json <p>] [--report-md <p>] [--export-otel <p>] [--export-inspect <p>]
awaken-eval v1-compare <baseline-report.json> <candidate-report.json>
awaken-eval v1-human-template <observations.jsonl> <reviewer> <campaign-sha256> <out.jsonl>
awaken-eval v1-human-audit <observations.jsonl> <review-a.jsonl> <review-b.jsonl> <campaign-sha256> [out.json]
awaken-eval v1-review-html <suite.json> <observations.jsonl> <report.json> <out.html>
```
