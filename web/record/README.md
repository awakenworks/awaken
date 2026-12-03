# Awaken marketing stories and product proofs

This directory has two deliberately different artifacts:

- `flows/` contains public stories. Each one must give a first-time viewer a
  consequential task, a visible result, a human control point, and a complete handoff. Successful runs create
  `out/<flow>.mp4`.
- `proofs/` contains protocol and integration checks. They exercise the real browser and
  API without recording video. Technical importance alone does not make a marketing story.

`catalog.mjs` is the publication authority. A proof moves back into `flows/` only after its
technical capability supports a human story that is clear without prior product knowledge.
A failed assertion produces a diagnostic artifact and exits non-zero.

Current 1.0 films keep a visible localized edition label (`Awaken 1.0 · Live model demo` / `Awaken 1.0 · Controlled model demo` for English stories, and `Awaken 1.0 · 真实模型演示` / `Awaken 1.0 · 受控模型演示` for Chinese stories) driven by `catalog.mjs`.
The same edition/evidence fields enter each story receipt and release admission.
Content review remains separate from runtime and media checks: a contradictory
model conclusion requires prompt/test repair and a real retake, never a UI rewrite.
Artifact stories use the product Download control and validate the resulting bytes.

Design, Test and Review are modes of the same mounted workbench. The Agent
story verifies its unsaved fields after returning from Test. Cursor choreography
waits for Playwright actionability before moving; font/frame settling controls
presentation only, while checkpoints own runtime evidence. A failed replacement
retains the previous accepted video and writes separate diagnostic artifacts;
the manifest still rejects recordings whose source or product revision is stale.

The shared media owner gives English on-screen captions at least their measured
reading time (at most 17 characters per second), and both capture and release
reject a faster exported cue. A longer caption extends the visible evidence
beat instead of being cut off by a fixed hold ceiling; static source review does
not substitute for this measured MP4 check or for watching the finished video.
The camera uses a 1280×800 logical product viewport so task text stays legible
at ordinary playback sizes, while the media encoder and release probe retain
the 1920×1200 output contract. Playwright captures the exact viewport and the
existing ffmpeg encoder upscales it; recording straight into a larger WebM
would pad gray space instead. Cursor/focus placement uses the product viewport.

Visible user requests up to 384 characters use real keyboard events. Longer
instructions may raise the existing `type` helper's `sequentialLimit`; large evidence stays
on the existing fill path. Session text previews come from the product's actual
Managed SSE subscription. Runtime checks observe painted preview growth and
protect those intervals from waiting cuts. A story using `requireStreaming`
fails if it only receives a whole answer at once; no synthetic typing replays it.

The opening trims navigation/blank frames only after the canonical title card
is fully ready. Optional `story.title` and `story.next_step` supply the task title
and the closing action. The closing card remains visible through the final
frame. The original encoder exports `.poster.png` and `.end.png` from the exact
first/last encoded frames, keeping cover, title, and film on one render path.

The existing cursor transition eases in and out, takes 320–1000ms according to
distance, and settles before the 150ms target dwell and click feedback. Full
navigation restores its last screen position. Caption focus and typing park
the pointer in the leading gutter, leaving inline continuation text clear.
One stylesheet owns the chrome; observed cursor
positions enter the original story receipt for actual frame review.

Headless capture omits Playwright's default `--hide-scrollbars`, preserving the
product's native history/input scrollbars. Narration does not add a pulse outline
to inputs or the shared composer, whose native focus ring owns that emphasis.

Every public story must follow the same contract:

1. `intro(intent, capability)`: explain the user's desired outcome, then how Awaken
   delivers it, before operating the UI.
2. `checkpoint(name, assertion)`: prove the claim against visible UI or the real API.
   Never swallow a checkpoint timeout.
3. `aha(text)`: end on one concise contrast or payoff that works as a shareable clip.

Each flow also exports one `story` object with concrete `stakes`, a
`handoff`, the visible `effect`, and the exact `aha`. The harness rejects
multiple Aha moments. Runtime phases keep hard timeouts so a failed integration cannot
hang the batch, but a complete, well-paced story is not rejected by an arbitrary final
duration ceiling.

