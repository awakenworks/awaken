import { REVIEW_SOURCE, verifyReviewSourceFiles, sha256, reviewSourceRead, reviewSourceMetadata } from "../support/review-source.mjs";
// Review the actual entry and its support from the current checkout, stop at the write
// permission boundary, then let a person approve one downloadable artifact.

import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { configureSyntheticModel } from "../support/models.mjs";
import { FILES_HEADERS, MANAGED_HEADERS } from "../support/betas.mjs";
import {
  BACKEND,
  createManagedSession,
  publishAgent,
  putAgent,
  requireOk,
} from "../support/control-plane.mjs";
import { uploadConversationFile } from "../../e2e/journeys/session-file.mjs";
import { downloadArtifact, pendingFileReview, sessionArtifactRow, READ_ONLY_INPUT_ACCESS } from "../support/ui-locators.mjs";

const REPOSITORY = resolve(import.meta.dirname, "../../..");
const ARTIFACT_NAME = "protocol-onboarding-review.md";
const ARTIFACT_PATH = `/mnt/session/outputs/${ARTIFACT_NAME}`;
const AGENT_ID = "repository-change-reviewer";
const MODEL_ID = "recording-repository-action-model";

export const story = {
  next_step: "Review a source snapshot and approve its output file.",
  job: "Verify protocol onboarding in a real checkout",
  stakes: "A useful source review must cite the real revision, while producing a new artifact remains a human-controlled action.",
  handoff: "The Session retains the checkout revision, read trace, approval receipt, and downloadable verification.",
  promise: "Let an Agent investigate real source code without giving it silent write authority.",
  effect: "The Agent reads the pinned source packet, waits for approval, and produces one inspectable review artifact.",
  aha: "The source stays read-only. Awaken writes the reviewed artifact only after approval.",
  loyalty: "The same permission boundary can govern every repository review without hiding what was approved.",
  satisfaction: "The work ends in a downloadable verification tied to its source revision and approval.",
  advocacy: "A reviewer can verify both the conclusion and the exact source that produced it.",
};

let prepared;

async function sessionEvents(page, sessionId) {
  const response = await page.request.get(`${BACKEND}/v1/sessions/${sessionId}/events`, { headers: MANAGED_HEADERS });
  await requireOk(response, "repository review Event readback");
  return (await response.json()).data;
}

export async function prepare({ page }) {
  const files = REVIEW_SOURCE.files.map((file) => {
    const source = readFileSync(resolve(REPOSITORY, file.path), "utf8");
    return Object.freeze({ ...file, source, sha256: sha256(source) });
  });
  verifyReviewSourceFiles(files);
  const revision = execFileSync("git", ["rev-parse", "--short=12", "HEAD"], {
    cwd: REPOSITORY,
    encoding: "utf8",
    timeout: 10_000,
  }).trim();
  const packet = { revision, entry: REVIEW_SOURCE.entry,
    files: files.map(({ path, toolPath, sha256 }) => ({ path, toolPath, sha256 })) };
  await configureSyntheticModel(page, MODEL_ID);

  await putAgent(page, AGENT_ID, {
    id: AGENT_ID,
    name: "Repository change reviewer",
    description: "Reads the pinned entry and support module and prepares a verification artifact behind explicit write approval.",
    model: { id: MODEL_ID },
    system: `Read every source file exactly once, in the packet order, using its exact readonly toolPath. Review the entry AND its actual imported support module: together they use @anthropic-ai/sdk for Session creation, Event send, committed history readback and a Console Session link. If any read or premise fails, stop without writing. Only after both reads succeed call write exactly once at ${ARTIFACT_PATH}. Use headings Protocol onboarding verification, Source checked, Verified path, Application handoff, Approval boundary, Result. Include repository revision ${revision}, every source path and SHA-256 below, and filename ${ARTIFACT_NAME}. State that the artifact was written only after approval and both sources remained read-only. After write succeeds, reply with headings Repository checked, Approval, Artifact. Never modify a mounted source.
Source packet: ${JSON.stringify(packet)}`,
    tools: [{
      type: "agent_toolset_20260401",
      configs: [
        { name: "read", type: "read", enabled: true, permission_policy: { type: "always_allow" } },
        { name: "write", type: "write", enabled: true, permission_policy: { type: "always_ask" } },
      ],
      default_config: { enabled: false, permission_policy: { type: "always_ask" } },
    }],
    tool_overrides: [],
    mcp_servers: [],
    skills: [],
    max_steps: 7,
    plugins: ["compact"],
    plugin_config: {
      compact: {},
    },
    context_policy: { kind: "keep_last", keep_last: 18 },
  });
  await publishAgent(page, AGENT_ID);
  const session = await createManagedSession(page, {
    agent: AGENT_ID,
    title: "Review protocol onboarding source",
    metadata: reviewSourceMetadata(packet),
  }, MANAGED_HEADERS);
  prepared = Object.freeze({ session, revision, files: Object.freeze(files), artifactPath: ARTIFACT_PATH });
  return prepared;
}

