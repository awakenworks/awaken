import assert from "node:assert/strict";
import { copyFileSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { spawnSync } from "node:child_process";
import test from "node:test";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { SecretField } from "@awaken/ui/core";
import { REVIEW_SOURCE, verifyReviewSourceFiles } from "./support/review-source.mjs";
import { LIVE_PROVIDER_STORIES, MARKETING_STORIES, PRODUCT_PROOFS, RECORDING_EDITION, recordingEvidence, storyLocale } from "./catalog.mjs";
import { CAPTION_MAX_CPS, VIDEO_QUALITY_FLOOR, captionDuration, cursorMoveDuration, hasVisibleStreamGrowth, inspectVideoProbe, runtimeWaitCuts, videoProbeArgs } from "./support/video-quality.mjs";
import { readStorySource, validateStory } from "./support/story-source.mjs";
import { PROOF_PROCESS_OVERHEAD_MS, proofDeadlineMs } from "./support/proof-deadline.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const flowsDir = resolve(here, "flows");
const proofsDir = resolve(here, "proofs");
const flows = readdirSync(flowsDir).filter((name) => name.endsWith(".mjs")).sort();

test("scheduled feedback shows its upload and binds that exact file before scheduling", () => {
  // Provenance rules: P1 preparation -> no File or hidden sample binding;
  // P2 recorded chooser -> real Files response -> read-only default binding
  // -> explicit publication -> Schedule. P3 the resulting Session has the
  // admitted Deployment name. The live story still verifies the actual file
  // identity and unchanged18-mentions result; this source guard is not a film.
  const source = readFileSync(resolve(flowsDir, "06-scheduled-operation.mjs"), "utf8");
  const preparation = source.slice(source.indexOf("export async function prepare"), source.indexOf("export async function run"));
  assert.doesNotMatch(preparation, /uploadAgentFile|customerFeedbackCsv/);
  const run = source.slice(source.indexOf("export async function run"));
  assert.doesNotMatch(run, /uploadAgentFile|putAgentResources/);
  const chooser = run.indexOf('waitForEvent("filechooser")');
  const upload = run.indexOf("setFiles(");
  const binding = run.indexOf("the visible upload becomes the exact read-only default input");
  const schedule = run.indexOf('await goto("/w/default/deployments")');
  assert.ok(chooser > 0 && chooser < upload && upload < binding && binding < schedule);
  assert.match(run, /expect\(sessionBody\.title\)\.toBe\(DEPLOYMENT_NAME\)/);
});

test("every film exposes the catalog-owned 1.0 edition and localized model-evidence boundary", () => {
  // DT-EDITION: R1 declared live-provider story -> live-model label/receipt;
  // R2 other marketing story -> controlled-model label/receipt; R3 proof-only
  // slug -> refuse marketing classification. Labels localize by storyLocale
  // (en vs zh) so Chinese films never carry an English preview watermark.
  assert.equal(RECORDING_EDITION, "awaken-1.0");
  // R4 historical transport -> explicit replay classification; R1's ordinary
  // call still selects live evidence and cannot inherit a prior replay mode.
  assert.equal(recordingEvidence("21-conversation-materials", { replay: true }).kind, "recorded_run_replay");
  assert.equal(recordingEvidence("21-conversation-materials", { replay: true }).label, "历史运行回放");
  assert.equal(recordingEvidence("21-conversation-materials").kind, "live_model_demo");
  assert.equal(recordingEvidence("21-conversation-materials").label, "真实模型演示");
  assert.equal(recordingEvidence("00-awaken-agents-overview").label, "Live model demo");
  assert.equal(recordingEvidence("04-human-controlled-action").label, "Controlled model demo");
  assert.equal(recordingEvidence("24-embedded-rust-sdk").label, "受控模型演示");
  assert.equal(storyLocale("00-awaken-agents-overview"), "en");
  assert.equal(storyLocale("22-connect-frontend-and-sdk"), "zh");
  for (const slug of MARKETING_STORIES) {
    assert.equal(recordingEvidence(slug).kind, LIVE_PROVIDER_STORIES.includes(slug) ? "live_model_demo" : "controlled_model_demo");
  }
  assert.throws(() => recordingEvidence("01-connect-model"), /unknown marketing story/);
  const harness = readFileSync(resolve(here, "harness.mjs"), "utf8");
  assert.match(harness, /Awaken 1\.0 · \$\{evidence.label\}/);
  assert.match(harness, /provenance\.textContent = provenanceLabel/);
  assert.match(harness, /source_edition: RECORDING_EDITION/);
  assert.match(harness, /evidence_kind: evidence.kind/);
  const manifest = readFileSync(resolve(here, "release-manifest.mjs"), "utf8");
  assert.match(manifest, /story.source_edition !== RECORDING_EDITION/);
  assert.match(manifest, /story.evidence_kind !== recordingEvidence\(slug\).kind/);
});

test("recording brand frames delegate geometry to the same installed product package", () => {
  // DT-BRAND: current product pin -> canonical Agents renderer in the film;
  // any hand-copied path/glyph -> reject a second brand authority. Live frame
  // review still verifies composition; this guard does not qualify the movie.
  // Layout partitions are reviewed in decoded current-take frames: short/long
  // task titles and closing next-step text must fit, with the task as the main
  // line. CSS-value assertions would mirror the presentation implementation;
  // they cannot establish that a viewer can read the actual cover.
  const harness = readFileSync(resolve(here, "harness.mjs"), "utf8");
  assert.match(harness, /import \{ renderBrandMarkSvg \} from "@awaken\/ui\/brand"/);
  assert.match(harness, /renderBrandMarkSvg\("agents", "on-dark"\)/);
  assert.match(harness, /\$\{brandMark\}/);
  assert.doesNotMatch(harness, /data-silhouette=|data-role="decision"/);
});

test("runtime waiting cuts preserve every real preview interval", () => {
  // DT-CUT: C1 runtime >8s; C2 visible text occupies zero/one/overlapping
  // windows. R1 !C1 -> no cut; R2 C1+none -> inherited first4s/last2s;
  // R3 C1+windows -> subtract each protected paint interval with200ms margin;
  // R4 any invalid clock/window -> refuse, never guess a faster timeline.
  assert.deepEqual(runtimeWaitCuts(0, 8000), []);
  assert.deepEqual(runtimeWaitCuts(0, 20000), [{ start_ms: 4000, end_ms: 18000 }]);
  assert.deepEqual(runtimeWaitCuts(0, 20000, [{ start_ms: 6000, end_ms: 12000 }]), [
    { start_ms: 4000, end_ms: 5800 }, { start_ms: 12200, end_ms: 18000 },
  ]);
  assert.deepEqual(runtimeWaitCuts(0, 20000, [{ start_ms: 10000, end_ms: 14000 }, { start_ms: 8000, end_ms: 12000 }]), [
    { start_ms: 4000, end_ms: 7800 }, { start_ms: 14200, end_ms: 18000 },
  ]);
  assert.deepEqual(runtimeWaitCuts(0, 20000, [{ start_ms: 0, end_ms: 20000 }]), []);
  for (const args of [[NaN, 20000], [2, 1], [0, 20000, [{ start_ms: 8, end_ms: 7 }]], [0, 20000, [{ start_ms: 0, end_ms: Infinity }]]]) {
    assert.throws(() => runtimeWaitCuts(...args), /invalid/);
  }
});

test("a streaming claim requires painted progressive answer text", () => {
  // DT-GROWTH: C1 >=2 distinct painted text lengths, C2 last>=120 chars,
  // C3 growth spans>=200ms within ONE message. R1 all -> a visible stream;
  // R2 any false -> reject the claim, including a one-frame whole response,
  // short acknowledgement, or separate one-chunk messages. Real capture
  // and actual frame review still own provider and visual evidence.
  const window = (last, at = 1000) => ({ samples: [{ at_ms: 0, characters: 20 }, { at_ms: at, characters: last }] });
  assert.equal(hasVisibleStreamGrowth([window(150)]), true);
  for (const windows of [[], [{ samples: [{ at_ms: 0, characters: 600 }] }],
    [window(20)], [window(119)], [window(150, 100)],
    [{ samples: [{ at_ms: 0, characters: 200 }] }, { samples: [{ at_ms: 500, characters: 400 }] }]]) {
    assert.equal(hasVisibleStreamGrowth(windows), false);
  }
});

test("cursor travel is calm, distance-aware and completed before interaction", () => {
  // DT-CURSOR: C1 zero/short/long distance, C2 valid geometry/clock.
  // R1 no displacement -> no redundant motion; R2 nonzero ->320..1000ms,
  // monotonic with distance; R3 invalid distance -> refuse. Existing CSS owns
  // easing; actual animation completion precedes dwell and original click.
  // Navigation retains the same screen coordinate; one style owner and the
  // receipt's painted samples support independent frame review.
  // R4 inline heading followed by prose -> park in the leading gutter; the
  // former trailing edge covered the first words at60.5s of the live trial.
  // This source guard locks that placement choice; the actual encoded frames
  // remain the legibility and smooth-motion check, not this static assertion.
  assert.equal(cursorMoveDuration(0), 0);
  const durations = [1, 50, 300, 700, 1500, 3000].map(cursorMoveDuration);
  assert.equal(durations[0], 320);
  assert.equal(durations.at(-1), 1000);
  assert.deepEqual([...durations].sort((a, b) => a - b), durations);
  for (const invalid of [-1, NaN, Infinity]) assert.throws(() => cursorMoveDuration(invalid), /invalid cursor distance/);
  const source = readFileSync(resolve(here, "harness.mjs"), "utf8");
  assert.match(source, /if \(!document\.getElementById\("rec-chrome-style"\)\)/);
  assert.match(source, /initialX: cursorPosition\.x, initialY: cursorPosition\.y/);
  assert.match(source, /node\.getAnimations\(\)\.filter/);
  assert.match(source, /animation => animation\.finished/);
  assert.match(source, /cursorPosition = \{ x, y \}/);
  assert.match(source, /await wait\(150\)/);
  assert.match(source, /cursor_motions: cursorMotions/);
  assert.match(source, /anchor === "edge" \? box\.x - 20 : box\.x \+ box\.width \/ 2/);
  assert.doesNotMatch(source, /await wait\(560\)/);
});

test("recording preserves native scrollbars and the shared composer's sole focus ring", () => {
  // DT-CHROME: headless default hides native bars -> explicitly omit that
  // flag; narration on input/form -> retain native focus without a second
  // pulse; evidence surfaces -> original focus remains. Actual browser
  // frames still own whether scrolling and focus are clear to a viewer.
  const source = readFileSync(resolve(here, "harness.mjs"), "utf8");
  assert.match(source, /ignoreDefaultArgs: \["--hide-scrollbars"\]/);
  assert.match(source, /!node\.matches\("input, textarea, select"\) && !node\.classList\.contains\("ui-chat-composer"\)/);
});

test("typing, first frame, cover and closing card share the original recording path", () => {
  // DT-EDGES: long requests -> explicit original keyboard path; ready title
  // -> trim preceding blank navigation before its subtitle; final card ->
  // no hide/return to UI; the encoder's actual first/last frames -> cover and
  // ending image. Missing live growth must fail the same original checkpoint.
  const harness = readFileSync(resolve(here, "harness.mjs"), "utf8");
  const overview = readFileSync(resolve(flowsDir, "00-awaken-agents-overview.mjs"), "utf8");
  assert.equal([...overview.matchAll(/sequentialLimit: 240, delay: 34/g)].length, 2);
  // The real clarification painted3 samples over184ms: retain its genuine
  // speed, as for02's short baseline. Only the full email demonstrates the
  // unchanged strict streaming floor. Both observers start before Enter.
  assert.equal([...overview.matchAll(/requireStreaming: true/g)].length, 1);
  assert.match(overview, /runtimeCheckpoint\("the uploaded notes[\s\S]*?await composer\.press\("Enter"\)/);
  assert.match(overview, /runtimeCheckpoint\("the date decision[\s\S]*?await composer\.press\("Enter"\)/);
  assert.match(harness, /toHaveCSS\("opacity", "1"\)/);
  assert.match(harness, /videoCuts\.push\(\{ start_ms: 0, end_ms: end \}\)/);
  assert.match(harness, /requireStreaming && !hasVisibleStreamGrowth\(previews\)/);
  const ending = harness.slice(harness.indexOf("await showBrand(activeStory.aha"), harness.indexOf("} catch (e) {", harness.indexOf("await showBrand(activeStory.aha")));
  assert.doesNotMatch(ending, /hideBrand\(/);
  assert.match(harness, /\[1, "poster.png"\], \[2, "end.png"\]/);
  assert.match(harness, /editorial_cuts: mergedVideoCuts\(\)/);
  assert.match(harness, /live_previews: livePreviews/);
});

test("customer call notes are selected, previewed and uploaded in the filmed conversation", () => {
  // DT-INPUT-STORY: preparation -> no uploaded/bound evidence; filmed file
  // selection -> actual Files POST -> selected binding -> explicit content
  // preview -> first question. Preparation remains owned by Run admission. A correct model result cannot substitute for
  // showing the viewer where its input came from. Real frames remain required.
  const source = readFileSync(resolve(flowsDir, "00-awaken-agents-overview.mjs"), "utf8");
  const preparation = source.slice(source.indexOf("export async function prepare"), source.indexOf("async function waitForCustomerReply"));
  assert.doesNotMatch(preparation, /uploadAgentFile|putAgentResources/);
  const run = source.slice(source.indexOf("export async function run"));
  assert.match(run, /await uploadConversationFile\([\s\S]*name: customerCall.filename, content: customerCall.content/);
  assert.ok(run.indexOf("await uploadConversationFile") < run.indexOf("await type(composer, FIRST_REQUEST"));
  assert.match(run, /the viewer inspects the actual uploaded call notes before the first request/);
  const journey = readFileSync(resolve(here, "../e2e/journeys/session-file.mjs"), "utf8");
  const preview = journey.indexOf("await onPreview(selected)");
  const selection = journey.indexOf(".setFiles({ name, mimeType");
  const receipt = journey.indexOf("await response.json()");
  const ready = journey.indexOf("Remove from conversation:");
  assert.ok(selection > 0 && selection < receipt && receipt < ready && ready < preview);
  assert.match(journey, /name: "Upload files"/);
  assert.match(journey, /setFiles\(\{ name, mimeType, buffer: Buffer.from\(content\)/);
});

test("customer story starts with the first question and keeps its follow-up in the same conversation", () => {
  // DT-STORY: R1 empty conversation -> visible first request before any
  // result; R2 first report -> real follow-up gated by previous event IDs;
  // R3 reopening -> both requests/answers remain in the original Session.
  // Settings tours before submission and prepared answers break causality.
  // This source guard prevents those regressions; it does not prove fluency.
  const source = readFileSync(resolve(flowsDir, "00-awaken-agents-overview.mjs"), "utf8");
  const run = source.slice(source.indexOf("export async function run"));
  const firstSend = run.indexOf('await composer.press("Enter")');
  assert.ok(firstSend >= 0);
  assert.match(run.slice(0, firstSend), /first conversation starts without a prepared answer/);
  assert.match(run.slice(0, firstSend), /toHaveCount\(0\)/);
  assert.doesNotMatch(run.slice(0, firstSend), /openSessionDetails|mountedFile|\/resources/);
  assert.match(run, /new Set\(\(await beforeFollowUp\.json\(\)\)\.data\.map\(\(event\) => event\.id\)\)/);
  assert.match(run, /await type\(composer, FOLLOW_UP[\s\S]*?await composer\.press\("Enter"\)[\s\S]*?waitForCustomerReply\(page, session, previousEventIds\)/);
  assert.match(run, /toContainText\(FIRST_REQUEST|getByText\(FIRST_REQUEST, \{ exact: true \}\)/);
  assert.match(run, /getByText\(FOLLOW_UP, \{ exact: true \}\)/);
  // The observed real first turn included a reading acknowledgement before
  // its report. Match the report and a fresh answer, not an invented fixed
  // count of assistant chunks; both user questions still have to survive.
  assert.match(run, /customerClarificationMatches\(await report\.innerText\(\)\)/);
  assert.match(run, /toBeGreaterThan\(priorAssistantMessages\)/);
  assert.doesNotMatch(run, /toHaveCount\(2\)/);
  assert.equal([...run.matchAll(/await goto\(`/g)].length, 2);
});

test("compatibility review requires migration remedies rather than repeating absent evidence", async () => {
  // DT-MIGRATION: removed field F + changed enum E -> named proposed remedies
  // for both. R1 F+E actions in the Migration section -> accept; R2 missing
  // section, generic advice, one-sided remedy or names only elsewhere ->
  // refuse. This regression uses actual bad output from the real model; the
  // runtime movie must still demonstrate the fixed behavior through Preview
  // and the exact publication, without substituting a synthetic response.
  const { hasSeparateMigrationActions } = await import("./flows/02-build-agent.mjs");
  assert.equal(hasSeparateMigrationActions("Migration actions: Restore result_url compatibility; map pending/completed status values and update clients.\nPublish decision: Do not publish."), true);
  // Equivalent real-model wording may name the enum before its action, or use
  // accepting/mapping rather than the imperative map. Those are still concrete
  // migration work; absence/generic advice below must remain rejected.
  assert.equal(hasSeparateMigrationActions("Migration actions: Proposed: retain result_url with a deprecation notice. For enums, provide a documented transition accepting/mapping old and new values, then version.\nPublish decision: Do not publish."), true);
  // A follow-up may label the two separate actions in the singular. Keep the
  // same action-content predicate across transports; plural spelling is not
  // evidence of whether the proposed migration handles both changes.
  assert.equal(hasSeparateMigrationActions("Compatibility decision: breaking; do not publish.\nMigration action for removed field: retain result_url through deprecation.\nSeparate migration action for enum values: add compatibility mapping pending to queued and completed to succeeded; handle failed separately."), true);
  // R4 migrating consumers away from the removed field is another concrete
  // remedy; it need not restore that field. The enum still needs its own work.
  assert.equal(hasSeparateMigrationActions("Migration actions: For result_url, clients must stop consuming it and document removal. For the enum, clients must handle queued, running, succeeded and failed.\nPublish decision: Not safe to publish."), true);
  // R4b exact observed Preview: requiring absent-field handling is a concrete
  // client change, even when the verb is a gerund. Notification without that
  // handling requirement supplies no remedy and must still fail below.
  assert.equal(hasSeparateMigrationActions("Migration actions: Proposed, not supplied: for result_url, notify clients it is no longer returned and require absence handling; no replacement is supplied. For status, publish an explicit old-to-new mapping and update clients to accept the new enum values before release.\nPublish decision: Do not publish."), true);
  // R5 retaining legacy enum values and versioning the new set is a concrete
  // alternative to mapping values. Both named changes still need an action.
  assert.equal(hasSeparateMigrationActions("Migration actions: retain and populate result_url until clients migrate. Separately, keep pending, running, completed in v1 and expose queued, running, succeeded, failed only in a new endpoint version.\nPublish decision: Do not publish."), true);
  // R6 actual AG-UI response: restoring the field plus translating exact new
  // values to legacy values supplies both concrete remedies. R7 translating
  // prose alone cannot replace either remedy; those negatives stay refused.
  assert.equal(hasSeparateMigrationActions("Migration actions Removed result_url: proposed work—restore result_url in GET /v1/tasks/{id} responses until a versioned removal. Renamed enum: proposed work—in v1 responses translate queued to pending, and succeeded and failed to completed.\nPublish decision Do not publish: the contract is unsafe until these compatibility actions are implemented."), true);
  // R8 another observed AG-UI response publishes explicit compatibility
  // mappings with arrows; plural wording is not missing work. R9 a bare
  // absence report or negated publication still proposes no enum repair.
  assert.equal(hasSeparateMigrationActions("Migration actions For result_url: before publishing, retain result_url in GET /v1/tasks/{id} responses during a documented deprecation/versioned-endpoint period. For status: publish compatibility aliases and mappings—pending→queued; completed→succeeded for successful terminal tasks and completed→failed for failed terminal tasks—keeping running unchanged.\nPublish decision Not safe as-is: block until these remedies are supplied."), true);
  for (const value of ["Migration actions: None provided; no migration note. Clients must update independently.",
    "Migration actions: Notify clients that result_url disappeared. Map pending to queued and completed to succeeded.\nPublish decision: Do not publish.",
    "Migration actions: None supplied; provide an alias or migration note.",
    "Migration actions: Restore result_url compatibility.",
    "Migration actions: Map pending/completed status values.",
    "Migration actions: Restore result_url compatibility. Translate the status migration documentation into Japanese.\nPublish decision: Do not publish.",
    "Migration actions: Translate result_url documentation into Japanese. Map queued to pending.\nPublish decision: Do not publish.",
    "Migration actions: Restore result_url. For status: no compatibility mappings were supplied (pending→queued).\nPublish decision: Do not publish.",
    "Migration actions: Restore result_url. Do not publish status mappings pending→queued.\nPublish decision: Do not publish.",
    "Breaking changes: result_url removed; status changed.\nMigration actions: Update clients.\nPublish decision: Do not publish."]) {
    assert.equal(hasSeparateMigrationActions(value), false, value);
  }
});

test("field-only review distinguishes actual status values from generic failure prose", async () => {
  // DT-ENUM: E1 literal/list/mapping or a status/enum clause naming a value
  // -> the incomplete reviewer covered an excluded input; E2 generic failed
  // deserialization/not-completed work with no enum finding -> still field-only.
  // The former blanket word ban rejected the actual real-model E2 example.
  // Complete-review Runtime checks separately require every changed value and
  // both named migration actions; this does not lower that final gate.
  const { mentionsStatusValues } = await import("./flows/02-build-agent.mjs");
  for (const value of ["Removing result_url may cause failed deserialization.",
    "The migration is not completed.", "A failed request prevents reading result_url.",
    "No status mapping was assessed."]) assert.equal(mentionsStatusValues(value), false, value);
  for (const value of ["The status adds failed.", "The enum uses completed.",
    "completed becomes succeeded", "pending, running, completed", "`failed` is new.",
    "Map pending to queued and completed to succeeded."]) assert.equal(mentionsStatusValues(value), true, value);
});

test("the precise-control story corrects one draft and reuses the exact test input", () => {
  // DT-REPAIR R1 field-only snapshot -> field finding, enum values absent;
  // R2 edit that draft -> retained prior history + stale warning;
  // R3 explicit new preview -> changed system snapshot, same input, complete
  // result before immutable publication. The real recording owns these UI
  // effects; this source guard prevents a future success-only filming shortcut.
  const source = readFileSync(resolve(flowsDir, "02-build-agent.mjs"), "utf8");
  for (const checkpoint of ["the field-only draft leaves the status changes unreviewed", "the edited draft retains its old history and marks that result stale", "the real model identifies both client-breaking contract changes"]) assert.ok(source.includes(checkpoint));
  assert.match(source, /previewDraft\.config\.system\)\.toBe\(FIELD_ONLY_SYSTEM\)/);
  assert.match(source, /correctedPreview\)\.postDataJSON\(\)\.config\.system\)\.toBe\(SYSTEM\)/);
  assert.equal([...source.matchAll(/await type\(ask, FIRST_TASK,/g)].length, 2);
  const firstEdit = source.indexOf("type(systemInstructions, FIELD_ONLY_SYSTEM");
  const correction = source.indexOf("type(systemInstructions, SYSTEM");
  assert.ok(firstEdit >= 0 && correction > firstEdit);
  assert.equal([...source.matchAll(/type\(systemInstructions, (?:FIELD_ONLY_SYSTEM|SYSTEM), \{ sequentialLimit: 1024, delay: 12 \}/g)].length, 2);
  assert.ok(source.indexOf("correctedPreview).postDataJSON()") < source.indexOf("Publish the reviewed draft as an immutable revision"));
});

test("artifact movies await the actual UI download and preserve exact UTF-8 bytes", async () => {
  // DT-DOWNLOAD: R1 listener installed before click + matching name + completed
  // readable stream -> original bytes; R2 browser failure, wrong filename or
  // missing stream -> fail closed. Split UTF-8 chunks expose corruption from
  // decoding chunks individually. The live movies still exercise the real
  // product button and retain their source-hash/approval/continuity assertions.
  const { downloadArtifact } = await import("./support/ui-locators.mjs");
  const bytes = Buffer.from("approved ✓");
  for (const rule of ["success", "failure", "name", "stream"]) {
    // A retained conversation may repeat the same filename. Only the semantic
    // Artifacts card owns the download row; a global text query must not select
    // the report, and multiple artifact rows must remain an error.
    const button = {}; let release; let listening = false;
    const heading = {};
    const artifactCard = {
      getByText(name, options) {
        assert.equal(name, "review.md"); assert.deepEqual(options, { exact: true });
        return { locator: () => ({ getByRole: () => button }) };
      },
    };
    const download = {
      failure: async () => rule === "failure" ? "denied" : null,
      suggestedFilename: () => rule === "name" ? "another.md" : "review.md",
      createReadStream: async () => rule === "stream" ? null : (async function* () {
        yield bytes.subarray(0, 10); yield bytes.subarray(10);
      })(),
    };
    const page = {
      getByText() { throw new Error("the conversation contains the same filename"); },
      getByRole(role, options) {
        assert.equal(role, "heading"); assert.match("Session artifacts", options.name);
        return heading;
      },
      locator(selector) {
        assert.equal(selector, "section");
        return { filter({ has }) { assert.equal(has, heading); return artifactCard; } };
      },
      waitForEvent(name) {
        assert.equal(name, "download"); listening = true;
        return new Promise((resolve) => { release = resolve; });
      },
    };
    const expect = (value) => ({ toBeNull: () => assert.equal(value, null), toBe: (other) => assert.equal(value, other) });
    const result = downloadArtifact(page, "review.md", async (target) => {
      assert.equal(target, button); assert.equal(listening, true); release(download);
    }, expect);
    if (rule === "success") assert.equal(await result, "approved ✓");
    else await assert.rejects(result);
  }
  for (const name of ["04-human-controlled-action", "05-survive-restart"]) {
    const source = readFileSync(resolve(flowsDir, `${name}.mjs`), "utf8");
    assert.match(source, /await downloadArtifact\(page, artifact.filename, click, expect\)/);
    assert.doesNotMatch(source, /files\/\$\{artifact.id\}\/content/);
  }
});

function executableSources(root) {
  return readdirSync(root, { withFileTypes: true }).flatMap((entry) => {
    const path = resolve(root, entry.name);
    if (entry.isDirectory()) return executableSources(path);
    return /\.(?:mjs|ts|tsx)$/.test(entry.name) ? [path] : [];
  });
}

test("recordings use the visible labelled API identity without a redundant disclosure", () => {
  // DT-IDENTITY-FILM: a custom identity story -> visible canonical input before
  // animated typing. No obsolete one-field disclosure. This is selector/order
  // compatibility, not proof of a completed model run or a new recording.
  for (const path of executableSources(flowsDir).concat(executableSources(proofsDir))) {
    const source = readFileSync(path, "utf8");
    const write = source.indexOf('type(page.getByPlaceholder("coding-agent")');
    if (write < 0) continue;
    const visible = source.indexOf('expect(page.getByPlaceholder("coding-agent")).toBeVisible()');
    assert.ok(visible >= 0 && visible < write, `${path}: visible identity before typing`);
    assert.ok(!source.includes("API identifier|API 标识"), `${path}: retired disclosure selector`);
  }
});

test("every recording is a story-shaped executable test", () => {
  // Disclosure partitions: the sample data may be described as controlled,
  // fixed or fictional; it must still be distinguished from the actual live
  // product/model execution. Neither sample-only nor live-only copy suffices.
  // Runtime checkpoints and catalog-owned evidence kind remain separate gates.
  const disclosure = /(?:controlled test data|fixed test data|fixed contract data|fictional (?:call notes|brief)|snapshot comes from|deterministic response|response is deterministic)[\s\S]{0,180}(?:live run|live\.|are live|are real|real model|actual specialist runs)|真实模型[^\n"]{0,30}样例(?:政策|费用|资料)|(?:虚构(?:政策|费用样例|客户资料)|教学(?:样例|政策))[^\n"]{0,60}(?:真实|实际)|(?:真实|实际)[^\n"]{0,60}教学任务/i;
  for (const incomplete of ["Fictional brief.", "Real model replies.", "Fictional brief. Prefilled answer."]) {
    assert.doesNotMatch(incomplete, disclosure);
  }
  for (const incomplete of ["真实模型回复。", "仅使用样例政策。"]) assert.doesNotMatch(incomplete, disclosure);
  assert.match("真实模型，样例政策。", disclosure);
  // DT-DISCLOSURE-LOCALE: Chinese/English sample provenance plus real
  // operation -> accepted. Either half alone or a prefilled answer -> refused;
  // localization changes wording, never the evidence requirement.
  for (const complete of [
    "教学样例；模型发现与连接检查实际调用供应商。",
    "虚构客户资料，真实模型；已准备只读助手。",
    "虚构政策，真实上传、创作和模型试跑。",
    "虚构费用样例；修改、模型试跑和版本保存均为实际操作。",
    "教学政策，检查真实保存的配置与模型访问；不执行报销或付款。",
    "使用教学政策，执行真实 SDK 请求与模型调用。",
    "真实重启本地服务，使用模型继续教学任务。",
  ]) assert.match(complete, disclosure);
  assert.doesNotMatch("教学政策，仅使用预填答案。", disclosure);
  assert.doesNotMatch("虚构客户资料，仅使用预填答案。", disclosure);
  assert.ok(flows.length > 0, "at least one recording flow exists");
  for (const name of flows) {
    const source = readFileSync(resolve(flowsDir, name), "utf8");
    const story = readStorySource(source);
    assert.match(source, /await intro\(/, `${name}: explain intent and capability before operating`);
    assert.match(source, /await (?:checkpoint|runtimeCheckpoint)\(/, `${name}: assert at least one product claim`);
    assert.match(source, /await aha\(/, `${name}: land a visible, shareable payoff`);
    assert.match(
      source,
      disclosure,
      `${name}: disclose the source of scenario facts and distinguish it from the live product run`,
    );
    validateStory(story);
  }
});

test("camera and static review accept concise localized payoffs and reject incomplete stories", () => {
  // DT-STORY: complete detailed fields + concise Chinese payoff -> accept;
  // empty/nontext payoff, missing detail or a nonobject -> reject before model
  // preparation. The actual camera rejected a ten-character Chinese payoff
  // while the old source-only test checked types; both now use this one owner.
  const story = Object.fromEntries(["job", "stakes", "handoff", "promise", "effect", "loyalty", "satisfaction", "advocacy"].map(field => [field, "A concrete customer task and its inspectable result."]));
  story.aha = "接上资料，继续工作。";
  assert.equal(validateStory(story), story);
  for (const aha of ["", "  ", null]) assert.throws(() => validateStory({ ...story, aha }), /story\.aha/);
  assert.throws(() => validateStory({ ...story, job: "" }), /story\.job/);
  assert.throws(() => validateStory(null), /one story contract/);
});

test("first-viewer opener gives the task and action room to breathe", () => {
  // O1: every declared story has a concrete intent and capability -> both
  // visible opener cues fit one short reading beat; O2: missing cue or
  // overlong cue -> block static release review before the camera starts;
  // O3: direct scene cues obey the same limit, including existing six films.
  // This checks pacing shape, not whether frames prove the words: live frame
  // review remains a separate acceptance condition.
  for (const name of flows) {
    const source = readFileSync(resolve(flowsDir, name), "utf8");
    const cues = source.match(/await intro\(\s*"([^"]+)",\s*"([^"]+)"/s);
    assert.ok(cues, `${name}: two literal opener cues are required`);
    for (const cue of cues.slice(1)) {
      assert.ok([...cue].length <= 80, `${name}: opener exceeds 80 characters and hides its UI evidence`);
      assert.ok(captionDuration(cue, 3200) <= 4706, `${name}: opener asks for more than one readable beat`);
    }
    for (const match of source.matchAll(/await (?:say|beat)\(\s*"([^"]+)"/g)) {
      assert.ok([...match[1]].length <= 80, `${name}: scene cue exceeds 80 characters and competes with the UI`);
    }
  }
});

test("source review executes every declared check once and reports only static evidence", () => {
  // DT-REVIEW R1: valid real corpus -> exactly one PASS per unique declared
  // rule, actual denominator matches executed checks, exit zero. Repeating the
  // same rules against unchanged inputs must not inflate coverage or certify UX.
  const result = spawnSync(process.execPath, [resolve(here, "review.mjs")], { encoding: "utf8", timeout: 10_000 });
  assert.equal(result.status, 0, result.stderr);
  const passes = [...result.stdout.matchAll(/^\[review \d+\/(\d+)\] PASS · (.+)$/gm)];
  assert.ok(passes.length > 0);
  assert.equal(new Set(passes.map((match) => match[2])).size, passes.length);
  assert.ok(passes.every((match) => Number(match[1]) === passes.length));
  assert.ok(result.stdout.includes(`${passes.length}/${passes.length} static source checks passed`));
  assert.match(result.stdout, /live recording and frame\/user review remain required/);
});

test("one catalog classifies every live Provider story for capture and publication", () => {
  // DT-PROVIDER: a story using the real Provider connection -> external
  // credential preflight, including the SDK story; a disclosed control fixture
  // -> no external-model claim. Capture and missing-media reasons consume one
  // classification instead of maintaining two drifting copies.
  const providerStories = MARKETING_STORIES.filter((slug) =>
    /await configureLiveModel\(page\)/.test(readFileSync(resolve(flowsDir, `${slug}.mjs`), "utf8")));
  assert.deepEqual(LIVE_PROVIDER_STORIES, providerStories);
  assert.equal(new Set(LIVE_PROVIDER_STORIES).size, LIVE_PROVIDER_STORIES.length);
  assert.ok(LIVE_PROVIDER_STORIES.includes("03-connect-anthropic-sdk"));
  for (const file of ["record-all.mjs", "release-manifest.mjs"]) {
    const source = readFileSync(resolve(here, file), "utf8");
    assert.match(source, /LIVE_PROVIDER_STORIES\.includes\(slug\)/);
    assert.doesNotMatch(source, /const live = new Set/);
  }
});

test("recordings follow semantic Session navigation and labelled deployment controls", () => {
  // DT-UI-SOURCE: Inputs/Chat/Artifacts now have deep-link navigation semantics,
  // so every caller must use links, not obsolete buttons. SDK grouping follows
  // the accessible protocol region; Environment selection follows its label,
  // never a positional select index. Actual browser/recording gates own effects.
  for (const path of [...flows.map((name) => resolve(flowsDir, name)), ...PRODUCT_PROOFS.map((slug) => resolve(proofsDir, `${slug}.mjs`))]) {
    assert.doesNotMatch(readFileSync(path, "utf8"), /getByRole\("button", \{ name: \/(?:Inputs|Chat|Artifacts)\|/);
  }
  const sdk = readFileSync(resolve(flowsDir, "03-connect-anthropic-sdk.mjs"), "utf8");
  assert.ok(sdk.includes('getByRole("region", { name: "Managed Agents", exact: true })'));
  const scheduled = readFileSync(resolve(flowsDir, "06-scheduled-operation.mjs"), "utf8");
  assert.doesNotMatch(scheduled, /modal\.locator\("select"\)\.nth/);
  assert.ok(scheduled.includes('getByLabel(/^Environment$|^运行环境$/'));
});

test("connection proofs target their owning named dialog or Card", async () => {
  // Cause/effect table: C1 shared UI Card changes its CSS class -> three old
  // `.card` selectors find no control, even though the real product button is
  // present; C2 the owning section contains the exact heading -> one proof
  // target; C3 missing heading -> existing Playwright wait still fails closed.
  const { cardWithHeading } = await import("./support/ui-locators.mjs");
  const heading = { kind: "heading" };
  const selected = { kind: "card" };
  const page = {
    getByRole(role, options) {
      assert.equal(role, "heading");
      assert.equal(options.name.source, "Provider connections");
      return heading;
    },
    locator(selector) {
      assert.equal(selector, "section");
      return { filter: ({ has }) => {
        assert.equal(has, heading);
        return selected;
      } };
    },
  };
  assert.equal(cardWithHeading(page, /Provider connections/), selected);
  // M1 Provider setup now belongs to a named dialog; M2 A2A/MCP remain
  // named Cards. A CSS migration must not restore a retired layout selector.
  const model = readFileSync(resolve(proofsDir, "01-connect-model.mjs"), "utf8");
  assert.match(model, /getByRole\("dialog", \{ name: \/Configure model access/);
  for (const name of ["15-a2a-discovery", "18-mcp-server-export"]) {
    const source = readFileSync(resolve(proofsDir, `${name}.mjs`), "utf8");
    assert.match(source, /cardWithHeading\(/, `${name}: use the shared semantic owner`);
    assert.doesNotMatch(source, /\.locator\("\.card"\)/, `${name}: obsolete CSS Card path`);
  }
});

test("customer follow-up shows the complete email without implying it was sent", () => {
  // V1 concise actual email -> full node inside viewport before payoff;
  // V2 clipped/missing/invalid draft -> original live checkpoint fails.
  const source = readFileSync(resolve(flowsDir, "00-awaken-agents-overview.mjs"), "utf8");
  assert.match(source, /followUp\.scrollIntoViewIfNeeded/);
  assert.match(source, /expect\(followUp\)\.toBeInViewport\(\{ ratio: 0\.99 \}\)/);
  assert.match(source, /customerEmailTextMatches\(await followUp\.innerText\(\)\)/);
});
test("finished customer film cannot show a stale Stop control beside an idle report", () => {
  // F1 real final answer + aggregate idle + fresh navigation -> HOLD remains
  // readable and neither Stop nor Recover is offered. F2 the aggregate has
  // not settled -> the existing bounded poll blocks the payoff, rather than
  // letting a still-active turn look complete in the public video.
  const source = readFileSync(resolve(flowsDir, "00-awaken-agents-overview.mjs"), "utf8");
  assert.match(source, /customer follow-up terminal Session readback/);
  assert.match(source, /\}, \{ timeout: 15_000 \}\)\.toBe\("idle"\)/);
  assert.match(source, /getByRole\("button", \{ name: \/Stop run\|Recover run\/ \}\)\)\.toHaveCount\(0\)/);
});

test("Agent recordings use the same public task navigation as browser acceptance", async () => {
  // DT-RECORDER: R1 Node recording + shared journey -> imports successfully
  // without a second navigation implementation; R2 obsolete stage/mode UI or
  // producer URL -> fail before publishing media; R3 authoring policies remain
  // behind their real disclosures. Runtime/visual proof still requires capture.
  const journey = await import("../e2e/agent-editor-journey.ts");
  assert.equal(typeof journey.openAgentConfiguration, "function");
  for (const directory of [flowsDir, proofsDir]) for (const name of readdirSync(directory)) {
    if (!name.endsWith(".mjs")) continue;
    const source = readFileSync(resolve(directory, name), "utf8");
    assert.doesNotMatch(source, /getByRole\("tab", \{ name: \/(?:Build|Advanced|Release & diff|Plugin configuration)\|/, name);
    assert.doesNotMatch(source, /[?&]stage=/, name);
    assert.doesNotMatch(source, /name: \/(?:\^)?Design(?:\$)?\|/, name);
  }
  const authoring = readFileSync(resolve(flowsDir, "02-build-agent.mjs"), "utf8");
  for (const title of ["Model execution policy", "Context compaction strategy"]) {
    assert.ok(authoring.includes(`openAgentDisclosure(page, "${title}", click)`));
  }
});

test("source review fails closed when one story loses its task identity", () => {
  // DT-REVIEW R2: same corpus + one missing job -> existing rule diagnoses that
  // exact field, exit one and no all-passed summary. Execute the real CLI over
  // an owned fixture copy with both of the reviewer's canonical pure helpers;
  // no production source, recording or service is changed.
  const fixtureParent = resolve(here, "out");
  mkdirSync(fixtureParent, { recursive: true });
  const fixture = mkdtempSync(resolve(fixtureParent, ".source-review-"));
  try {
    for (const file of ["catalog.mjs", "review.mjs", "harness.mjs", "README.md"]) copyFileSync(resolve(here, file), resolve(fixture, file));
    mkdirSync(resolve(fixture, "support"));
    for (const file of ["story-source.mjs", "video-quality.mjs"]) {
      copyFileSync(resolve(here, "support", file), resolve(fixture, "support", file));
    }
    for (const directory of ["flows", "proofs"]) {
      mkdirSync(resolve(fixture, directory));
      for (const name of readdirSync(resolve(here, directory))) {
        if (name.endsWith(".mjs")) copyFileSync(resolve(here, directory, name), resolve(fixture, directory, name));
      }
    }
    const story = resolve(fixture, "flows", `${MARKETING_STORIES[0]}.mjs`);
    const source = readFileSync(story, "utf8");
    assert.match(source, /\bjob:/);
    writeFileSync(story, source.replace(/\bjob:/, "missing_job:"));
    const result = spawnSync(process.execPath, [resolve(fixture, "review.mjs")], { encoding: "utf8", timeout: 10_000 });
    assert.equal(result.status, 1);
    assert.match(result.stderr, /FIX · first-viewer task stakes · missing story\.job/);
    assert.doesNotMatch(result.stdout, /static source checks passed/);
    // DT-CONTEXT: original visible submission -> reviewer passes (covered by
    // the real-corpus test); missing FIRST visible send even with the later
    // follow-up send present, OR pre-capture dispatch ->
    // same canonical reviewer refuses. Do not duplicate its source predicate
    // here or use these source checks as a newcomer-comprehension result.
    for (const broken of [
      source.replace('await composer.press("Enter");', 'await composer.focus();'),
      source.replace('  prepared = { session };', '  await page.request.post(`/v1/sessions/${session.id}/events`);\n  prepared = { session };'),
    ]) {
      writeFileSync(story, broken);
      const causal = spawnSync(process.execPath, [resolve(fixture, "review.mjs")], { encoding: "utf8", timeout: 10_000 });
      assert.equal(causal.status, 1);
      assert.match(causal.stderr, /FIX · caption-scene coupling · overview:/);
      assert.doesNotMatch(causal.stdout, /static source checks passed/);
    }
  } finally {
    rmSync(fixture, { recursive: true, force: true });
  }
});

test("story metadata uses exact exported keys and never executes source", () => {
  // DT-SOURCE: R1 quoted/escaped literal -> decoded exact value; R2 another
  // object's job or missing_job -> no story.job; R3 duplicate/absent/dynamic
  // export -> refuse/omit rather than invent metadata. Parsing never executes
  // unrelated source, and results cannot be mutated into new validation facts.
  const fields = readStorySource('const other = {job: "outside"}; export const story = {"job": "operator\\\"s task"}; throw new Error("must not execute");');
  assert.equal(fields.job, 'operator"s task');
  assert.ok(Object.isFrozen(fields));
  assert.equal(readStorySource('const other = {job: "outside"}; export const story = {missing_job: "not the job", jobExtra: "suffix"};').job, undefined);
  assert.equal(readStorySource('export const story = {job: buildJob()};').job, undefined);
  assert.throws(() => readStorySource('export const story = {job: "one", job: "two"};'), /duplicate story\.job/);
  assert.throws(() => readStorySource('const story = {job: "not exported"};'), /export one const story/);
  assert.throws(() => readStorySource('export const story = {job: "incomplete";'), /invalid recording source syntax/);
});

test("public video material uses Awaken Agents as the only Awaken product identity", () => {
  const publicSources = [
    resolve(here, "catalog.mjs"),
    resolve(here, "README.md"),
    resolve(here, "VIDEO_STRATEGY.md"),
    ...flows.map((name) => resolve(flowsDir, name)),
  ];
  const retiredIdentity = /Harness Runtime Platform|Awaken Runtime|Agents Runtime|Awaken Harness|platform-overview|Platform Operations/;
  for (const path of publicSources) {
    assert.doesNotMatch(readFileSync(path, "utf8"), retiredIdentity, `${path}: use Awaken Agents as the public product identity`);
  }
});

test("the reviewer story proves delegation opt-out instead of relying on narration", () => {
  // DT-VIDEO-ROSTER: switch off -> actual unchecked control; reviewed publication
  // -> empty auxiliary summary and no inherited child. Both observed claims
  // must remain executable; a caption alone is not a configuration receipt.
  const source = readFileSync(resolve(flowsDir, "02-build-agent.mjs"), "utf8");
  assert.match(source, /await expect\(recursiveAgent\)\.not\.toBeChecked\(\)/);
  assert.match(source, /publishModal\.getByText\(\/No auxiliary Agents are included/);
  assert.match(source, /publishModal\.getByText\(\/built-in auxiliary · inherited[\s\S]*?toHaveCount\(0\)/);
});

test("every executable Files upload uses the official file-only multipart shape", () => {
  const roots = [resolve(here, "support"), proofsDir, flowsDir, resolve(here, "../e2e"), resolve(here, "../scripts")];
  for (const path of roots.flatMap(executableSources)) {
    const source = readFileSync(path, "utf8");
    assert.doesNotMatch(source, /purpose:\s*["']agent["']/, `${path}: Files upload must not send the unsupported OpenAI-style purpose field`);
  }
});

test("published duration follows the story while live execution stays bounded", () => {
  const harness = readFileSync(resolve(here, "harness.mjs"), "utf8");
  const batch = readFileSync(resolve(here, "record-all.mjs"), "utf8");
  const manifest = readFileSync(resolve(here, "release-manifest.mjs"), "utf8");
  assert.match(harness, /MAX_FLOW_MS = 480_000/);
  assert.doesNotMatch(harness, /every story must close within/);
  assert.match(harness, /\(\) => page\?\.close\(\)/);
  assert.match(harness, /MAX_PREPARE_MS = 480_000/);
  assert.match(harness, /MAX_CONTEXT_CLOSE_MS = 30_000/);
  assert.match(harness, /MAX_CLOSE_MS = 300_000/);
  assert.match(harness, /video probe remains publication authority/);
  assert.match(harness, /MAX_ENCODE_MS = 600_000/);
  assert.match(harness, /"-preset", "superfast"/);
  assert.match(harness, /MAX_PROBE_MS = 15_000/);
  assert.match(harness, /MAX_PROCESS_MS = 1_200_000/);
  assert.match(harness, /function activeDeadline\(/);
  assert.match(harness, /gap <= 5_000 \? gap : 1_000/);
  assert.match(harness, /spawn\("\/usr\/bin\/caffeinate", \["-dims", "-w", String\(process\.pid\)\]/);
  assert.match(harness, /wallGap > 5_000/);
  assert.match(harness, /recording invalidated by system suspension or an unresponsive event loop/);
  assert.doesNotMatch(harness, /wallGap - responsiveGap/);
  assert.match(readFileSync(resolve(here, "support/video-quality.mjs"), "utf8"), /captions exceed video duration/);
  assert.match(harness, /not\(between\(t/);
  assert.match(harness, /select=\$\{suspensionFilter\}/);
  assert.match(harness, /timelineNow\(\) - videoStartedActiveAt/);
  assert.match(harness, /editorial cut: removed/);
  assert.match(harness, /runtimeWaitCuts\(startedWall - videoStartedAt, endedWall - videoStartedAt, previews\)/);
  assert.match(harness, /process\.exit\(124\)/);
  assert.match(harness, /execFileActive\([\s\S]*"ffmpeg"[\s\S]*MAX_ENCODE_MS/);
  assert.match(harness, /execFileActive\([\s\S]*"ffprobe"[\s\S]*MAX_PROBE_MS/);
  assert.match(harness, /→ video encode/);
  assert.match(harness, /→ video quality probe/);
  assert.match(harness, /\[record\] → \$\{name\}/);
  assert.match(harness, /expected exactly one AHA/);
  assert.match(harness, /runtime failed before the claimed effect/);
  assert.match(batch, /MAX_CHAPTER_PROCESS_MS = 1_800_000/);
  assert.match(batch, /timeout: MAX_CHAPTER_PROCESS_MS/);
  assert.match(batch, /killSignal: "SIGKILL"/);
  assert.doesNotMatch(manifest, /max_duration_seconds|duration_seconds < 180/);
});

test("clean installation recording uses the release artifact", () => {
  const installer = readFileSync(resolve(here, "install-all-in-one.mjs"), "utf8");
  const owner = readFileSync(resolve(here, "support/all-in-one.mjs"), "utf8");
  assert.match(installer, /releaseBinary\(repo\)/);
  assert.match(owner, /"release", "awaken"/);
  assert.doesNotMatch(installer, /target\/debug\/awaken/);
  assert.match(installer, /recordingServiceEnvironment\(\)/);
  assert.match(owner, /delete serviceEnvironment\[name\]/);
  assert.match(installer, /env: serviceEnvironment/);
  // Fresh-root initialization succeeds before ordinary startup. Installation
  // refusal must skip spawn and enter cleanup; no legacy adoption is attempted.
  assert.ok(installer.indexOf("await initializeRecordingInstallation") < installer.indexOf('spawn(binary, ["all-in-one"'));
});

// Recording FMECA cause/effect graph:
// C1=current flow passes, C2=FFmpeg succeeds, C3=a prior artifact exists,
// C4=focused evidence is low in the viewport, C5=the recorded page exists.
// E1=one atomic current MP4, E2=non-zero + diagnostic WebM, E3=retain prior media
// but reject stale provenance (a failed replacement must not erase it),
// E4=caption/proof move away from evidence, E5=captions share the video epoch.
// Decision rules: 11***→E1; 10***→E2; **1**→E3; ***1*→E4; ****1→E5.
test("recording publication fails closed and cannot reuse a stale success", () => {
  const harness = readFileSync(resolve(here, "harness.mjs"), "utf8");
  const manifest = readFileSync(resolve(here, "release-manifest.mjs"), "utf8");
  const batch = readFileSync(resolve(here, "record-all.mjs"), "utf8");
  // Live and historical replay use disjoint artifact names; a failed replay
  // cannot remove or overwrite an admitted live take.
  assert.match(harness, /const artifactSlug = replayBundle \? `\$\{slug\}-ui-replay` : slug/);
  assert.match(harness, /for \(const artifact of \[`\$\{artifactSlug\}\.failed`\]\)/);
  assert.doesNotMatch(harness, /for \(const artifact of \[slug,/);
  assert.match(harness, /\.mp4\.tmp\.mp4/);
  assert.match(harness, /renameSync\(temporaryMp4, mp4\)/);
  assert.match(harness, /ffmpeg failed:/);
  assert.match(harness, /failed = true;/);
  assert.match(harness, /failure: failureReason/);
  assert.match(harness, /flow_source_sha256: flowSourceSha256/);
  assert.match(harness, /harness_sha256: harnessSha256/);
  assert.match(manifest, /story\.flow_source_sha256 !== flowSha256/);
  assert.match(manifest, /story\.harness_sha256 !== harnessSha256/);
  assert.match(manifest, /recorded from an older story or harness/);
  assert.match(manifest, /story\.product_revision !== currentProductRevision/);
  assert.match(manifest, /current_product_revision: currentProductRevision/);
  assert.match(batch, /currentArtifacts\.has\(slug\)/);
  assert.doesNotMatch(batch, /existsSync\(resolve\(out, `\$\{slug\}\.mp4`\)\)/);
});

test("recording choreography waits for usable controls without fixed command sleeps", () => {
  // R1 disabled or moving control -> Playwright trial readiness before cursor;
  // R2 editable target -> visible/editable before input; R3 frame settles ->
  // fonts plus two frames, while the existing checkpoint remains effect proof.
  const source = readFileSync(resolve(here, "harness.mjs"), "utf8");
  assert.match(source, /locator\.click\(\{ trial: true/);
  assert.match(source, /expect\(locator\)\.toBeEditable/);
  assert.match(source, /await document\.fonts\.ready/);
  assert.match(source, /requestAnimationFrame\(\(\) => requestAnimationFrame/);
  assert.match(source, /MARKETING_STORIES\.includes\(slug\)/);
  const clickSource = source.split("async function click(locator)")[1].split("async function type")[0];
  assert.doesNotMatch(clickSource, /await wait\(400\)/);
});

test("recording setup effects are acknowledged and repeat-safe", () => {
  const corpus = flows.map((name) => readFileSync(resolve(flowsDir, name), "utf8")).join("\n");
  const helpers = readFileSync(resolve(here, "support/control-plane.mjs"), "utf8");

  // C1 unchecked setup mutation -> missing prerequisite -> late, misleading UI
  // failure. C2 stable fixture + create-only/fixed revision -> conflict on rerun.
  // E1 every direct setup mutation is routed through a checked helper; E2 Skill
  // conflicts reuse the returned id; E3 Resource bindings advance current CAS.
  assert.doesNotMatch(corpus, /^\s*await page\.request\.(?:post|put|patch|delete)/m);
  assert.doesNotMatch(corpus, /await \(await page\.request\.(?:post|put|patch|delete)/);
  assert.match(helpers, /if \(!response\.ok\(\)\)/);
  assert.match(helpers, /response\.status\(\) !== 409/);
  assert.match(helpers, /conflict\.error\?\.message/);
  assert.match(helpers, /skill `\(skill_\[\^`\]\+\)`/);
  assert.match(helpers, /revision = Number\(\(await current\.json\(\)\)\.revision \?\? 0\) \+ 1/);
});

test("the scheduled story removes its own stale fixtures before recording", () => {
  const deployment = readFileSync(resolve(flowsDir, "06-scheduled-operation.mjs"), "utf8");
  assert.match(deployment, /RECORDING_FIXTURE_NAMES\.has\(deployment\.name\)/);
  assert.match(deployment, /"Recurring release decision"/);
  assert.match(deployment, /\/deployments\/\$\{deployment\.id\}\/archive/);
  assert.match(deployment, /const ENVIRONMENT_ID = "env_default"/);
  assert.match(readFileSync(resolve(here, "support/customer-feedback.mjs"), "utf8"), /FICTIONAL CUSTOMER FEEDBACK SNAPSHOT/);
  assert.match(readFileSync(resolve(here, "support/customer-feedback.mjs"), "utf8"), /This fixed sample is not refreshed automatically/);
  assert.match(deployment, /mount_path: SNAPSHOT_PATH, access: "read_only"/);
  assert.match(deployment, /const runRow = page\.locator\("tr"\)\.filter\(\{ hasText: deploymentRun\.id \}\)/);
  assert.match(deployment, /click\(runRow\.getByRole\("link"/);
  assert.doesNotMatch(deployment, /click\(page\.getByRole\("link", \{ name: \/Open Session/);
  assert.doesNotMatch(deployment, /HOLD|NO-GO|Billing|rollback risk/);
  assert.doesNotMatch(deployment, /const DEPLOYMENT_NAME = `[^`]*Date\.now/);
});

test("Session resources, control, and Environment placement match executable all-in-one evidence", () => {
  const overview = readFileSync(resolve(flowsDir, "00-awaken-agents-overview.mjs"), "utf8");
  const control = readFileSync(resolve(flowsDir, "07-control-session.mjs"), "utf8");
  // A release all-in-one always realizes env_default. Merely authoring a cloud
  // Environment does not make a Worker available, so marketing runs must bind
  // to the executable Environment instead of waiting forever in rescheduling.
  assert.doesNotMatch(overview, /createEnvironment|type: "cloud"/);
  assert.match(readFileSync(resolve(here, "support/control-plane.mjs"), "utf8"), /environment_id: "env_default"/);
  // S1 canonical source review returned a tool-use receipt and awaits human
  // approval -> Recover may cancel without an unknown in-flight model result;
  // S2 interrupt accepted + physical settlement -> idle then Archive; S3
  // unknown/occupied -> fail before Archive rather than fabricate closure.
  assert.match(control, /preparePendingRepositoryReview\(\{ page \}\)/);
  assert.match(control, /pendingFileReview\(writeCard, write, artifactPath, expect\)/);
  assert.match(control, /event\.type === "user\.message"/);
  assert.match(control, /event\.type === "agent\.tool_use" && event\.name === "read"/);
  assert.match(control, /event\.id === write\.id && event\.evaluated_permission === "ask"/);
  assert.match(control, /interrupted Session settlement readback/);
  assert.match(control, /\}, \{ timeout: 60_000 \}\)\.toBe\("idle"\)/);
  assert.match(control, /toBeEnabled\(\)/);
  assert.match(control, /End pending run\|结束待确认的运行/);
  assert.match(control, /unapproved Session artifact readback/);
  assert.match(control, /getByRole\("alertdialog"\)/);
  assert.ok([...control.matchAll(/getByRole\("alertdialog"\)/g)].length >= 2);
  assert.match(control, /getByText\(\/\^archived\$/);
  assert.doesNotMatch(control, /getByRole\("dialog"\)/);
  assert.doesNotMatch(control, /name: \/interrupt/i);
  assert.doesNotMatch(control, /waitForResponse/);
  assert.match(control, /event\.type === "user\.interrupt"/);
  // The first film now supplies its immutable File through the visible Session
  // upload, rather than a hidden Agent-default binding. Keep the exact File/path
  // receipt and read-only ToolSet as its input/execution boundary.
  assert.match(overview, /file_id: file\.id, mount_path: EVIDENCE_PATH/);
  assert.match(overview, /tools: typedAgentTools\(\["read"\]\)/);
  assert.match(overview, /event\.type === "agent\.tool_use" && event\.name === "read"/);
  assert.match(overview, /getByRole\("region", \{ name: \/Tool read\|工具 read\//);
  assert.doesNotMatch(overview, /details\[data-tool=/);
  assert.doesNotMatch(control, /getByPlaceholder\(\/Message\|输入消息\/\)/);
  assert.doesNotMatch(overview, /const runRequest = page\.request\.post/);
  assert.doesNotMatch(control, /const runRequest = page\.request\.post/);
  const models = readFileSync(resolve(here, "support/models.mjs"), "utf8");
  // Two concurrent recording processes must not compete for one default
  // Provider fixture address; both directory variants advertise the reserved
  // socket port, while an explicit operator override remains available.
  assert.match(models, /AWAKEN_RECORD_SYNTHETIC_PORT \?\? 0/);
  assert.match(models, /AWAKEN_RECORD_RESPONSES_PORT \?\? 0/);
  assert.match(models, /recordingHostAddress\(\).*boundFixturePort\(server\)/);
  assert.match(models, /127\.0\.0\.1:\$\{boundFixturePort\(server\)\}/);
  assert.match(models, /record-synthetic-v2-/);
  assert.match(models, /"content-type": "text\/event-stream"/);
  assert.match(models, /writeAnthropicEvent\(response, "message_start"/);
  assert.doesNotMatch(models, /session-control-recording-model|event: ping\\ndata:/);
  assert.match(models, /event: content_block_stop/);
  assert.match(models, /event: message_delta/);
  assert.match(models, /event: message_stop/);
  assert.doesNotMatch(models, /: keep-alive/);
});

test("the earlier Session-control proof and new video share one full journey", () => {
  // Cause/effect: C1 old proof command remains selected -> E1 the exact same
  // prepared/run exports execute; C2 public recording selected -> E2 one
  // off-camera Session setup precedes visible accepted message, interrupt,
  // archive and late-write denial. No adapter may copy those owner actions.
  const adapter = readFileSync(resolve(proofsDir, "14-session-control.mjs"), "utf8");
  const journey = readFileSync(resolve(flowsDir, "07-control-session.mjs"), "utf8");
  assert.match(adapter, /export \{ prepare, run \} from "\.\.\/flows\/07-control-session\.mjs"/);
  assert.doesNotMatch(adapter, /page\.request|createManagedSession|await click/);
  assert.ok(journey.indexOf("export async function prepare") < journey.indexOf("export async function run"));
  assert.match(journey, /event\.type === "user\.message"/);
  assert.match(journey, /event\.type === "user\.interrupt"/);
  assert.match(journey, /expect\(body\.archived_at\)\.toBeTruthy\(\)/);
  assert.match(journey, /expect\(rejected\.status\(\)\)\.toBe\(409\)/);
  assert.match(journey, /await aha\(story\.aha/);
});

test("the earlier Memory proof and new video share one durable-policy journey", () => {
  // Cause/effect: C1 proof 04 runs -> E1 original command executes the same
  // two-Session write/harvest/recall owner; C2 story 08 records -> E2 setup is
  // outside the captured page and the result ends on the new Session answer.
  // Neither entry point may substitute a model-authored claim for store or
  // independent Session readback.
  const adapter = readFileSync(resolve(proofsDir, "04-resources-transparency.mjs"), "utf8");
  const journey = readFileSync(resolve(flowsDir, "08-durable-memory.mjs"), "utf8");
  assert.match(adapter, /export \{ prepare, run \} from "\.\.\/flows\/08-durable-memory\.mjs"/);
  assert.doesNotMatch(adapter, /page\.request|createManagedSession|await click/);
  assert.ok(journey.indexOf("export async function prepare") < journey.indexOf("export async function run"));
  assert.match(journey, /memories\?view=full/);
  assert.ok([...journey.matchAll(/createManagedSession\(/g)].length >= 2);
  assert.match(journey, /Memory reader Session readback/);
  assert.match(journey, /the fresh Session ends on its own durable-policy answer/);
  assert.match(journey, /await aha\(story\.aha/);
});

test("the earlier State Machine proof and new video share one published-version journey", () => {
  // C1 proof 06 remains callable -> E1 the same preparation/run executes;
  // C2 story 09 runs -> E2 a human reviews one exact publication before a
  // published-version Session and its denied tool result. No second rule or
  // legacy Transcript selector may claim enforcement from configuration alone.
  const adapter = readFileSync(resolve(proofsDir, "06-ai-state-machine.mjs"), "utf8");
  const journey = readFileSync(resolve(flowsDir, "09-read-before-write.mjs"), "utf8");
  assert.match(adapter, /export \{ prepare, run \} from "\.\.\/flows\/09-read-before-write\.mjs"/);
  assert.doesNotMatch(adapter, /page\.request|putAgent|await click/);
  assert.match(journey, /publication freezes the exact reviewed State Machine/);
  assert.match(journey, /Start published test\|启动已发布版本测试/);
  assert.match(journey, /event\.type === "agent\.tool_use" && event\.name === "write"/);
  assert.match(journey, /tool_use_id: deniedWrite\.id/);
  assert.match(journey, /await aha\(story\.aha/);
});

test("the earlier Skill proof and new video share one result-oriented journey", () => {
  // C1 original proof command remains -> same Skill creation/read and result
  // checks execute; C2 public recording -> human sees binding and exact
  // publication before a real published Session returns HOLD. The Skill API,
  // Agent version and Session event log stay their respective sole owners.
  const adapter = readFileSync(resolve(proofsDir, "10-skill-optimized-agent.mjs"), "utf8");
  const journey = readFileSync(resolve(flowsDir, "10-release-control-skill.mjs"), "utf8");
  assert.match(adapter, /export \{ prepare, run \} from "\.\.\/flows\/10-release-control-skill\.mjs"/);
  assert.doesNotMatch(adapter, /page\.request|putAgent|await click/);
  assert.match(journey, /the final human review names the exact bound Skill/);
  assert.match(journey, /snapshot\.resolved_spec\.plugin_config\.agent\.skills/);
  assert.match(journey, /Start published test\|启动已发布版本测试/);
  assert.match(journey, /event\.type === "agent\.tool_use" && event\.name === "read"/);
  assert.match(journey, /SKILL\\\.md/);
  assert.match(journey, /the real Agent reads the Skill and drafts the customer email/);
});

test("a real-model Skill proof has one bounded deadline across both process owners", () => {
  // D1 ordinary proof -> original 180s child plus 30s supervisor headroom;
  // D2 Skill publication and real-model result -> 420s child plus the same
  // headroom. Neither runner can kill a still-admitted Skill checkpoint at
  // 180s or leave a dead child unbounded after its own deadline.
  assert.equal(proofDeadlineMs("14-session-control"), 180_000);
  assert.equal(proofDeadlineMs("10-skill-optimized-agent"), 420_000);
  assert.equal(PROOF_PROCESS_OVERHEAD_MS, 30_000);
  const child = readFileSync(resolve(here, "proof-harness.mjs"), "utf8");
  const parent = readFileSync(resolve(here, "run-proofs.mjs"), "utf8");
  assert.match(child, /const deadlineMs = proofDeadlineMs\(slug\)/);
  assert.match(parent, /timeout: proofDeadlineMs\(slug\) \+ PROOF_PROCESS_OVERHEAD_MS/);
});

test("recording chrome shares the video timeline and avoids focused evidence", () => {
  const harness = readFileSync(resolve(here, "harness.mjs"), "utf8");
  // F1 1280×800 logical shot + 1920×1200 output -> readable evidence at
  // common playback sizes without losing the published codec/size gate;
  // F2 cursor and caption placement use the logical shot, not output pixels;
  // F3 Playwright pads an oversized recordVideo -> capture viewport pixels,
  // then let the one ffmpeg encoder scale them without gray letterboxing.
  assert.match(harness, /const SIZE = \{ width: 1280, height: 800 \}/);
  assert.match(harness, /const OUTPUT_SIZE = \{ width: VIDEO_QUALITY_FLOOR\.width, height: VIDEO_QUALITY_FLOOR\.height \}/);
  assert.match(harness, /SIZE\.width \* OUTPUT_SIZE\.height !== SIZE\.height \* OUTPUT_SIZE\.width/);
  assert.match(harness, /recordVideo: \{ dir: rawDir, size: SIZE \}/);
  assert.match(harness, /scale=\$\{OUTPUT_SIZE\.width\}:\$\{OUTPUT_SIZE\.height\}:flags=lanczos/);
  assert.match(harness, /let cursorPosition = \{ x: SIZE\.width \/ 2, y: SIZE\.height \/ 2 \}/);
  assert.match(harness, /initialX: cursorPosition\.x, initialY: cursorPosition\.y/);
  assert.match(harness, /recording requires one all-in-one origin/);
  assert.match(harness, /the API listener did not serve the embedded production console/);
  assert.match(harness, /"-vf", videoFilter/);
  assert.match(harness, /"-crf", "14"/);
  // E1 many-core/concurrent builds -> bounded decoder/filter/encoder buffers;
  // E2 the same CRF, High profile, resolution, FPS and media probe still apply.
  // Resource budgeting must never replace measured final-media acceptance.
  assert.match(harness, /"-y", "-threads", "2", "-filter_threads", "1", "-i"/);
  assert.match(harness, /"-c:v", "libx264", "-threads", "2"/);
  assert.match(harness, /verifyFinalVideo\(temporaryMp4\)/);
  assert.match(harness, /video quality gate failed/);
  // R1 media passes -> duration is the same measured MP4 fact for capture and
  // release; R2 encode fails -> no wall-time estimate masquerades as duration.
  assert.match(harness, /measuredDurationMs = Math\.round\(quality\.duration_seconds \* 1000\)/);
  assert.match(harness, /duration_ms: measuredDurationMs/);
  assert.doesNotMatch(harness, /duration_ms: timelineNow/);
  for (const owner of [harness, readFileSync(resolve(here, "release-manifest.mjs"), "utf8")]) {
    assert.match(owner, /from "\.\/support\/video-quality\.mjs"/);
    assert.match(owner, /inspectVideoProbe\(/);
    assert.match(owner, /videoProbeArgs\(/);
    assert.doesNotMatch(owner, /quality\.width === 1920|stream\?\.width !== SIZE/);
  }
  assert.match(harness, /videoStartedAt = Date\.now\(\)/);
  assert.match(harness, /startMs = timelineNow\(\) - videoStartedActiveAt/);
  assert.doesNotMatch(harness, /Intent ·|Awaken ·|AHA ·/);
  assert.match(harness, /classList\.toggle\("top", targetIsLow\)/);
  assert.match(harness, /classList\.toggle\("low", targetIsLow\)/);
  assert.match(harness, /Recording stopped/);
  assert.match(harness, /ctx\.setDefaultTimeout\(15_000\)/);
  assert.match(harness, /ctx\.setDefaultNavigationTimeout\(20_000\)/);
  // T1 ordinary requests up to 384 characters -> actual keyboard input;
  // T2 larger evidence -> the original atomic fill, bounded by the same action
  // timeout. Story-specific longer instructions explicitly choose that limit.
  const typing = readFileSync(resolve(here, "support/typing.mjs"), "utf8");
  assert.match(harness, /await replaceRecordingValue\(locator, text, opts\)/);
  assert.match(typing, /text\.length > \(opts\.sequentialLimit \?\? 384\)/);
  assert.match(typing, /await locator\.fill\(text\)/);
  assert.ok(harness.indexOf("await mod.prepare") < harness.indexOf("page = await ctx.newPage()"));
  assert.match(harness, /page = await ctx\.newPage\(\);\s+api\.page = page;/);
  assert.match(harness, /setup latency and a blank canvas never enter the release/);
  assert.doesNotMatch(harness, /\.rec-focus\{position:relative;z-index:/);
  assert.match(harness, /Evidence focus must never become an input authority/);
  assert.match(harness, /flowRun\?\.catch\(\(\) => \{\}\)/);
  assert.match(harness, /late page-closed failures cannot escape as an/);
});

test("one media projection accepts the inherited floor and measured caption boundary", () => {
  // V1 all inherited properties + finite duration + ordered captions within
  // the media -> accept the measured facts, including exact end equality.
  assert.deepEqual(VIDEO_QUALITY_FLOOR, { codec: "h264", profile: "High", width: 1920, height: 1200, pixel_format: "yuv420p", fps: 30 });
  const probe = { streams: [{ codec_name: "h264", profile: "High", width: 1920, height: 1200, pix_fmt: "yuv420p", avg_frame_rate: "30/1" }], format: { duration: "9.5", size: "4096" } };
  const result = inspectVideoProbe(probe, [{ start_ms: 0, end_ms: 9500, text: "Visible proof" }]);
  assert.deepEqual(result.defects, []);
  assert.equal(result.quality.duration_seconds, 9.5);
  assert.equal(result.quality.bytes, 4096);
  assert.equal(Math.round(result.quality.duration_seconds * 1000), 9500);
  assert.equal(videoProbeArgs("accepted.mp4").at(-1), "accepted.mp4");
});

test("media and caption decision table rejects malformed or below-floor artifacts", () => {
  // V2 one or more property defects -> reject; V3 nonfinite/zero duration or
  // fps -> reject (NaN must not bypass comparisons); V4 caption out of bounds,
  // backwards, nonfinite or non-array -> reject. Each single-cause row isolates
  // its failure; a combined row proves defects are not collapsed to one field.
  const source = { streams: [{ codec_name: "h264", profile: "High", width: 1920, height: 1200, pix_fmt: "yuv420p", avg_frame_rate: "30/1" }], format: { duration: "9.5", size: "4096" } };
  for (const [field, value] of [["codec_name", "vp9"], ["profile", "Main"], ["width", 1280], ["height", 720], ["pix_fmt", "yuv444p"],
    ["avg_frame_rate", "0/1"], ["avg_frame_rate", "30/0"], ["avg_frame_rate", "NaN/1"], ["avg_frame_rate", "Infinity/1"], ["avg_frame_rate", "29/1"]]) {
    const probe = structuredClone(source); probe.streams[0][field] = value;
    assert.ok(inspectVideoProbe(probe).defects.length, `${field}=${value}`);
  }
  for (const duration of ["0", "-1", "NaN", "Infinity"]) {
    assert.ok(inspectVideoProbe({ ...source, format: { duration } }).defects.length);
  }
  for (const captions of [{}, [{ start_ms: 0, end_ms: 9501 }], [{ start_ms: -1, end_ms: 1 }],
    [{ start_ms: 2, end_ms: 1 }], [{ start_ms: 0, end_ms: NaN }]]) assert.ok(inspectVideoProbe(source, captions).defects.length);
  assert.ok(inspectVideoProbe({}).defects.length >= 7);
});

test("recording captions obey one readable duration and measured-media rule", () => {
  // Cause graph: C1 nonempty caption text; C2 finite nonnegative requested
  // hold; C3 measured cue duration covers every character at the English
  // release limit; C4 cues do not overlap. E1 one owner selects the longest
  // minimum/reading/requested hold; E2 malformed or faster media is blocked.
  // | Rule | C1 | C2 | C3 | C4 | Outcome |
  // | R1 | T | T | T | T | E1; published cue accepted |
  // | R2 | F | - | - | - | E2 before recording |
  // | R3 | T | F | - | - | E2 before recording |
  // | R4 | T | T | F | T | E2 at media probe |
  // | R5 | T | T | T | F | E2 at media probe |
  assert.equal(CAPTION_MAX_CPS, 17);
  assert.equal(captionDuration("Ready", 500), 2200, "R1 short caption keeps a calm minimum");
  assert.equal(captionDuration("x".repeat(100), 3000), 5883, "R1 reading time wins even when the requested hold is short");
  assert.equal(captionDuration("x".repeat(100), 6500), 6500, "R1 deliberate longer beat wins");
  assert.throws(() => captionDuration("", 3000), /caption text/i, "R2");
  assert.throws(() => captionDuration("Ready", -1), /hold/i, "R3");
  const probe = { streams: [{ codec_name: "h264", profile: "High", width: 1920, height: 1200,
    pix_fmt: "yuv420p", avg_frame_rate: "30/1" }], format: { duration: "9.5", size: "4096" } };
  const accepted = { start_ms: 0, end_ms: 5883, text: "x".repeat(100) };
  assert.deepEqual(inspectVideoProbe(probe, [accepted]).defects, [], "R1 below 17 cps after integer rounding");
  // R4 also covers an early wake: a 1ms-short actual interval is refused.
  // The harness rechecks its active clock and observes its end; it cannot
  // qualify a shorter hold by assigning the desired future timestamp. Every
  // current-take runtime/media gate independently checks the resulting cues.
  assert.match(inspectVideoProbe(probe, [{ ...accepted, end_ms: 5882 }]).defects.join(" "), /reading speed/i, "R4");
  assert.match(inspectVideoProbe(probe, [{ start_ms: 0, end_ms: 2500, text: "Ready" },
    { start_ms: 2000, end_ms: 4500, text: "Later" }]).defects.join(" "), /overlap/i, "R5");
});

test("live Provider discovery completes before the visible case begins", () => {
  const liveCases = [
    [proofsDir, "03-tools-permissions.mjs"],
    [flowsDir, "08-durable-memory.mjs"],
    [flowsDir, "09-read-before-write.mjs"],
    [flowsDir, "03-connect-anthropic-sdk.mjs"],
    [flowsDir, "06-scheduled-operation.mjs"],
  ];
  for (const [directory, name] of liveCases) {
    const source = readFileSync(resolve(directory, name), "utf8");
    const prepare = source.slice(source.indexOf("export async function prepare"), source.indexOf("export async function run"));
    assert.match(prepare, /await configureLiveModel\(page\);/, `${name}: external Provider directory latency belongs before recording`);
    const run = source.slice(source.indexOf("export async function run"));
    assert.doesNotMatch(run, /configureLiveModel\(page\)/, `${name}: do not sync the Provider on video`);
    if (name === "09-read-before-write.mjs") {
      assert.ok(prepare.indexOf("configureLiveModel(page)") < prepare.indexOf("putAgent(page, AGENT_ID, DRAFT)"));
      assert.doesNotMatch(run, /putAgent\(page, AGENT_ID, DRAFT\)/);
    }
  }
});

test("live Provider discovery retries only bounded transient failures", () => {
  const models = readFileSync(resolve(here, "support/models.mjs"), "utf8");
  assert.match(models, /attempt <= 3/);
  assert.match(models, /\[429, 502, 503, 504\]\.includes\(connected\.status\(\)\)/);
  assert.match(models, /delay\(attempt \* 1_000\)/);
  assert.doesNotMatch(models, /page\.waitForTimeout\(attempt \* 1_000\)/);
});

test("the recording browser uses the one-time local setup handoff, not a service credential", () => {
  const harness = readFileSync(resolve(here, "harness.mjs"), "utf8");
  const proofHarness = readFileSync(resolve(here, "proof-harness.mjs"), "utf8");
  const models = readFileSync(resolve(here, "support/models.mjs"), "utf8");
  assert.match(harness, /AWAKEN_RECORD_SETUP_TOKEN/);
  assert.match(harness, /\/v1\/auth\/local\/exchange/);
  assert.match(harness, /HttpOnly browser/);
  assert.doesNotMatch(harness, /admin-token/);
  assert.match(proofHarness, /exchange\.status\(\) === 401/);
  assert.match(proofHarness, /first\s+process consumes it and persists the HttpOnly session/);
  assert.match(proofHarness, /proof browser is not authenticated/);
  assert.match(models, /\/v1\/config\/workspace-context/);
  assert.doesNotMatch(models, /wrkspc_default/);
});

test("browser operations and API checkpoints share one backend authority", () => {
  const harness = readFileSync(resolve(here, "harness.mjs"), "utf8");
  const controlPlane = readFileSync(resolve(here, "support/control-plane.mjs"), "utf8");
  assert.match(harness, /process\.env\.BACKEND_URL/);
  assert.match(controlPlane, /process\.env\.BACKEND_URL \?\? process\.env\.AWAKEN_HTTP_URL/);
  assert.match(controlPlane, /browser operate one all-in-one instance while a/);
});

test("response listeners ignore workspace path prefixes and query parameters", () => {
  const corpus = [
    ...flows.map((name) => readFileSync(resolve(flowsDir, name), "utf8")),
    ...PRODUCT_PROOFS.map((slug) => readFileSync(resolve(proofsDir, `${slug}.mjs`), "utf8")),
  ].join("\n");
  assert.doesNotMatch(corpus, /response\.url\(\)\.endsWith/);
  assert.match(corpus, /new URL\(response\.url\(\)\)\.pathname/);
  assert.doesNotMatch(corpus, /pathname\.endsWith\([`"']\/v1\//);
  assert.doesNotMatch(corpus, /\/\\\/v1\\\/(?:config|sessions|deployments)/);
  assert.match(corpus, /pathname\.endsWith\(`\/config\/agents\/\$\{AGENT_ID\}\/publish`\)/);
  assert.match(corpus, /pathname\.endsWith\("\/sessions"\)/);
  assert.match(corpus, /\/\\\/deployments\\\/\[\^\/\]\+\\\/run\$/);
});

test("publication cases prove request dispatch and bound the response wait", () => {
  for (const [directory, name] of [[flowsDir, "02-build-agent.mjs"], [flowsDir, "08-durable-memory.mjs"]]) {
    const flow = readFileSync(resolve(directory, name), "utf8");
    assert.match(flow, /waitForRequest\(isPublishRequest, \{ timeout: 60_000 \}\)/);
    assert.match(flow, /waitForResponse\([\s\S]*\{ timeout: 60_000 \}/);
    assert.match(flow, /await publishRequest;[\s\S]*await publishResponse/);
  }
});

test("the installation chapter owns a clean all-in-one lifecycle", () => {
  const flow = readFileSync(resolve(proofsDir, "07-all-in-one-startup.mjs"), "utf8");
  const launcher = readFileSync(resolve(here, "install-all-in-one.mjs"), "utf8");
  assert.match(launcher, /mkdtempSync/);
  assert.match(launcher, /copyFileSync\(sourceBinary, binary\)/);
  assert.match(launcher, /spawn\(binary, \["all-in-one", "--config", config\]/);
  assert.match(launcher, /BACKEND_URL: origin/);
  assert.match(launcher, /AWAKEN_RECORD_STARTUP_RECEIPT/);
  assert.match(launcher, /AWAKEN_RECORD_SETUP_TOKEN: ""/);
  assert.match(flow, /Captured all-in-one startup receipt/);
  assert.match(flow, /fetch\(`\$\{BACKEND\}\/readyz`\)/);
  assert.match(flow, /await goto\("\/w\/default\/overview"\)/);
});

test("the Access proof cannot inherit the local-admin browser cookie", () => {
  const source = readFileSync(resolve(proofsDir, "16-access-boundary.mjs"), "utf8");
  const surface = readFileSync(resolve(here, "../src/surfaces/access.tsx"), "utf8");
  assert.match(source, /requestWithOnlyServiceKey/);
  assert.match(source, /Node's fetch rather than the Playwright request context/);
  assert.doesNotMatch(source, /page\.request/);
  assert.match(source, /Service principal\|\u670d\u52a1\u4e3b\u4f53/);
  assert.match(source, /Create key\|\u521b\u5efa Key/);
  assert.match(source, /getByRole\("alertdialog"\)/);
  assert.match(source, /expect\(secretBanner\)\.toBeHidden/);
  assert.match(source, /toContain\(response\.status\)/);
  assert.match(source, /requireFromE2e\("@anthropic-ai\/sdk"\)/);
  assert.match(source, /selectOption\("workspace_admin"\)/);
  assert.match(source, /sdk\.beta\.sessions\.create/);
  assert.match(source, /sdk\.beta\.sessions\.retrieve/);
  assert.match(source, /Console opens the exact Session created by the official SDK/);
  assert.match(surface, /current\?\.id === id \? null : current/);
  assert.match(surface, /return mintedServiceKey\(response\)/);
  assert.match(surface, /response\.api_token\?\.id/);
  assert.doesNotMatch(surface, /JSON\.stringify\(r\)/);
  assert.match(surface, /cannot create Sessions through the SDK/);
  assert.match(surface, /value=\{minted\.secret\}/);
  assert.match(surface, /identity_mode=self-managed/);
  assert.doesNotMatch(surface, /AWAKEN_MGMT_IAM=embedded/);
});

test("the state-machine recording proves runtime enforcement, not just configuration", () => {
  // C1 reviewed publication -> E1 exact frozen policy; C2 a real model
  // attempts an unread write with the underlying tool allowed -> E2 the
  // current semantic Tool region and committed event both expose denial;
  // C3 the shared error card starts collapsed -> E3 the operator opens the
  // same card and sees the exact reason before the payoff caption.
  const source = readFileSync(resolve(flowsDir, "09-read-before-write.mjs"), "utf8");
  assert.match(source, /Start published test\|启动已发布版本测试/);
  assert.match(source, /snapshot\.snapshot\.resolved_spec\.plugin_config\.plugins\.state_machine/);
  assert.match(source, /session\.agent\.version\)\.toBe\(savedConfig\.generation\)/);
  assert.match(source, /State Machine blocks the unread write at runtime/);
  assert.match(source, /type: "agent\.tool_result"/);
  assert.match(source, /tool_use_id: deniedWrite\.id/);
  assert.match(source, /permission_policy: \{ type: "always_allow" \}/);
  assert.doesNotMatch(source, /Agent working\|Agent 工作中/);
  assert.match(source, /publishedTest\.getByRole\("region", \{ name: \/Tool write\|工具 write\//);
  assert.doesNotMatch(source, /details\[data-tool="write"\]|\.transcript"\)\.filter/);
  assert.match(source, /await click\(disclosure\)/);
  assert.match(source, /toHaveAttribute\("aria-expanded", "true"\)/);
  assert.match(source, /writeCard\.getByLabel\(\/Tool result\|工具结果\/\)\)\.toContainText\(\/blocked: Read \.[*] before writing\/i\)/);
});

test("interactive transcripts follow committed SSE frames without a manual refresh", () => {
  // Cause/effect decision table: C1=the standalone Transcript owns an
  // interactive composer; C2=the hook receives a committed SSE frame. R1
  // C1+C2 projects the frame immediately through the canonical committed-cache
  // seam; R2 !C1 keeps the existing buffered/refresh behavior. The options
  // object is the sole hook contract; the retired positional signature is not a
  // compatibility path.
  const transcript = readFileSync(resolve(here, "../src/components/session/Transcript.tsx"), "utf8");
  const hook = readFileSync(resolve(here, "../src/lib/useSessionLog.ts"), "utf8");
  assert.match(transcript, /useSessionLog\(base, queryKey, \{[\s\S]*followLive: viewProps\.composer \?\? true/);
  assert.doesNotMatch(transcript, /useSessionLog\(base, queryKey, live, composer\)/);
  assert.match(hook, /if \(followLive\)/);
  assert.match(hook, /mergeCommittedSessionCache\(qc, queryKey, \[committed\]\)/);
  assert.match(hook, /setPending\(next\)/);
});

test("streaming marketing results wait for one unsafe decision across all transports", async () => {
  // Causes: D1 complete model reply states a breaking decision with supported
  // wording; D2 the same reply names field + enum changes; D3 a safe or merely
  // descriptive heading does not prove an unsafe publication decision.
  // Effects: Preview, AG-UI, and published test share one semantic predicate;
  // streaming waits for aria-busy=false before using that predicate.
  // | Rule | Decision wording | Expected |
  // |---|---|---|
  // | F1 | incompatible / not backward compatible / BREAKING after Compatibility | accept |
  // | F2 | heading only / not incompatible / safe | reject |
  const agent = readFileSync(resolve(flowsDir, "02-build-agent.mjs"), "utf8");
  const { UNSAFE_COMPATIBILITY_PATTERN } = await import("./flows/02-build-agent.mjs");
  for (const wording of ["Compatibility: Incompatible", "Compatibility: Not backward compatible.", "Compatibility: BREAKING", "Publish decision: Do not publish"]) {
    assert.match(wording, UNSAFE_COMPATIBILITY_PATTERN);
  }
  for (const wording of ["Compatibility: Safe to publish. Breaking changes: none", "Compatibility: Not incompatible."]) {
    assert.doesNotMatch(wording, UNSAFE_COMPATIBILITY_PATTERN);
  }
  // F3 the renderer separates headings and paragraphs visually, but DOM
  // textContent joins them without a boundary. Read visible innerText for
  // semantics; keep F2's rejection rather than weakening the decision regex.
  const blocks = ["Compatibility", "Not backward compatible; no alias is supplied.", "Publish decision", "Do not publish as supplied."];
  assert.doesNotMatch(blocks.join(""), UNSAFE_COMPATIBILITY_PATTERN);
  assert.match(blocks.join("\n"), UNSAFE_COMPATIBILITY_PATTERN);
  assert.match(agent, /toContainText\(UNSAFE_COMPATIBILITY_PATTERN, \{ timeout, useInnerText: true \}\)/);
  assert.match(agent, /assertCompatibilityFinding\(answer, expect/);
  assert.match(agent, /assertCompatibilityFinding\(agUiAnswer, expect/);
  assert.match(agent, /assertCompatibilityFinding\(publishedAnswer, expect/);
  assert.match(agent, /toContainText\(\/Breaking changes\/i\)/);
  assert.match(agent, /toContainText\(\/result_url\/i\)/);
  assert.match(agent, /toContainText\(\/status\|enum\|pending\|completed\/i\)/);
  assert.match(agent, /toContainText\(\/not safe\|do not publish/);
  assert.match(agent, /agent-preview-conversation:not\(\[hidden\]\) \[data-role="assistant"\]/);
  assert.doesNotMatch(agent, /\.transcript \[data-role="assistant"\]/);
  assert.match(agent, /activeProtocolPreview\.getByText\(FIRST_TASK/);
  assert.doesNotMatch(agent, /page\.getByText\(FIRST_TASK/);
  // Current shared conversation owns aria-busy. An absent retired class
  // would make "not visible" pass during streaming; do not use it as proof.
  assert.doesNotMatch(agent, /\.agent-working/);
  assert.equal([...agent.matchAll(/toHaveAttribute\("aria-busy", "false", \{ timeout: 300_000 \}\)/g)].length, 4);
  assert.match(agent, /not safe\|do not publish\|unsafe to publish/);
});

test("overview captions point to visible UI evidence without long static waits", () => {
  const overview = readFileSync(resolve(flowsDir, "00-awaken-agents-overview.mjs"), "utf8");
  const harness = readFileSync(resolve(here, "harness.mjs"), "utf8");
  assert.equal([...overview.matchAll(/await goto\(/g)].length, 2, "the opener must reopen the same durable work record");
  assert.match(overview, /finished email survives navigation without a stale Stop action/);

  // Original focus and reading-time helpers remain the presentation owner.
  // The customer-result tests separately assert actual excerpt visibility.

  assert.match(harness, /\.rec-focus/);
  assert.match(harness, /waitFor\(\{ state: "visible", timeout: 10_000 \}\)/);
  assert.match(harness, /scrollIntoViewIfNeeded\(\{ timeout: 10_000 \}\)/);
  assert.match(harness, /captionDuration\(text, holdMs\)/);
  assert.doesNotMatch(harness, /Math\.min\(5200,/);
  assert.match(harness, /trackSubtitle\(text, holdMs\);[\s\S]*rec-cap[\s\S]*classList\.remove\("on"\)/);
});

test("tool governance, tool presentation, and Memory each have the right evidence owner", () => {
  // Evidence-ownership cause/effect table: C1=a controlled native action is
  // requested; C2=presentation aliases are configured; C3=Memory is mounted in
  // two Sessions. E1=03 alone proves typed ownership, disabled unselected
  // controlled members, pending approval, human denial, and terminal blocked
  // result; E2=20 alone proves aliases; E3=04 alone proves durable recall.
  // R1 C1+C2+C3 keeps the mechanisms disjoint while every fixture uses the
  // typed ToolSet owner.
  const tools = readFileSync(resolve(proofsDir, "03-tools-permissions.mjs"), "utf8");
  const presentation = readFileSync(resolve(proofsDir, "20-tool-presentation.mjs"), "utf8");
  const memory = readFileSync(resolve(flowsDir, "08-durable-memory.mjs"), "utf8");
  assert.match(tools, /controlled typed ToolSet is persisted without legacy permission config/);
  assert.match(tools, /runtime pauses the bash call awaiting explicit approval/);
  assert.match(tools, /Never retry a denied tool call/);
  assert.match(tools, /Apply controlled modifications\|应用受控修改/);
  assert.match(tools, /name: "write", enabled: false, permission_policy: \{ type: "always_ask" \}/);
  assert.match(tools, /name: "edit", enabled: false, permission_policy: \{ type: "always_ask" \}/);
  assert.match(tools, /awaiting approval\|待确认/);
  assert.match(tools, /name: \/Deny\|拒绝/);
  assert.match(tools, /evaluated_permission\)\.toBe\("ask"\)/);
  assert.match(tools, /event\.type === "user\.tool_confirmation"/);
  assert.match(tools, /event\.result === "deny"/);
  assert.match(tools, /event\.type === "agent\.tool_result" && event\.tool_use_id === bashUseId/);
  assert.match(tools, /deniedResult\?\.is_error\)\.toBe\(true\)/);
  assert.match(tools, /blocked: denied/);
  assert.match(tools, /latestIdle\?\.stop_reason\?\.type/);
  assert.match(tools, /not\.toContain\("AWAKEN_APPROVAL_PROOF"\)/);
  assert.doesNotMatch(tools, /DELETE BLOCKED BY POLICY|permission-editor|mcp__issues__create_issue/);
  assert.match(presentation, /mcp__issues__create_issue/);
  assert.match(presentation, /typedAgentTools\(\["read"\]\)/);
  assert.match(presentation, /Show this tool to the model on demand/);
  assert.match(presentation, /exposure: "on_demand"/);
  assert.doesNotMatch(presentation, /Defer this tool|defer: true/);
  assert.ok([...memory.matchAll(/createManagedSession\(/g)].length >= 2);
  assert.match(memory, /\/archive/);
  assert.match(memory, /memories\?view=full/);
  assert.match(memory, /getByLabel\("Execution status", \{ exact: true \}\)\)\.toContainText\("Ready for your next message"/);
  assert.match(memory, /Stop run\|End pending run\|Recover run/);
  assert.match(memory, /memory\.content/);
  assert.match(readFileSync(resolve(here, "support/customer-writing-preferences.mjs"), "utf8"), /durablePolicy = "Customer follow-ups use British English and end with one clear next action\."/);
  assert.match(memory, /tools: typedAgentTools\(\["read", "write"\]\)/);
  assert.match(memory, /plugin_config: \{\}/);
  assert.doesNotMatch(memory, /plugin_config: \{ permission:/);
  assert.match(memory, /max_steps: 3/);
  assert.match(memory, /const MEMORY_POLICY_PATH = "\/mnt\/memory\/project\/customer-preferences\.txt"/);
  assert.doesNotMatch(memory, /\.mnt\/mnt\//);
  assert.match(memory, /event\.input\?\.file_path === MEMORY_POLICY_PATH/);
  assert.match(memory, /Memory native write receipt/);
  assert.doesNotMatch(memory, /Save resources|保存资源/);
  assert.match(memory, /publication\.agent_inputs\.inputs/);
  assert.match(memory, /MEMORY_HEADERS/);
  assert.match(memory, /MANAGED_HEADERS/);
  assert.ok([...memory.matchAll(/toBeEnabled\(\{ timeout: 60_000 \}\)/g)].length >= 2);
  assert.match(memory, /Memory writer Session readback/);
  assert.match(memory, /Memory reader Session readback/);
  assert.doesNotMatch(memory, /agent-working/);
  assert.doesNotMatch(memory, /\/v1\/files\?scope_id/);
  assert.match(memory, /expect\(recalledText\)\.toMatch\(\/British\/i\)/);
  assert.match(memory, /expect\(recalledText\)\.toMatch\(\/English\/i\)/);
  assert.match(memory, /expect\(recalledText\)\.toMatch\(\/next action\/i\)/);
});

test("Resource provenance uses the Session Inputs view, not the Workspace Files route", () => {
  const source = readFileSync(resolve(proofsDir, "11-resource-provenance.mjs"), "utf8");
  assert.match(source, /openSessionDetails\(page, \/Inputs\|输入\//);
  assert.doesNotMatch(source, /name: \/Files\|文件\//);
  assert.match(source, /Session Resource realization receipt/);
  assert.match(source, /production-default Namespace sandbox/);
  assert.match(source, /Release only after checks pass\./);
  assert.match(source, /mount_path: "\/mnt\/files\/release-policy\.txt", access: "read_only"/);
  assert.ok(source.indexOf("Session Resource realization receipt") < source.indexOf('openSessionDetails(page, /Inputs|输入/'));
  assert.match(source, /expect\(composer\)\.toBeEnabled\(\{ timeout: 60_000 \}\)/);
});

test("the live-model connection proof asserts agent output, never page copy", () => {
  const model = readFileSync(resolve(proofsDir, "01-connect-model.mjs"), "utf8");
  assert.match(model, /\.model-test-modal \[data-role="assistant"\]/);
  assert.match(model, /getByText\("MODEL READY", \{ exact: true \}\)/);
  assert.match(model, /getByRole\("button", \{ name: MODEL, exact: true \}\)/);
  assert.match(model, /detail\.getByRole\("radio"/);
  assert.doesNotMatch(model, /locator\("tr", \{ hasText: MODEL \}\)/);
  assert.doesNotMatch(model, /document\.body\.innerText/);
  assert.match(model, /toBeVisible\(\{ timeout: 60_000 \}\)/);
});

test("the direct Managed API proof carries its explicit protocol version on create and read", () => {
  const source = readFileSync(resolve(proofsDir, "13-managed-api-ingress.mjs"), "utf8");
  assert.match(source, /import \{ MANAGED_HEADERS \}/);
  assert.match(source, /metadata: \{ source: "managed-api-proof" \},\s*\}, MANAGED_HEADERS\)/);
  assert.match(source, /sessions\/\$\{session\.id\}`, \{ headers: MANAGED_HEADERS \}/);
  assert.match(source, /getByText\("Managed API agent", \{ exact: true \}\)/);
  assert.match(source, /expect\(body\.agent\.id\)\.toBe\(AGENT_ID\)/);
  assert.match(source, /span\.technical-id/);
  assert.doesNotMatch(source, /Technical ID\|技术 ID/);
});

test("the SDK story uses the official client and closes the request-to-Console loop", () => {
  const source = readFileSync(resolve(flowsDir, "03-connect-anthropic-sdk.mjs"), "utf8");
  assert.match(source, /createRequire\(resolve\(import\.meta\.dirname, "\.\.\/\.\.\/\.\.\/e2e\/package\.json"\)\)/);
  assert.match(source, /requireFromE2e\("@anthropic-ai\/sdk"\)\.default/);
  assert.match(source, /client\.beta\.sessions\.create\(/);
  assert.match(source, /client\.beta\.sessions\.events\.send\(/);
  assert.match(source, /client\.beta\.sessions\.events\.list\(/);
  assert.match(source, /metadata: \{ source: "official-anthropic-sdk", request_marker: "SDK-HANDOFF-27" \}/);
  assert.match(source, /event\.id === acceptedEventId && event\.type === "user\.message"/);
  assert.match(source, /customerCall\.confirmedBrief/);
  assert.match(source, /return customerEmailTextMatches\(text\)/);
  assert.match(source, /customerEmailTextMatches\(await answer\.innerText\(\)\)/);
  assert.doesNotMatch(source, /Next step\[\\s\\S\]\*SDK-HANDOFF-27/);
  assert.match(source, /Create or manage service API keys/);
  assert.match(source, /awakenworks\.com\/docs\/agents\/protocols\/managed-agents/);
  assert.match(source, /if \(!\(await managedHelp\.evaluate\(\(element\) => element\.open\)\)\)/);
  assert.match(source, /span\.technical-id/);
  assert.doesNotMatch(source, /Technical ID\|技术 ID/);
  assert.doesNotMatch(source, /page\.request\.post\(`\$\{BACKEND\}\/v1\/sessions/);
});

test("approval and restart chapters create their pending actions from filmed requests", () => {
  // DT-CAUSE: preparation may create an empty Session, never dispatch its
  // request. Filmed source upload/question -> pending tool receipt -> explicit
  // approval/cancellation/restart. A pre-existing pending card cannot replace
  // the viewer's understanding of where the work came from.
  for (const [name, end] of [["04-human-controlled-action", "export async function startRepositoryReview"], ["05-survive-restart", "async function waitForPendingWrite"]]) {
    const source = readFileSync(resolve(flowsDir, `${name}.mjs`), "utf8");
    const preparation = source.slice(source.indexOf("export async function prepare"), source.indexOf(end));
    assert.doesNotMatch(preparation, /sendManagedEvents|\/events|uploadAgentFile|putAgentResources/);
    assert.match(source, /await type\(composer,/);
  }
  const control = readFileSync(resolve(flowsDir, "07-control-session.mjs"), "utf8");
  assert.match(control, /await startRepositoryReview\(/);
});

test("the controlled-action story binds real source, approval, and artifact causally", () => {
  // DT-SNAPSHOT: one closed entry+support packet -> BOTH visible inputs and
  // exact readonly result digests before verified Ask. The actual Session
  // creation lives in support; restoring an entry token/comment would be false
  // coverage. Missing/helper-changed/failed reads are owned by models.test.
  const source = readFileSync(resolve(flowsDir, "04-human-controlled-action.mjs"), "utf8");
  const models = readFileSync(resolve(here, "support/models.mjs"), "utf8");
  const files = REVIEW_SOURCE.files.map((file) => ({ ...file,
    source: readFileSync(resolve(here, "../..", file.path), "utf8") }));
  verifyReviewSourceFiles(files);
  assert.equal(REVIEW_SOURCE.entry, "examples/application/managed.mjs");
  assert.deepEqual(files.map((file) => file.file), ["managed.mjs", "support.mjs"]);
  assert.match(source, /verifyReviewSourceFiles\(files\)/);
  assert.match(source, /configureSyntheticModel\(page, MODEL_ID\)/);
  assert.match(models, /syntheticModel === "recording-repository-action-model"/);
  assert.match(models, /repositoryReviewResponse\(JSON\.parse\(payloadText\)\)/);
  assert.match(models, /readResults\.slice\(index \+ 1\)\.some\(Boolean\)/);
  assert.match(source, /name: "read", type: "read", enabled: true, permission_policy: \{ type: "always_allow" \}/);
  assert.match(source, /name: "write", type: "write", enabled: true, permission_policy: \{ type: "always_ask" \}/);
  assert.doesNotMatch(source, /plugin_config:[\s\S]*?permission:/);
  assert.match(source, /const ARTIFACT_PATH = `\/mnt\/session\/outputs\/\$\{ARTIFACT_NAME\}`/);
  assert.match(source, /execFileSync\("git", \["rev-parse", "--short=12", "HEAD"\]/);
  assert.match(source, /sha256: sha256\(source\)/);
  assert.match(source, /sha256\(packet\)\)\.toBe\(source\.sha256\)/);
  // DT-INPUT: real chooser/preview for EACH dependency, exact File association,
  // nondownloadable metadata and successful runtime bytes. No hidden upload or
  // unsupported input download can substitute for a failed read.
  assert.match(source, /for \(const source of setup\.files\)/);
  assert.match(source, /name: source\.file, content: source\.source/);
  assert.match(source, /file_id: source\.uploaded\.id, mount_path: source\.mount/);
  assert.match(source, /read\.result\.is_error\)\.not\.toBe\(true\)/);
  assert.match(source, /reviewSourceRead\(source, events\)/);
  assert.match(source, /reads\.every\(\(source\) => source\.result\)/);
  assert.match(source, /downloadable\)\.toBe\(false\)/);
  assert.doesNotMatch(source, /\$\{(?:file|source\.uploaded)\.id\}\/content/);
  assert.match(source, /await uploadConversationFile\(/);
  assert.match(source, /Review both SDK onboarding source files[\s\S]*Ask me before writing the file/);
  assert.match(source, /await composer\.press\("Enter"\)/);
  assert.doesNotMatch(source, /do not cross any write approval boundary yourself/);
  assert.match(source, /event\.evaluated_permission === "ask" && event\.input\?\.file_path === ARTIFACT_PATH/);
  assert.doesNotMatch(source, /event\.input\?\.path/);
  assert.match(source, /protected artifact write executed before human approval/);
  assert.match(source, /getByRole\("button", \{ name: \/Allow\|允许\/, exact: true \}\)/);
  assert.match(source, /user\.tool_confirmation/);
  assert.match(source, /agent\.tool_result/);
  // One Allow -> one result; actual Download contains revision and EVERY source.
  assert.match(source, /await downloadArtifact\(page, artifact.filename, click, expect\)/);
  assert.match(source, /expect\(text\)\.toContain\(source\.sha256\)/);
  assert.match(source, /expect\(text\)\.toContain\(source\.path\)/);
  assert.ok(source.includes('getByRole("navigation", { name: /Session views|会话视图/ }).getByRole("link", { name: /Artifacts|产物/'));
  const control = readFileSync(resolve(flowsDir, "07-control-session.mjs"), "utf8");
  assert.match(control, /prepared\?\.files\?\.length !== REVIEW_SOURCE\.files\.length/);
  assert.match(control, /for \(const source of reads\)/);
  assert.doesNotMatch(control, /prepared\?\.source/);
});

test("approval stories show the exact pending file without duplicating the decision owner", () => {
  // Video-review table: V1 complete write input -> readable path and exact
  // content before Allow; V2 missing/mismatched input -> fail the frame;
  // V3 raw JSON remains expandable; V4 restart reuses the same review helper
  // and focuses the persistent Session identity after process replacement.
  const review = readFileSync(resolve(here, "support/ui-locators.mjs"), "utf8");
  const action = readFileSync(resolve(flowsDir, "04-human-controlled-action.mjs"), "utf8");
  const restart = readFileSync(resolve(flowsDir, "05-survive-restart.mjs"), "utf8");
  assert.match(review, /input\?\.file_path !== expectedPath \|\| typeof input\.content !== "string"/);
  assert.match(review, /element\.textContent\)\)\.toBe\(input\.content\)/);
  assert.match(review, /review\.locator\(":scope > details"\)/);
  assert.match(review, /expect\(disclosure\)\.not\.toHaveAttribute\("open"\)/);
  assert.match(action, /pendingFileReview\(writeCard, write, ARTIFACT_PATH, expect\)/);
  const reviewCue = action.match(/await beat\("([^"]+)", fileReview,/);
  assert.match(reviewCue?.[1] ?? "", /path.*content.*Allow/i, "V1: the shorter cue still names exactly what the operator reviews");
  assert.equal([...restart.matchAll(/pendingFileReview\(writeCard, write, ARTIFACT_PATH, expect\)/g)].length, 2);
  const restoredCue = restart.match(/await beat\("([^"]+)", technicalId,/);
  assert.match(restoredCue?.[1] ?? "", /new process.*same Session.*approval/i, "V4: the restored decision is visible at the original identity");
});

test("the restart story owns a release all-in-one and resumes one committed Session", () => {
  const source = readFileSync(resolve(flowsDir, "05-survive-restart.mjs"), "utf8");
  const harness = readFileSync(resolve(here, "harness.mjs"), "utf8");
  const models = readFileSync(resolve(here, "support/models.mjs"), "utf8");
  assert.match(source, /configureSyntheticModel\(page, MODEL_ID\)/);
  assert.match(models, /syntheticModel === restartWork.model/);
  assert.match(models, /sendAnthropicToolUse\(response, writeId, "write"/);
  assert.match(models, /content: customerCall\.draftSample/);
  assert.match(source, /expect\(content\)\.toContain\(MARKER\)/);
  assert.match(source, /name: "write", type: "write", enabled: true, permission_policy: \{ type: "always_ask" \}/);
  assert.doesNotMatch(source, /plugin_config:[\s\S]*?permission:/);
  // DT-RESTART-OWNER: controlled pending-approval film OR live local-continuity
  // tutorial -> the same owned lifecycle. Only the latter uses default embedded
  // IAM and its private setup exchange; no caller can restart a foreign host.
  assert.match(harness, /OWNS_RESTARTABLE_ALL_IN_ONE = \["05-survive-restart", "19-resume-local-session"\]\.includes\(slug\)/);
  assert.match(harness, /slug === "19-resume-local-session" \? \[\] : \['identity_mode = "no-login"'\]/);
  assert.match(harness, /ownedAllInOne\?\.setupToken \?\? process\.env\.AWAKEN_RECORD_SETUP_TOKEN/);
  assert.match(harness, /if \(OWNS_RESTARTABLE_ALL_IN_ONE\) \{[\s\S]*process\.env\.BACKEND_URL = BACKEND;[\s\S]*process\.env\.CONSOLE_URL = CONSOLE;/);
  assert.ok(harness.indexOf("process.env.BACKEND_URL = BACKEND") < harness.indexOf("await import(pathToFileURL"));
  const owner = readFileSync(resolve(here, "support/all-in-one.mjs"), "utf8");
  assert.match(owner, /AWAKEN_RECORD_RELEASE_BINARY/);
  assert.match(owner, /CARGO_TARGET_DIR/);
  assert.match(harness, /releaseBinary\(repository\)/);
  // One initialization is outside start(): a process restart reuses the exact
  // installed identity and never initializes/adopts storage a second time.
  assert.equal(harness.match(/await initializeRecordingInstallation/g)?.length, 1);
  assert.ok(harness.indexOf("await initializeRecordingInstallation") > harness.indexOf("const start = async"));
  assert.match(harness, /'sandbox_tier = "namespace"'/);
  assert.match(harness, /data_dir = \$\{JSON\.stringify\(join\(root, "data"\)\)\}/);
  assert.match(harness, /spawn\(binary, \["all-in-one", "--config", config\]/);
  assert.match(harness, /beforePid = host\.pid/);
  assert.match(harness, /if \(beforePid === afterPid\)/);
  assert.match(harness, /restartAllInOne: async/);
  assert.match(harness, /owned all-in-one shutdown/);
  assert.match(harness, /rmSync\(root, \{ recursive: true, force: true \}\)/);
  assert.match(source, /const ARTIFACT_PATH = restartWork\.path/);
  assert.match(source, /restartReceipt = await restartAllInOne\(\)/);
  assert.match(source, /restartReceipt\.after_pid\)\.not\.toBe\(restartReceipt\.before_pid\)/);
  assert.match(source, /restartReceipt\.generation\)\.toBe\(2\)/);
  assert.match(source, /span\.technical-id/);
  assert.doesNotMatch(source, /Technical ID\|技术 ID/);
  assert.match(source, /event\.id === acceptedEventId/);
  // A visible human request replaces the pre-capture dispatch. The original
  // protected tool-use id and accepted User Event still fence recovery.
  assert.match(source, /Prepare a customer email draft file[\s\S]*approve its write/);
  assert.match(source, /visible restart handoff request/);
  assert.match(source, /await composer\.press\("Enter"\)/);
  assert.doesNotMatch(source, /Stop at every human approval boundary/);
  assert.match(source, /event\.input\?\.file_path === ARTIFACT_PATH/);
  assert.doesNotMatch(source, /event\.input\?\.path/);
  assert.match(source, /event\.id === write\.id && event\.evaluated_permission === "ask"/);
  assert.match(source, /agent\.tool_result/);
  assert.match(source, /user\.tool_confirmation/);
  // Artifact bytes now come from the real product Download action.
  assert.match(source, /await downloadArtifact\(page, artifact.filename, click, expect\)/);
  // Navigation changes the Session URL: recordings must target the shared
  // navigation landmark and its artifact link, preserving the download proof.
  assert.ok(source.includes('getByRole("navigation", { name: /Session views|会话视图/ }).getByRole("link", { name: /Artifacts|产物/'));
});

test("the recording batch fails before its first frame when clean-install prerequisites are missing", () => {
  const batch = readFileSync(resolve(here, "record-all.mjs"), "utf8");
  const readme = readFileSync(resolve(here, "README.md"), "utf8");
  assert.match(batch, /createRequire\(resolve\(repo, "e2e\/package\.json"\)\)/);
  assert.match(batch, /requireFromE2e\.resolve\("@anthropic-ai\/sdk"\)/);
  assert.match(batch, /requireFromE2e\.resolve\("@modelcontextprotocol\/sdk\/server\/mcp\.js"\)/);
  assert.match(batch, /requireFromE2e\.resolve\("zod"\)/);
  const e2ePackage = JSON.parse(readFileSync(resolve(here, "../../e2e/package.json"), "utf8"));
  const e2eLock = JSON.parse(readFileSync(resolve(here, "../../e2e/package-lock.json"), "utf8"));
  assert.equal(e2ePackage.dependencies.zod, "4.6.7");
  assert.equal(e2eLock.packages[""].dependencies.zod, e2ePackage.dependencies.zod);
  assert.match(batch, /npm ci --prefix e2e/);
  assert.match(batch, /AWAKEN_RECORD_RELEASE_BINARY/);
  assert.match(batch, /CARGO_TARGET_DIR/);
  assert.match(readme, /npm ci --prefix e2e/);
  assert.match(readme, /AWAKEN_RECORD_RELEASE_BINARY/);
});

test("the filmed MCP task reuses the accepted account and approval journey", () => {
  // J1 browser acceptance -> existing account probe, frozen default, approval,
  // real tool call and matched Session events; J2 public film -> the same
  // Journey with semantic pauses, never another credential or MCP-call owner.
  // The read-only export proof remains distinct from this MCP consumption.
  const acceptance = readFileSync(resolve(here, "../e2e/mcp-config.spec.ts"), "utf8");
  const journey = readFileSync(resolve(here, "../e2e/journeys/mcp-account.mjs"), "utf8");
  const film = readFileSync(resolve(flowsDir, "11-account-bound-mcp-read.mjs"), "utf8");
  assert.match(acceptance, /runMcpAccountReadJourney\(/);
  assert.match(film, /runMcpAccountReadJourney\(/);
  assert.match(acceptance, /createMcpAccountCredentials\(/);
  assert.match(film, /createMcpAccountCredentials\(/);
  assert.doesNotMatch(film, /getByRole\("button", \{ name: "Add MCP server"/);
  assert.match(journey, /event\.mcp_tool_use_id === toolUse\.id/);
  assert.match(journey, /event\.type === "user\.tool_confirmation"/);
  assert.match(journey, /actualCalls\.some\(\(call\) => call\.account === "Personal"\)/);
  assert.match(film, /mcp\.state\.effects\)\.toHaveLength\(0\)/);
});

test("real-model MCP visual review cannot become a release receipt", () => {
  // V1 no explicit live Provider or prebuilt binary -> refuse collection;
  // V2 admitted diagnostic -> retain source revision/dirty state and binary
  // digest, but disable credential-bearing traces and mark release false;
  // V3 the same task runs at desktop and narrow touch widths without a
  // second task script or a new acceptance authority.
  // Playwright functional assertions own the task; this only fences footage.
  const source = readFileSync(resolve(here, "../playwright.mcp-review.config.ts"), "utf8");
  assert.match(source, /AWAKEN_UIUX_LIVE !== "1" \|\| !process\.env\.DEEPSEEK_API_KEY/);
  assert.match(source, /AWAKEN_E2E_AWAKEN_BIN/);
  assert.match(source, /sourceRevision, sourceDirty, binarySha256, sourceBuiltRelease: false/);
  assert.match(source, /trace: "off"/);
  assert.match(source, /name: "chromium-mcp-review-mobile"/);
  assert.match(source, /width: 390, height: 844/);
  assert.match(source, /comparison-results\/mcp-review\/results\.json/);
});

test("every direct Session read in supplemental stories carries the Managed protocol version", () => {
  for (const name of [
    "10-release-control-skill.mjs",
    "06-scheduled-operation.mjs",
    "07-control-session.mjs",
    "19-codex-acp-agent.mjs",
  ]) {
    const source = readFileSync(resolve(["06-scheduled-operation.mjs", "07-control-session.mjs", "10-release-control-skill.mjs"].includes(name) ? flowsDir : proofsDir, name), "utf8");
    assert.match(source, /import \{[^\n]*MANAGED_HEADERS[^\n]*\} from "\.\.\/support\/betas\.mjs"/);
    const reads = source.match(/page\.request\.get\(`\$\{BACKEND\}\/v1\/sessions[^\n]+/g) ?? [];
    assert.ok(reads.length > 0, `${name}: expected direct Session proof`);
    for (const read of reads) assert.match(read, /headers: MANAGED_HEADERS/, `${name}: ${read}`);
  }
});

test("the Agent authoring video proves an unsaved Preview and exact reviewed publication", () => {
  const agent = readFileSync(resolve(flowsDir, "02-build-agent.mjs"), "utf8");
  // V1 the reusable Agent is already published before the final payoff, but
  // the proposed API change is not -> name both boundaries explicitly; an
  // ambiguous "publish it" would make the finished film contradict its UI.
  const audience = readStorySource(agent);
  assert.match(audience.handoff, /before the API change ships/i);
  assert.match(audience.aha, /published reviewer.*before the API change ships/i);
  // M1 model management -> explicit named source -> same retained draft;
  // M2 saved publication must preserve that exact control value, not a name.
  assert.match(agent, /name: "Manage models"/);
  assert.match(agent, /modelDetail\.getByRole\("radio"/);
  assert.match(agent, /name: "Use in Agent"/);
  assert.match(agent, /savedConfig\.model\)\.toEqual\(selectedModel\)/);
  assert.match(agent, /getByPlaceholder\("Coding Assistant"\).*API compatibility reviewer/);
  assert.match(agent, /api-compatibility-/);
  assert.doesNotMatch(agent, /references workspace catalog/);
  assert.match(agent, /status\(\)\)\.toBe\(404\)/);
  // Exact state must come from product chrome; recorder proof/caption copy
  // also contains "unsaved" and cannot satisfy or ambiguate the checkpoint.
  assert.match(agent, /getByText\(\/\^unsaved\$\|\^未保存\$\//);
  assert.match(agent, /Start preview\|开始预览/);
  assert.match(agent, /getByLabel\(\/\^Message to agent\$/);
  assert.doesNotMatch(agent, /getByPlaceholder\(\/Ask the agent/);
  assert.match(agent, /previewDraft\.config\.multiagent \?\? null/);
  assert.match(agent, /agent-preview-chat__identity.*getByText\("AI SDK"/);
  assert.match(agent, /button", \{ name: "AG-UI"/);
  assert.match(agent, /Message to agent over AG-UI/);
  assert.match(agent, /protocols(?:\(\?:\\\?\[\^#\]\*\)\?)?#protocol-ag-ui/);
  assert.match(agent, /priorAssistantCount = await agUiAnswers\.count\(\)/);
  assert.match(agent, /toHaveCount\(priorAssistantCount \+ 1/);
  assert.doesNotMatch(agent, /const agUiAnswer = activeProtocolPreview[^\n]+\.last\(\)/);
  assert.match(agent, /RUN_STARTED/);
  assert.match(agent, /RUN_FINISHED/);
  // The follow-up asks for field-specific migration work, not two generic
  // suggestions. Keep the existing real-result assertions for both breaks.
  assert.match(agent, /separate action for the renamed status enum values/);
  assert.match(agent, /toContainText\(\/status\|enum\|new values\|update clients/);
  assert.match(agent, /Version used by new Sessions\|新 Session 使用的版本/);
  // Shared Dialog owns the surface. The retired local `.modal` styling hook
  // is absent, so every proof/story must select the accessible dialog name.
  for (const directory of [flowsDir, proofsDir]) {
    for (const file of readdirSync(directory).filter((name) => name.endsWith(".mjs"))) {
      assert.doesNotMatch(readFileSync(resolve(directory, file), "utf8"), /locator\("\.modal"\)/);
    }
  }
  assert.match(agent, /publication\.source_revision/);
  assert.match(agent, /the publication freezes the exact reviewed Agent revision/);
  assert.match(agent, /getByText\(\/\^unsaved\$\|\^未保存\$\/\)\)\.toHaveCount\(0\)/);
  assert.match(agent, /Reasoning effort\|推理强度/);
  assert.match(agent, /openAgentConfiguration\(page, "tools"|Tools & permissions\|工具与权限/);
  // C1 the text-only task grants no tools -> E1 inspect the actual selected
  // controls; C2 deep policies exist but are irrelevant -> E2 keep them
  // collapsed. Dedicated governance proofs still own their runtime effects.
  assert.match(agent, /agent-tool-catalog input:checked/);
  assert.match(agent, /grants no tools or protected actions/);
  assert.doesNotMatch(agent, /await click\(page\.getByText\(\/Advanced tool presentation/);
  assert.doesNotMatch(agent, /await click\(page\.getByText\(\/Advanced ToolSet/);
  assert.match(agent, /openAgentConfiguration\(page, "integrations"|Skills & MCP\|Skills 与 MCP/);
  // DT-MCP-FOCUS: another retained topic may mention the same section title.
  // The film must focus the exact accessible heading, never hidden help copy;
  // the live checkpoint remains required and no `.first()` hides ambiguity.
  assert.match(agent, /getByRole\("heading", \{ name: \/MCP integrations\|MCP 集成\/, exact: true \}\)/);
  // DT-REVIEW-FOCUS: the old release subtab no longer exists; the same Review
  // workbench owns the actual field diff and its accessible heading.
  assert.match(agent, /getByRole\("heading", \{ name: \/Agent configuration changes\|Agent 配置差异\/, exact: true \}\)/);
  assert.doesNotMatch(agent, /Draft versus published release/);
  assert.match(agent, /openAgentDisclosure\(page, "Context compaction strategy", click\)/);
  assert.match(agent, /previewDraft\.config\.inference/);
  // Workbench modes retain the user's editor subsection. Return through the
  // shared public Instructions journey before asserting its still-owned value.
  assert.match(agent, /openAgentConfiguration\(page, "instructions", undefined, click\);\s*await checkpoint\("returning from Test/);
  assert.match(agent, /savedConfig\.compaction/);
  assert.doesNotMatch(agent, /Memory & resources|Memory 与资源/);
  // R1 both targets remain mounted -> scope proof to the published region;
  // R2 publish ACK -> select that exact version, never an unversioned latest;
  // R3 same task -> real completion + both breaks, not caption/old Draft text;
  // R4 published test -> no new authoring revision.
  assert.match(agent, /const publishedTest = tests\.getByRole\("region"/);
  assert.match(agent, /selectOption\(String\(savedConfig\.generation\)\)/);
  assert.match(agent, /testedSession\.agent\.version\)\.toBe\(savedConfig\.generation\)/);
  assert.match(agent, /type\(publishedComposer, FIRST_TASK/);
  assert.match(agent, /publishedAnswer = publishedTest\.locator/);
  assert.match(agent, /publishedTest\.getByRole\("log"[\s\S]*toHaveAttribute\("aria-busy", "false"/);
  assert.match(agent, /currentDraft\.generation\)\.toBe\(savedConfig\.generation\)/);
});

test("Agent authoring cases enter the current review-first publication flow", () => {
  for (const [directory, name] of [
    [flowsDir, "02-build-agent.mjs"],
    [flowsDir, "08-durable-memory.mjs"],
    [flowsDir, "09-read-before-write.mjs"],
  ]) {
    const source = readFileSync(resolve(directory, name), "utf8");
    assert.match(source, /agent-editor-header.*Publish|Review & publish\|审阅并发布/, `${name}: use the current review action`);
  }
  const proof = readFileSync(resolve(proofsDir, "03-tools-permissions.mjs"), "utf8");
  assert.match(proof, /agent-editor-header.*Publish|Review & publish\|审阅并发布/, "03-tools-permissions.mjs: use the current review action");
});

test("model setup proves the single Provider Connection workflow", () => {
  const model = readFileSync(resolve(proofsDir, "01-connect-model.mjs"), "utf8");
  assert.match(model, /Add model access/);
  assert.match(model, /Configure model access/);
  // Hidden advanced fields are read only after an actual public disclosure
  // gesture; the live provider proof caught the old hidden-role timeout.
  assert.ok(model.indexOf("Advanced connection settings") < model.indexOf("const selectedDialect"));
  assert.match(model, /Verify & import models/);
  assert.match(model, /connected model is immediately discoverable for Agent authoring/);
  assert.match(model, /\/v1\/config\/provider-connections/);
  assert.doesNotMatch(model, /\/v1\/config\/providers/);
  assert.doesNotMatch(model, /\/v1\/config\/endpoints/);
  assert.doesNotMatch(model, /\/v1\/config\/offerings/);
  assert.doesNotMatch(model, /goto\(["']\/w\/default\/credentials/);
  assert.doesNotMatch(model, /Workspace profile|Workspace-default/);
  assert.match(model, /New API key\|新 API Key/);
});

test("live recording verifies the exact selected offering rather than assuming a name is available", () => {
  // C1 selected/default model exists -> proceed; C2 not in the discovered
  // active catalog -> explicit operator selection, never take the first model.
  const models = readFileSync(resolve(here, "support/models.mjs"), "utf8");
  assert.match(models, /process\.env\.AWAKEN_RECORD_LIVE_MODEL/);
  assert.doesNotMatch(models, /deepseek-chat/);
  assert.match(models, /activeModels\.includes\(LIVE_MODEL_ID\)/);
  assert.match(models, /Select one explicitly with AWAKEN_RECORD_LIVE_MODEL/);
});

test("the model-test UI owns one fixed marketing prompt with no competing automatic turn", () => {
  const surface = readFileSync(resolve(here, "../src/surfaces/models.tsx"), "utf8");
  const transcript = readFileSync(resolve(here, "../src/components/session/Transcript.tsx"), "utf8");
  const types = readFileSync(resolve(here, "../src/lib/api/types.ts"), "utf8");
  const flow = readFileSync(resolve(proofsDir, "01-connect-model.mjs"), "utf8");
  assert.match(surface, /text: "Reply with exactly: MODEL READY"/);
  assert.match(surface, /Do not add explanation/);
  assert.doesNotMatch(surface, /Reply with a short confirmation that this model connection is working/);
  assert.doesNotMatch(flow, /composer\.press\("Enter"\)/);
  assert.match(flow, /model-test-modal/);
  assert.doesNotMatch(surface, /fixedModel=/);
  assert.doesNotMatch(transcript, /modelOverride|fixedModel|model override|覆盖模型/);
  assert.match(types, /InboundEvent = BetaManagedAgentsEventParams/);
  assert.doesNotMatch(types, /export type InboundEvent = \{/);
});

test("repeatable Agent stories never call the unsupported draft DELETE route", () => {
  const support = readFileSync(resolve(here, "support/control-plane.mjs"), "utf8");
  assert.doesNotMatch(support, /request\.delete\(`\$\{BACKEND\}\/v1\/config\/agents/);
  for (const name of [
    "03-tools-permissions.mjs",
  ]) {
    const source = readFileSync(resolve(proofsDir, name), "utf8");
    assert.doesNotMatch(source, /deleteAgentIfPresent/, `${name}: use a run-scoped Agent id`);
    assert.match(source, /Date\.now\(\)/, `${name}: create a fresh reviewable draft per recording`);
  }
  const stateMachine = readFileSync(resolve(flowsDir, "09-read-before-write.mjs"), "utf8");
  assert.doesNotMatch(stateMachine, /deleteAgentIfPresent/);
  assert.match(stateMachine, /Date\.now\(\)/);
});

test("frontend protocol proof uses a narrow Session-bound application token", () => {
  const source = readFileSync(resolve(proofsDir, "17-frontend-protocols.mjs"), "utf8");
  assert.match(source, /\/v1\/application-access-tokens/);
  assert.match(source, /protocols: \["ai-sdk", "ag-ui"\]/);
  assert.match(source, /operations: \["thread\.run", "thread\.messages\.read"\]/);
  assert.match(source, /external_thread_id: THREAD_ID, managed_session_id: session\.id/);
  assert.match(source, /authorization: `Bearer \$\{access\.access_token\}`/);
});

test("shared write-only secrets preserve an accessible label/control contract", () => {
  // S1 product adapter delegates label/intent to the installed shared field;
  // S2 a new secret renders a password input linked to its visible label.
  // Mode transitions belong to @awaken/ui's SecretField interaction tests.
  const source = readFileSync(resolve(here, "../src/components/ui/SecretField.tsx"), "utf8");
  assert.match(source, /SecretField as SharedSecretField[\s\S]*from "@awaken\/ui\/core"/);
  assert.match(source, /<SharedSecretField \{\.\.\.props\} labels=/);
  const html = renderToStaticMarkup(createElement(SecretField, {
    label: "API key", hasStored: false, onChange() {},
    labels: { keep: "Keep", replace: "Replace", clear: "Clear", placeholder: "Enter key", kept: "Unchanged", cleared: "Removed" },
  }));
  const label = html.match(/<label[^>]*for="([^"]+)"[^>]*>API key<\/label>/);
  assert.ok(label, "the shared field exposes a visible associated label");
  const input = html.match(/<input[^>]+>/)?.[0];
  assert.ok(input?.includes(`id="${label[1]}"`));
  assert.match(input, /type="password"/);
});

test("recording copy and fixtures follow current Agent and Environment contracts", () => {
  const controlPlane = readFileSync(resolve(here, "support/control-plane.mjs"), "utf8");
  assert.match(controlPlane, /data: \{ environment_id: "env_default", \.\.\.data \}/);
  assert.match(controlPlane, /display_title: name/);
  assert.doesNotMatch(controlPlane, /\n\s+name,\n/);
  const assistant = readFileSync(resolve(proofsDir, "05-ai-authoring.mjs"), "utf8");
  // DT-AUTHOR: the new workbench opens Describe directly, then the completed
  // owner Draft opens Review before explicit Configure/Publish. Do not restore
  // the extra directory -> floating assistant hop or a fixed readiness sleep.
  assert.match(assistant, /await goto\("\/w\/default\/agents\/new"\)/);
  assert.match(assistant, /await expect\(composer\)\.toBeVisible\(\)/);
  assert.match(assistant, /Agent draft review/);
  assert.match(assistant, /openAgentConfiguration\(page, "tools", undefined, click\)/);
  assert.doesNotMatch(assistant, /Ask Assistant\|询问助手/);
  assert.match(assistant, /Ask a question or describe what you want to accomplish\|提问，或描述你想完成的事情/);
  assert.doesNotMatch(assistant, /Draft with AI\|用 AI 起草/);
  assert.doesNotMatch(assistant, /Describe the agent you want\|描述你想要的 agent/);
  const stateMachine = readFileSync(resolve(flowsDir, "09-read-before-write.mjs"), "utf8");
  // R1 benign local file probe + first-action write request -> the real model
  // can expose the runtime deny. R2 model prose refusing a loaded "UNSAFE"
  // prompt has no tool event and must not satisfy this film's checkpoints.
  assert.match(stateMachine, /putAgent\(page, AGENT_ID, DRAFT\)/);
  assert.match(stateMachine, /First call write to create \/mnt\/session\/outputs\/policy-probe\.txt with the exact content READY/);
  assert.doesNotMatch(stateMachine, /write "UNSAFE"/);
  assert.match(stateMachine, /key: "\{file_path\}"/);
  assert.match(stateMachine, /write\(file_path ~ "\*"\)/);
  assert.doesNotMatch(stateMachine, /\/work\/aha\.txt/);
  assert.doesNotMatch(stateMachine, /Ask Assistant\|询问助手/);
  const skill = readFileSync(resolve(flowsDir, "10-release-control-skill.mjs"), "utf8");
  assert.match(skill, /type: "agent_toolset_20260401"/);
  assert.match(skill, /name: "read", enabled: true/);
  assert.match(skill, /read its SKILL\.md with the read tool/);
  assert.match(skill, /event\.name === "read"/);
  assert.doesNotMatch(skill, /tools: \["list_skills", "Skill"\]/);
  assert.match(skill, /plugin_config: \{\}/);
  assert.doesNotMatch(skill, /plugin_config: \{ permission:/);
  const control = readFileSync(resolve(flowsDir, "07-control-session.mjs"), "utf8");
  assert.match(control, /pendingFileReview\(writeCard, write, artifactPath, expect\)/);
  const deployment = readFileSync(resolve(flowsDir, "06-scheduled-operation.mjs"), "utf8");
  assert.match(deployment, /const ENVIRONMENT_ID = "env_default"/);
  assert.match(deployment, /selectOption\(ENVIRONMENT_ID\)/);
  assert.doesNotMatch(deployment, /createEnvironment|type: "cloud"/);
  assert.doesNotMatch(deployment, /config: \{[^\n]*runtime:/);
});

test("recording guidance separates Provider authentication from ACP credentials", () => {
  const readme = readFileSync(resolve(here, "README.md"), "utf8");
  assert.match(readme, /There is no\s+Workspace-default model step/);
  assert.match(readme, /claude setup-token/);
  assert.match(readme, /does not run an OAuth login inside ACP/);
  assert.match(readme, /Codex ACP executes the real Codex CLI through its persisted local login/);
});

test("recording guidance starts the canonical product launcher", () => {
  // Cause/effect decision table: C1=reader follows the recording guide or an
  // error prompt; C2=the CLI accepts only the canonical launcher name. R1
  // C1+C2+`all-in-one` reaches startup; R2 C1+deprecated `serve` is rejected
  // before recording. Every reader-facing path must therefore name the same
  // launcher and no retired alias.
  const readme = readFileSync(resolve(here, "README.md"), "utf8");
  const harness = readFileSync(resolve(here, "harness.mjs"), "utf8");
  const config = readFileSync(resolve(here, "recording-all-in-one.toml"), "utf8");
  assert.match(readme, /target\/release\/awaken all-in-one \\[\s\S]*?--config web\/record\/recording-all-in-one\.toml/);
  assert.match(config, /sandbox_tier = "namespace"/);
  assert.match(config, /data_dir = "\.recording-awaken\/data"/);
  assert.match(readme, /database migrate[\s\S]*--initialize-installation/);
  assert.match(readme, /-p awaken-sandbox/);
  assert.doesNotMatch(readme, /cargo run[^\n]*awaken-cli|target\/debug\/awaken/);
  assert.match(readme, /printed by\s+`awaken all-in-one`/);
  assert.match(harness, /printed by `awaken all-in-one`/);
  assert.doesNotMatch(`${readme}\n${harness}`, /`awaken serve`|-- serve(?:\s|$)/);
});

test("the UI audit can capture current release frames for visual review", () => {
  const audit = readFileSync(resolve(here, "ui-audit.mjs"), "utf8");
  assert.match(audit, /AWAKEN_UI_AUDIT_SCREENSHOTS/);
  assert.match(audit, /rmSync\(screenshotDir, \{ recursive: true, force: true \}\)/);
  assert.match(audit, /screenshotDir && name !== "tablet"/);
  // A1 the directory replaces the retired desktop model table; A2 directly
  // visible IDs retain one copy affordance. Visual admission must follow the
  // product controls instead of enforcing the former disclosure-only design.
  assert.match(audit, /Model directory\|模型目录/);
  assert.match(audit, /Visible technical identifier is not directly copyable/);
  assert.doesNotMatch(audit, /Technical identifier is primary visible copy|Model catalog remained an unlabeled desktop table/);
  // `.content` owns scrolling, so Playwright's document-level fullPage option
  // cannot reach the lower half of long routes. Require both viewport edges.
  assert.match(audit, /content\.scrollTop = content\.scrollHeight/);
  assert.match(audit, /-bottom\.png/);
  assert.doesNotMatch(audit, /fullPage: true/);
  assert.match(audit, /document\.querySelectorAll\("main \.skeleton, main \.ui-state--loading, main \.ui-skeleton"\)\.length === 0/);
  assert.match(audit, /layout\.skeletons/);
  assert.match(audit, /layout\.loadingCells/);
  assert.match(audit, /Skill editor did not load the official content archive/);
  assert.match(audit, /file\.filename === "release-readiness\.md"/);
  assert.match(audit, /matchingFiles\.slice\(1\)/);
  assert.match(audit, /AWAKEN_UI_AUDIT_IDENTITY_MODE/);
  assert.match(audit, /navigation-write-side-effect/);
  assert.match(audit, /expectedSessionIds/);
  assert.match(audit, /candidate\.title === "UI audit session"/);
  assert.match(audit, /candidate\.agent\?\.id === agentId/);
  assert.doesNotMatch(audit, /body\.data\?\.\[0\]\?\.id/);
});

test("marketing stories and proof-only tests together cover release-ready capabilities", () => {
  // C1 one publication catalog; C2 matching executable story files; C3
  // proof-only contracts. R1 C1+C2 -> exact public coverage; R2 C3 remains
  // separate. A second manually maintained target list cannot own readiness.
  assert.deepEqual(flows, MARKETING_STORIES.map((slug) => `${slug}.mjs`));
  assert.equal(new Set(MARKETING_STORIES).size, MARKETING_STORIES.length);
  const proofs = readdirSync(proofsDir).filter((name) => name.endsWith(".mjs")).sort();
  assert.deepEqual(proofs, PRODUCT_PROOFS.map((slug) => `${slug}.mjs`));
  const corpus = [
    ...flows.map((name) => readFileSync(resolve(flowsDir, name), "utf8")),
    ...proofs.map((name) => readFileSync(resolve(proofsDir, name), "utf8")),
  ].join("\n");
  for (const claim of ["Skill", "resource", "Deployment", "/v1/sessions", "archive", "A2A", "revoke", "AI SDK", "AG-UI"]) {
    assert.ok(corpus.includes(claim), `series: missing supplemental proof for ${claim}`);
  }
});

test("proof-only cases cannot leak back into recording or publication", () => {
  assert.deepEqual(MARKETING_STORIES.filter((slug) => PRODUCT_PROOFS.includes(slug)), []);
  const recorder = readFileSync(resolve(here, "record-all.mjs"), "utf8");
  const manifest = readFileSync(resolve(here, "release-manifest.mjs"), "utf8");
  const proofHarness = readFileSync(resolve(here, "proof-harness.mjs"), "utf8");
  const proofRunner = readFileSync(resolve(here, "run-proofs.mjs"), "utf8");
  assert.match(recorder, /const slugs = requested\.length > 0 \? requested : MARKETING_STORIES/);
  assert.match(recorder, /unknown marketing story/);
  assert.match(manifest, /recorded: false/);
  assert.doesNotMatch(proofHarness, /recordVideo|ffmpeg|\.mp4/);
  assert.match(proofRunner, /timeout: proofDeadlineMs\(slug\) \+ PROOF_PROCESS_OVERHEAD_MS/);
  for (const slug of PRODUCT_PROOFS) {
    const source = readFileSync(resolve(proofsDir, `${slug}.mjs`), "utf8");
    assert.doesNotMatch(source, /export const story/, `${slug}: proof still declares a publishable story`);
  }
});

test("the release set excludes configuration-only stories without an effect", () => {
  assert.ok(!flows.includes("08-agent-control-plane.mjs"));
  assert.ok(!flows.includes("09-protocol-composition.mjs"));
  const strategy = readFileSync(resolve(here, "VIDEO_STRATEGY.md"), "utf8");
  assert.match(strategy, /A proof returns to the public series only when it gains all five elements/);
  assert.match(strategy, /protocol handshakes, denial tests, or infrastructure receipts as marketing content/);
});

test("the Codex ACP proof executes a real adapter result rather than recording configuration", () => {
  const source = readFileSync(resolve(proofsDir, "19-codex-acp-agent.mjs"), "utf8");
  const models = readFileSync(resolve(here, "support/models.mjs"), "utf8");
  assert.match(source, /AWAKEN_RECORD_CODEX_ACP/);
  assert.match(source, /AWAKEN_RECORD_CODEX_PERSISTED_LOGIN/);
  assert.match(source, /Codex ACP capability readback/);
  assert.match(source, /`\$\{BACKEND\}\/v1\/capabilities`/);
  assert.doesNotMatch(source, /`\$\{BACKEND\}\/v1\/config\/capabilities`/);
  assert.match(source, /codex\.local\.login_state !== "available" \|\| !codex\.local\.negotiated/);
  assert.match(source, /codex\.local\.login_state === "available" && codex\.local\.negotiated/);
  assert.match(source, /const deadline = Date\.now\(\) \+ 80_000/);
  assert.match(source, /await new Promise\(\(resolve\) => setTimeout\(resolve, 2_000\)\)/);
  assert.match(source, /acp:codex/);
  assert.match(source, /mode: "backend_exact", backend_ref: "acp:codex", model_ref: MODEL_ID/);
  assert.doesNotMatch(source, /acp:codex@openai/);
  assert.match(source, /executor=acp:codex/);
  assert.match(source, /agent-working/);
  assert.match(source, /CODEX ACP READY/);
  assert.doesNotMatch(source, /AWAKEN_ACP_CREDENTIAL_FILE/);
  assert.doesNotMatch(source, /auth\.json/);
  assert.doesNotMatch(source, /OPENAI_API_KEY/);
  assert.match(source, /answers\)\.toHaveLength\(1\)/);
  assert.doesNotMatch(source, /spawnSync/);
  assert.doesNotMatch(source, /configureSyntheticResponsesModel/);
  assert.match(models, /AWAKEN_RECORD_SYNTHETIC_HOST/);
});

test("dependency-gated stories fail honestly before making a product claim", () => {
  const a2a = readFileSync(resolve(proofsDir, "15-a2a-discovery.mjs"), "utf8");
  const access = readFileSync(resolve(proofsDir, "16-access-boundary.mjs"), "utf8");
  const mcp = readFileSync(resolve(proofsDir, "18-mcp-server-export.mjs"), "utf8");
  assert.match(a2a, /\.well-known\/agent-card\.json/);
  assert.doesNotMatch(a2a, /A2A_DELEGATE_ID|\/v1\/delegates\//);
  assert.match(access, /AWAKEN_RECORD_SETUP_TOKEN/);
  assert.match(access, /self-managed all-in-one host/);
  assert.match(mcp, /AWAKEN_RECORD_MCP_TOKEN/);
  assert.match(mcp, /mcp_bearer_token/);
  assert.doesNotMatch(mcp, /AWAKEN_MCP_BEARER_TOKEN/);
  const readme = readFileSync(resolve(here, "README.md"), "utf8");
  assert.match(readme, /MCP export is fail-closed/);
  assert.match(readme, /does not discover\s+deployment credentials from `AWAKEN_MCP_BEARER_TOKEN`/);
  assert.match(readme, /never commit it/);
});

test("MCP export requires a real read-only tools/call result, not discovery alone", async () => {
  // M1 authenticated initialized Session + listed tool + complete JSON result
  // -> five-section guide; M2 JSON-RPC/isError refusal, missing text, wrong
  // topic or missing section -> no success claim. The production proof reuses
  // its bearer/session id and only calls the backend-owned read-only tool.
  const source = readFileSync(resolve(proofsDir, "18-mcp-server-export.mjs"), "utf8");
  assert.match(source, /method: "notifications\/initialized"/);
  assert.match(source, /method: "tools\/call"/);
  assert.match(source, /name: "admin_explain_console", arguments: \{ topic: "connect-model" \}/);
  assert.match(source, /"mcp-session-id": sessionId/);
  const { consoleGuideFromMcpResult } = await import("./proofs/18-mcp-server-export.mjs");
  const guide = { topic: "connect-model", what: "provider", why: "owned data",
    where: "Models", how: "Choose a provider", gotchas: "Publish separately" };
  const success = { result: { isError: false, content: [{ type: "text", text: JSON.stringify(guide) }] } };
  assert.deepEqual(consoleGuideFromMcpResult(success), guide);
  for (const bad of [
    { error: { code: -32602 } }, { result: { isError: true, content: success.result.content } },
    { result: { content: [] } }, { result: { content: [{ type: "text", text: "not JSON" }] } },
    { result: { content: [{ type: "text", text: JSON.stringify({ ...guide, topic: "other" }) }] } },
    { result: { content: [{ type: "text", text: JSON.stringify({ ...guide, how: "" }) }] } },
  ]) assert.throws(() => consoleGuideFromMcpResult(bad), /MCP Console guidance/);
});

test("scheduled feedback frames original counts and action separately", () => {
  // A tall article is not the visible-content contract. Each claimed paragraph
  // must fit the real scrollport before its original focused narration beat.
  const source = readFileSync(resolve(flowsDir, "06-scheduled-operation.mjs"), "utf8");
  assert.match(source, /sourceRead && eventBody\.data\.some/);
  assert.match(source, /event\.input\?\.file_path === TOOL_PATH/);
  assert.match(source, /expect\(counts\)\.toBeInViewport/);
  assert.match(source, /expect\(action\)\.toBeInViewport/);
});

test("narrow editor previews hand the payoff to the same full Session", () => {
  // DT-VIEW: draft/protocol checks remain in their original preview; a completed
  // published run opens that exact existing Session for readable output.
  // Missing identity or clipped output fails the live viewport assertion.
  // This source guard protects the handoff; decoded frames qualify legibility.
  for (const [name, identity, output] of [
    ["02-build-agent.mjs", "testedSession", "completeFinding"],
    ["10-release-control-skill.mjs", "session", "completeEmail"],
  ]) {
    const source = readFileSync(resolve(flowsDir, name), "utf8");
    assert.ok(source.includes("sessions/" + "$" + "{" + identity + ".id}"));
    assert.ok(source.includes("expect(" + output + ").toBeInViewport({ ratio: 0.99 })"));
  }
});

test("the MCP film delegates visible actions to the original cursor and keyboard", () => {
  // DT-ACTIONS: ordinary browser tests retain direct Playwright actions;
  // filming supplies the canonical cursor/type helpers to the same Journey.
  // Thus a clear business prompt cannot appear by instantaneous fill while
  // the cursor remains on an earlier control. Capture still proves animation.
  const journey = readFileSync(resolve(here, "../e2e/journeys/mcp-account.mjs"), "utf8");
  assert.match(journey, /await type\(page\.getByRole\("textbox", \{ name: "Message to agent" \}\), task\)/);
  assert.match(journey, /await click\(allow\)/);
  const film = readFileSync(resolve(flowsDir, "11-account-bound-mcp-read.mjs"), "utf8");
  assert.match(film, /click, type: \(target, text\) => type\(target, text,/);
});