Use Node 22.18 or later for recording. Recordings and browser acceptance share
`web/e2e/agent-editor-journey.ts`; Node's native type stripping loads that same
public navigation helper, with the recorder's cursor/pacing callback. Do not
recreate removed Build/Advanced stages in recording-only helpers.

Run the fast structural contract before recording:

```sh
pnpm install --frozen-lockfile
npm ci --prefix e2e
pnpm record:test
pnpm record:review
```

Source review runs each declared rule once and reports the actual static-check
count. Repeating the same corpus does not add evidence; passing this check does
not certify product behavior, video quality, task usability or user preference.
The live checkpoints, media manifest and frame/user review retain those roles.
The structural contract and source review share `support/story-source.mjs` for
literal metadata: it reads the exported story object without executing code,
rejects duplicate fields, and never treats `missing_job` as `job`.
`catalog.mjs` also owns which stories require a live Provider; capture admission
and missing-media diagnostics consume that same classification, including SDK use.

The official Anthropic SDK remains owned by the independently locked `e2e`
package. The batch checks that dependency before recording its first frame, so a
missing clean-install prerequisite cannot leave a partly current series.

Run every product proof, or a selected proof, without creating video:

```sh
pnpm proof:test
pnpm proof:test -- 13-managed-api-ingress
```

Resume every eligible chapter and refresh the evidence manifest with:

```sh
pnpm record:all
pnpm record:all -- 02-build-agent 06-scheduled-operation
```

Existing public MP4s are retained unless `AWAKEN_RECORD_FORCE=1` is set. The release
manifest lists proof-only cases separately and never treats them as missing videos. A
missing proof dependency fails its test with a clear reason; it is not replaced with a
weaker claim or a narrated settings page.

Record against the production console/backend served by one `awaken all-in-one`
process. The harness rejects a split Console/API origin and also checks that the
API listener serves the embedded production Console before it opens the browser.
Live-model stories and proofs use the descriptor-driven Provider Connection UI. Provider,
endpoint, credential, and model catalog are no longer authored as separate recording
steps. Select Vertex with `GEMINI_PROJECT` and an active gcloud account, or select an
API-key provider with `AWAKEN_RECORD_LIVE_PROVIDER` plus its write-only key. The
recorder also recognizes `DEEPSEEK_API_KEY` and `OPENAI_API_KEY` so an existing,
operator-selected recording environment can be reused without copying secrets into
the repository:

Set `AWAKEN_RECORD_LIVE_MODEL` when selecting a model for a recording. The
Provider's discovered active catalog is authoritative; a renamed or unavailable
model fails before the first frame rather than silently choosing another model.

```sh
pnpm -C web build
cargo build --release -p awaken-cli -p awaken-sandbox --features awaken-sandbox/hand --bins
# First installation only, using the same data_dir declared in the config.
# For an existing installation use database migrate without these two switches.
target/release/awaken database migrate \
  --config web/record/recording-all-in-one.toml \
  --initialize-installation --initialization-reference isolated-recording-installation
CLOUDSDK_CORE_ACCOUNT=you@example.com target/release/awaken all-in-one \
  --config web/record/recording-all-in-one.toml \
  --data-dir .recording-awaken/data --no-browser --identity-mode no-login
GEMINI_PROJECT=my-project BACKEND_URL=http://127.0.0.1:38080 \
  pnpm -C web proof:test -- 01-connect-model
AWAKEN_RECORD_LIVE_PROVIDER=deepseek DEEPSEEK_API_KEY=... \
  BACKEND_URL=http://127.0.0.1:38080 pnpm -C web proof:test -- 01-connect-model
BACKEND_URL=http://127.0.0.1:38080 CONSOLE_URL=http://127.0.0.1:38080 \
  pnpm -C web record 00-awaken-agents-overview
```

The MCP export is fail-closed and is not mounted unless the all-in-one deployment
configuration contains `mcp_bearer_token`. The CLI deliberately does not discover
deployment credentials from `AWAKEN_MCP_BEARER_TOKEN`. For proof 18, create a
permission-restricted temporary copy of the recording config, write the same local
token into that config, start all-in-one with the temporary file, and pass the token
to the proof as `AWAKEN_RECORD_MCP_TOKEN`. Remove the temporary config after the run;
never commit it or place the token in `recording-all-in-one.toml`.