export async function startRepositoryReview({ page, setup, expect, click, type, beat, runtimeCheckpoint }) {
  // DT-PACKET: each canonical dependency is visibly previewed/uploaded; no
  // hidden API upload or source substitute may satisfy the later read proof.
  const files = [];
  for (const source of setup.files) {
    const file = await uploadConversationFile({ page, expect, click,
      name: source.file, content: source.source, mimeType: "text/javascript",
      onPreview: async (preview) => {
        await expect(preview).toContainText(source.source);
        await beat(`Upload ${source.file}, part of the source the Agent will review.`, preview, 4200);
      },
    });
    files.push({ ...source, uploaded: file });
  }
  const composer = page.getByLabel(/Message to agent|给 Agent 的消息/);
  await type(composer, "Review both SDK onboarding source files and write a verification report. Ask me before writing the file.", { sequentialLimit: 200, delay: 34 });
  await composer.press("Enter");
  let started;
  await runtimeCheckpoint("the visible request reads its supplied source and reaches one write approval", async () => {
    started = await waitForPendingReview(page, { ...setup, files });
  });
  return started;
}

async function waitForPendingReview(page, setup) {
  const { session } = setup;
  const deadline = Date.now() + 420_000;
  while (Date.now() < deadline) {
    const events = await sessionEvents(page, session.id);
    const failure = events.find((event) => event.type === "session.error");
    if (failure) throw new Error(`repository review failed before approval: ${JSON.stringify(failure)}`);
    // DT-READ: missing/wrong-file remains incomplete; failed/nontext/wrong
    // bytes refuses the verified frame. Both dependencies use the SAME check.
    const reads = setup.files.map((source) => reviewSourceRead(source, events));
    const write = events.find((event) => event.type === "agent.tool_use" && event.name === "write"
      && event.evaluated_permission === "ask" && event.input?.file_path === ARTIFACT_PATH);
    const awaiting = events.findLast((event) => event.type === "session.status_idle")?.stop_reason?.type === "requires_action";
    const prematureWrite = write && events.some((event) => event.type === "agent.tool_result" && event.tool_use_id === write.id);
    if (prematureWrite) throw new Error("the protected artifact write executed before human approval");
    if (reads.every((source) => source.result) && write && awaiting) {
      return { ...setup, reads, write };
    }
    await delay(1_000);
  }
  throw new Error("repository review did not reach its write approval within 420000ms");
}