To reuse a shared release target without duplicating build artifacts, export
`CARGO_TARGET_DIR` during both the build and recording commands. You can instead
set `AWAKEN_RECORD_RELEASE_BINARY` to the exact `awaken` executable. The restart
story uses that same release binary for both process incarnations.

The explicit data root persists the recording Workspace id; the console and backend
therefore use the same authoritative Workspace without an environment override.
If you intentionally use an authenticated local identity mode and the recorder
receives HTTP 401, pass the one-time setup token printed by `awaken all-in-one` as
`AWAKEN_RECORD_SETUP_TOKEN`. The harness exchanges it for the normal HttpOnly browser
session; it never copies the long-lived management service credential into browser storage.

Namespace recording requires the matching release `awaken-sandbox` companion
beside `awaken`; missing Worker authority is not a ready recording host. Unset
ambient Provider API keys in the service process (not the recorder). The clean
installation and restart launchers use one shared release-path, sanitized
environment and explicit initialization helper. Only a fresh recording root is
initialized; subsequent process incarnations reuse its exact installation identity.

The public stories and proof commands are selected by the one
[`catalog.mjs`](catalog.mjs) authority. [FEATURE_COVERAGE.md](FEATURE_COVERAGE.md)
maps capabilities to their executable owners; [VIDEO_STRATEGY.md](VIDEO_STRATEGY.md)
sets editorial admission. An executable script becomes a finished video only
after the exact clean source, runtime checkpoints, subtitles, media probe and
frame review pass. Uncommitted source is refused before the browser opens.

Capture and release admission share `support/video-quality.mjs`. Chapter duration
is measured from the accepted MP4, not browser shutdown or encoding time. Missing,
invalid or overlong captions block release along with invalid media properties.

`PRODUCT_PROOFS` retains technical checks without standalone films. Shared
Memory, State Machine, Skill and Session-control proof commands forward to their
public Journeys. Other proof prerequisites and boundaries are recorded in the
[capability map](FEATURE_COVERAGE.md); they cannot qualify a different story.

Provider API credentials and ACP CLI credentials remain separate:

- Models are connected once on **Providers & models**. Verification stores or
  reuses one credential and imports the catalog for Agent pickers and Assistant.
  There is no Workspace-default model step.
- Claude Code does not run an OAuth login inside ACP. Add its write-only
  `claude setup-token` from **Inference credentials**; it is materialized only
  for `acp:claude`.
- Codex ACP executes the real Codex CLI through its persisted local login and
  trusted host/namespace boundary. The proof verifies live capability,
  visible progress, and one committed reply without opening credential files.

Release gates are intentionally strict:

- Proofs `01`, `03`, `04`, `05`, `06`, and `10`, plus all currently executable stories, require a working live Provider Connection and assert real
  model output. Vertex uses short-lived gcloud OAuth; API-key providers accept a
  write-only secret. Neither secret value is rendered or returned by Awaken.
- Proof `15` reads the real `/.well-known/agent-card.json` route and requires the rendered
  Console JSON to match the live public response. Outbound peers are configured in
  an Agent's Collaboration settings; this page does not invent a global delegate registry.
- `16` requires a self-managed all-in-one host plus its one-time
  `AWAKEN_RECORD_SETUP_TOKEN`. The harness exchanges it for the normal HttpOnly
  browser session. The created service key is tested with a separate, cookie-free
  request before and after revocation, so local admin authority cannot mask the result.
- Proof `19` requires `AWAKEN_RECORD_CODEX_ACP=1`,
  `AWAKEN_RECORD_CODEX_PERSISTED_LOGIN=1`, and a local/namespace all-in-one
  instance whose live capability reports Codex as available. The runtime
  checkpoint observes visible ACP progress and one committed reply from the
  real Codex CLI without reading or copying its persisted credential; a local
  or synthetic ACP process is not
  release evidence.
- Dashboard, Eval, Datasets, and Audit remain outside the product series while their
  UI routes are gated. A diagnostic failure artifact is not a release video.

The `awaken` binary embeds the production Vite console at compile time.
`awaken all-in-one` serves the aggregated API/control/runtime server and the console from
one process and one port, without a web directory, Node.js, or a separate Vite process
at runtime. The installation proof validates one-binary startup only through
`proof:install`: it copies the current binary into a fresh temporary directory,
captures that process's real startup receipt, and opens the Console from the same
listener without generating a video. An already-running development host is not
accepted as installation evidence.

The harness preflights `BACKEND_URL` (default `http://127.0.0.1:38080`) before
opening the browser, so a stale frontend proxy cannot produce a polished-looking
video of failed API calls.

The recording harness fails a public story that did not execute at least one intro,
checkpoint, and aha. The State Machine proof goes further: it validates the AI-authored machine, opens
a real Sandbox session, attempts a write without a preceding read, and requires the red
tool error plus the State Machine's refusal reason to appear on screen.

Every published MP4 must pass the inherited demo-video visual-quality floor: H.264 High,
1920×1200, yuv420p, 30 fps, and CRF 14. Story length is determined by clarity and a
complete value loop, while verified model waits are removed as dead time. Encoding and
`ffprobe` validation happen before the temporary artifact is atomically published.
# Grouped standalone tutorial course

The six current standalone tutorials are grouped in `catalog.mjs` under
`TUTORIAL_GROUPS`; advanced existing stories remain in `ADVANCED_GROUPS`.
`COURSE_GUIDE.md` owns the startup commands, private credential steps, sample,
practice work and the handoff to the separate Workforce recording authority.
Each episode still uses this recorder, real UI and its own complete story.

After recording, run the existing release manifest, then use the original
reviewed-edition exporter and unified Agents/Workforce/Cloud gallery. That
existing delivery pipeline owns playback admission and learning navigation.
Historical films keep their actual age and evidence boundary; grouping cannot
certify a newer UI or turn a pending tutorial script into a finished movie.

The standalone release set contains the value story and all six tutorials.
`node record/release-manifest.mjs --collection standalone` inspects that exact
catalog-owned set. The default invocation continues to require the whole catalog.
The manifest names its collection and the full catalog count; a course release
does not claim that older library films were retaken or that a product release
was qualified. The same reviewed-edition exporter consumes either manifest.

## Retain a real run and replay it through the current UI

Set `AWAKEN_RECORD_TRAJECTORY_DIR` to a new private directory when running this
same harness. It retains permitted UI HTTP responses, original public SSE chunks
and relative clocks, visible checkpoints, API-contract and source hashes. The
archive is private (directory 0700, file 0600) and stays outside public media.
Authorization headers, cookies, credential mutations and known secret values are
excluded. This does not widen the Runtime content-capture policy or recover a
full provider request from the compact conversation projection.

For an editorial rendering proof, run the original harness with
`AWAKEN_RECORD_REPLAY_BUNDLE=/private/run/<story>.trajectory.json`. The first
recorded text-only Managed conversation is replayed through the normal current
SessionLog and stream renderer; it does not clone the rest of the story's writes,
uploads, SDK calls or external effects. `AWAKEN_RECORD_COLOR_SCHEME=light` can
demonstrate another supported theme using identical historical content.

Replay uses a separate `<story>-ui-replay` artifact and the explicit
`recorded_run_replay` evidence class. It forwards no API requests; unknown reads,
writes, binary File contents and incompatible contracts stop playback. Failed
stories retain safe incomplete diagnostics, which the replay reader refuses.
The original live-film publisher remains the only marketing admission owner and
cannot admit a replay as a newly executed business operation.

UI-only layout changes can reuse a compatible tape. Prompt, model, protocol,
permissions, tools or business behavior changes need a new real run. Older MP4s
and `live_previews` text-length samples do not contain the original stream and
cannot be converted into a complete trajectory. Record those topics again or
retain their original dated films.

## Recording effect contracts

`contract.test.mjs`, the flow assertions and `support/control-plane.mjs` own
recording setup behavior. Setup mutations require checked acknowledgements;
repeated setup reuses its exact existing identity or current revision. A toast,
accepted request or generated draft is not durable execution evidence.

Each chapter observes its real business effect through the existing browser or
API boundary and fails on missing prerequisites, wrong ownership or terminal
errors. Keep causal test design beside the corresponding assertions. Historical
incident investigation and raw recording output are stored outside source.