export async function run({ page, goto, intro, beat, say, clearCaption, checkpoint, runtimeCheckpoint, aha, expect, click, type, wait }) {
  if (!prepared) await prepare({ page });
  const { session } = prepared;

  await goto(`/w/default/sessions/${session.id}`);
  await intro(
    "Ask an Agent to verify this repository's API onboarding instructions.",
    "Review the proposed verification file, approve its creation, then download it.",
  );
  await say("Deterministic response; the read, approval, write, and download are real.", 3800);
  const { files, reads, revision, write } = await startRepositoryReview({
    page, setup: prepared, expect, click, type, beat, runtimeCheckpoint,
  });

  const inputs = page.getByRole("region", { name: /Conversation inputs|对话输入/, exact: true });
  await checkpoint("the Session receives every exact source dependency as read-only input", async () => {
    const resources = await page.request.get(`${BACKEND}/v1/sessions/${session.id}/resources`, { headers: MANAGED_HEADERS });
    await requireOk(resources, "repository source Resources readback");
    const data = (await resources.json()).data;
    for (const source of files) {
      const row = inputs.locator(".session-inputs__item").filter({ has: page.getByText(source.file, { exact: true }) });
      await expect(row.getByText(READ_ONLY_INPUT_ACCESS)).toBeVisible();
      await click(row.getByText(source.file, { exact: true }));
      const preview = page.getByRole("dialog", { name: source.file, exact: true });
      await expect(preview.getByLabel("Selected file content", { exact: true })).toContainText(source.source);
      await click(preview.locator("details > summary"));
      await expect(preview.getByText(source.mount, { exact: true })).toBeVisible({ timeout: 15_000 });
      await click(preview.getByRole("button", { name: /Close|关闭/, exact: true }));
      expect(data).toEqual(expect.arrayContaining([
        expect.objectContaining({ file_id: source.uploaded.id, mount_path: source.mount }),
      ]));
      const metadata = await page.request.get(`${BACKEND}/v1/files/${source.uploaded.id}`, { headers: FILES_HEADERS });
      await requireOk(metadata, "readonly source File metadata readback");
      expect((await metadata.json()).downloadable).toBe(false);
      const read = reads.find((candidate) => candidate.path === source.path);
      expect(read.result.is_error).not.toBe(true);
      const packet = read.result.content.map((block) => block.text).join("");
      expect(sha256(packet)).toBe(source.sha256);
    }
  });
  await beat(`Pinned to ${revision}. Both source hashes travel with this Session.`, inputs, 2800);

  const readCards = page.getByRole("region", { name: /Tool read|工具 read/, exact: true });
  await checkpoint("the Agent reads both pinned sources before preparing its verification", async () => {
    await expect(readCards).toHaveCount(files.length);
    for (const card of await readCards.all()) await expect(card).toBeVisible({ timeout: 15_000 });
    const events = await sessionEvents(page, session.id);
    for (const source of reads) expect(events.some((event) =>
      event.type === "agent.tool_result" && event.tool_use_id === source.read.id && event.is_error !== true)).toBeTruthy();
    const sessionRead = await page.request.get(`${BACKEND}/v1/sessions/${session.id}`, { headers: MANAGED_HEADERS });
    await requireOk(sessionRead, "repository review Session metadata readback");
    // DT-METADATA M4: missing/nonstring/invalid JSON or any changed/truncated
    // reference fails this original checkpoint; no empty or canonical fallback.
    const metadata = (await sessionRead.json()).metadata;
    expect(metadata).toMatchObject({ repository_revision: revision, source_entry: REVIEW_SOURCE.entry });
    expect(typeof metadata.source_files).toBe("string");
    expect(JSON.parse(metadata.source_files)).toEqual(files.map(({ path, toolPath, sha256 }) => ({ path, toolPath, sha256 })));
  });
  await beat("The trace records both dependencies before any proposed output.", readCards.last(), 3000);

  const writeCard = page.getByRole("region", { name: /Tool write|工具 write/, exact: true });
  await checkpoint("the verification artifact is blocked at an explicit write approval", async () => {
    await expect(writeCard).toBeVisible({ timeout: 15_000 });
    await expect(writeCard).toContainText(/awaiting approval|待确认/i);
    await expect(writeCard).toContainText(ARTIFACT_PATH);
    const events = await sessionEvents(page, session.id);
    expect(events.some((event) => event.id === write.id && event.evaluated_permission === "ask")).toBeTruthy();
    expect(events.some((event) => event.type === "agent.tool_result" && event.tool_use_id === write.id)).toBeFalsy();
  });
  const fileReview = await pendingFileReview(writeCard, write, ARTIFACT_PATH, expect);
  await beat("Review the proposed file's path and full content before Allow.", fileReview, 3400);

  await say("Approve this one artifact after reviewing its path and content.", 2600);
  await click(writeCard.getByRole("button", { name: /Allow|允许/, exact: true }));

  let artifact;
  const answer = page.locator('[data-role="assistant"]').last();
  await runtimeCheckpoint("approval executes one write and commits the final handoff", async () => {
    await expect(answer).toContainText(/Repository checked[\s\S]*Approval[\s\S]*Artifact/i, { timeout: 300_000 });
    await expect.poll(async () => {
      const response = await page.request.get(`${BACKEND}/v1/files?scope_id=${session.id}`, { headers: FILES_HEADERS });
      await requireOk(response, "repository review Artifact listing");
      artifact = (await response.json()).data.find((candidate) => candidate.filename?.includes(ARTIFACT_NAME));
      return Boolean(artifact);
    }, { timeout: 120_000 }).toBeTruthy();
    const events = await sessionEvents(page, session.id);
    expect(events.filter((event) => event.type === "user.tool_confirmation" && event.tool_use_id === write.id
      && event.result === "allow")).toHaveLength(1);
    expect(events.filter((event) => event.type === "agent.tool_result" && event.tool_use_id === write.id)).toHaveLength(1);
  });
  await beat("Allow writes once; the Session keeps the approval receipt.", answer, 3400);

  await click(page.getByRole("navigation", { name: /Session views|会话视图/ }).getByRole("link", { name: /Artifacts|产物/, exact: true }));
  const artifactRow = sessionArtifactRow(page, artifact.filename);
  await checkpoint("the approved review is downloadable and tied to the real checkout", async () => {
    await expect(artifactRow).toBeVisible({ timeout: 15_000 });
    const text = await downloadArtifact(page, artifact.filename, click, expect);
    expect(text).toMatch(/Protocol onboarding verification[\s\S]*Source checked[\s\S]*Verified path[\s\S]*Application handoff[\s\S]*Approval boundary[\s\S]*Result/i);
    expect(text).toContain(revision);
    for (const source of files) {
      expect(text).toContain(source.path);
      expect(text).toContain(source.sha256);
    }
    expect(text).toMatch(/Open in Console|Session link/i);
  });
  await beat("Download the approved file; its source and approval remain traceable.", artifactRow, 3200);

  await clearCaption();
  await aha(story.aha, 5200);
  await wait(800);
  await clearCaption();
}
