// Begin one gated work item, restart the release all-in-one process over the
// same data directory, then approve and finish the exact same Session.

import { setTimeout as delay } from "node:timers/promises";
import { configureSyntheticModel, restartWork } from "../support/models.mjs";
import { customerCall, customerEmailProcedure, customerEmailTextMatches } from "../support/customer-follow-up.mjs";
import { FILES_HEADERS, MANAGED_HEADERS } from "../support/betas.mjs";
import {
  BACKEND,
  createManagedSession,
  publishAgent,
  putAgent,
  requireOk,
} from "../support/control-plane.mjs";
import { downloadArtifact, pendingFileReview, sessionArtifactRow } from "../support/ui-locators.mjs";

const AGENT_ID = "restart-continuity-agent";
const MARKER = restartWork.marker;
const ARTIFACT_NAME = restartWork.filename;
const ARTIFACT_PATH = restartWork.path;
const MODEL_ID = restartWork.model;

export const story = {
  next_step: "Review the downloaded draft before sending it yourself.",
  job: "Finish a customer email after a service restart",
  stakes: "A service restart must not erase the Session, its accepted input, or a pending human decision.",
  handoff: "The same Session survives a new all-in-one process incarnation, accepts its original approval, and produces the requested artifact.",
  promise: "Restart Awaken without rebuilding accepted Agent work from chat logs or memory.",
  effect: "A pending write and its human boundary reappear on the same Session before the work completes once.",
  aha: "The restart keeps the original approval and customer email task.",
  loyalty: "Maintenance and recovery no longer force operators to reconstruct the last accepted task.",
  satisfaction: "The viewer sees one identity move from pending to complete across a real restart.",
  advocacy: "A team can demonstrate recovery with the same Session id, receipt, approval, and artifact.",
};

let prepared;

async function readEvents(page, sessionId) {
  const response = await page.request.get(`${BACKEND}/v1/sessions/${sessionId}/events`, { headers: MANAGED_HEADERS });
  await requireOk(response, "restart continuity Event readback");
  return (await response.json()).data;
}

export async function prepare({ page }) {
  await configureSyntheticModel(page, MODEL_ID);
  await putAgent(page, AGENT_ID, {
    id: AGENT_ID,
    name: "Customer follow-up assistant",
    description: "Completes one accepted work item while preserving its pending approval across service recovery.",
    model: { id: MODEL_ID },
    system: `Call write exactly once at ${ARTIFACT_PATH} with the customer email draft. ${customerEmailProcedure} Put request reference ${MARKER} in a final HTML comment, outside the email. Then state Draft ready, Artifact and Delivery. Do not call another tool.`,
    tools: [{
      type: "agent_toolset_20260401",
      configs: [
        { name: "write", type: "write", enabled: true, permission_policy: { type: "always_ask" } },
      ],
      default_config: { enabled: false, permission_policy: { type: "always_ask" } },
    }],
    tool_overrides: [],
    mcp_servers: [],
    skills: [],
    max_steps: 5,
    plugins: ["compact"],
    plugin_config: {
      compact: {},
    },
    context_policy: { kind: "keep_last", keep_last: 12 },
  });
  await publishAgent(page, AGENT_ID);
  const session = await createManagedSession(page, {
    agent: AGENT_ID,
    title: "Finish the customer email after restart",
    metadata: { continuity_marker: MARKER, recording_case: "real-process-restart" },
  }, MANAGED_HEADERS);
  prepared = { session };
}

async function waitForPendingWrite(page, session) {
  const deadline = Date.now() + 420_000;
  while (Date.now() < deadline) {
    const events = await readEvents(page, session.id);
    const failure = events.find((event) => event.type === "session.error");
    if (failure) throw new Error(`restart story failed before process restart: ${JSON.stringify(failure)}`);
    const write = events.find((event) => event.type === "agent.tool_use" && event.name === "write"
      && event.evaluated_permission === "ask" && event.input?.file_path === ARTIFACT_PATH);
    const latestIdle = events.findLast((event) => event.type === "session.status_idle");
    if (write && latestIdle?.stop_reason?.type === "requires_action") {
      if (events.some((event) => event.type === "agent.tool_result" && event.tool_use_id === write.id)) {
        throw new Error("restart story write executed before its approval and restart boundary");
      }
      return write;
    }
    await delay(1_000);
  }
  throw new Error("restart story did not reach its durable approval boundary within 420000ms");
}

export async function run({ page, goto, intro, beat, say, clearCaption, checkpoint, runtimeCheckpoint, aha, expect, click, type, wait, restartAllInOne }) {
  if (!prepared) await prepare({ page });
  const { session } = prepared;
  const sessionPath = `/w/default/sessions/${session.id}`;

  await goto(sessionPath);
  await intro(
    "Finish a customer email even when Awaken restarts mid-task.",
    "Resume the same approval, then download the email draft.",
  );
  await say("Deterministic response; the restart, recovery, approval, and artifact are live.", 3600);
  const composer = page.getByLabel(/Message to agent|给 Agent 的消息/);
  await expect(composer).toBeEnabled({ timeout: 60_000 });
  await type(composer, "Prepare a customer email draft file and let me approve its write. Confirmed: " + customerCall.confirmedBrief, { sequentialLimit: 320, delay: 34 });
  const accepted = page.waitForResponse((response) => response.request().method() === "POST"
    && new URL(response.url()).pathname.endsWith(`/sessions/${session.id}/events`));
  await composer.press("Enter");
  const response = await accepted;
  await requireOk(response, "visible restart handoff request");
  const acceptedEventId = (await response.json()).data[0]?.id;
  if (typeof acceptedEventId !== "string") throw new Error("restart story did not receive an accepted User Event id");
  let write;
  await runtimeCheckpoint("the visible handoff request reaches its original write approval", async () => {
    write = await waitForPendingWrite(page, session);
  });


  let writeCard = page.getByRole("region", { name: /Tool write|工具 write/, exact: true });
  let technicalId = page.locator("span.technical-id").filter({ hasText: session.id });
  await checkpoint("the accepted work is durably waiting at its human boundary", async () => {
    await expect(technicalId.getByText(session.id, { exact: true })).toBeVisible({ timeout: 15_000 });
    await expect(writeCard).toContainText(/awaiting approval|待确认/i);
    await expect(writeCard).toContainText(ARTIFACT_PATH);
    const events = await readEvents(page, session.id);
    expect(events.some((event) => event.id === acceptedEventId && event.type === "user.message")).toBeTruthy();
    expect(events.some((event) => event.id === write.id && event.evaluated_permission === "ask")).toBeTruthy();
    expect(events.some((event) => event.type === "agent.tool_result" && event.tool_use_id === write.id)).toBeFalsy();
  });
  const beforeReview = await pendingFileReview(writeCard, write, ARTIFACT_PATH, expect);
  await beat("Before restart, the request and pending write are committed.", beforeReview, 3400);

  await say("Now replace the running process, while keeping its persistent data root.", 3000);
  let restartReceipt;
  await checkpoint("a new release all-in-one process restores the same pending Session", async () => {
    restartReceipt = await restartAllInOne();
    expect(restartReceipt.after_pid).not.toBe(restartReceipt.before_pid);
    expect(restartReceipt.generation).toBe(2);
    await page.goto(`${BACKEND}${sessionPath}`, { waitUntil: "domcontentloaded", timeout: 30_000 });
    await expect(page.locator("main")).toBeVisible({ timeout: 20_000 });
    technicalId = page.locator("span.technical-id").filter({ hasText: session.id });
    await expect(technicalId.getByText(session.id, { exact: true })).toBeVisible({ timeout: 20_000 });
    writeCard = page.getByRole("region", { name: /Tool write|工具 write/, exact: true });
    await expect(writeCard).toContainText(/awaiting approval|待确认/i, { timeout: 20_000 });
    const read = await page.request.get(`${BACKEND}/v1/sessions/${session.id}`, { headers: MANAGED_HEADERS });
    await requireOk(read, "post-restart Session readback");
    expect((await read.json()).metadata).toMatchObject({ continuity_marker: MARKER, recording_case: "real-process-restart" });
    const events = await readEvents(page, session.id);
    expect(events.some((event) => event.id === acceptedEventId)).toBeTruthy();
    expect(events.some((event) => event.id === write.id && event.evaluated_permission === "ask")).toBeTruthy();
    expect(events.some((event) => event.type === "agent.tool_result" && event.tool_use_id === write.id)).toBeFalsy();
  });
  await pendingFileReview(writeCard, write, ARTIFACT_PATH, expect);
  await beat("The new process restores the same Session and approval.", technicalId, 3400);

  await say("Approve the original request. Nothing is recreated or resubmitted.", 2600);
  await click(writeCard.getByRole("button", { name: /Allow|允许/, exact: true }));
  let artifact;
  const answer = page.locator('[data-role="assistant"]').last();
  await runtimeCheckpoint("the recovered work completes once after its original approval", async () => {
    await expect(answer).toContainText(/Draft ready[\s\S]*Artifact[\s\S]*customer-follow-up.md[\s\S]*Not sent/i, { timeout: 300_000 });
    await expect.poll(async () => {
      const response = await page.request.get(`${BACKEND}/v1/files?scope_id=${session.id}`, { headers: FILES_HEADERS });
      await requireOk(response, "restart continuity Artifact listing");
      artifact = (await response.json()).data.find((candidate) => candidate.filename?.includes(ARTIFACT_NAME));
      return Boolean(artifact);
    }, { timeout: 120_000 }).toBeTruthy();
    const events = await readEvents(page, session.id);
    expect(events.filter((event) => event.type === "user.tool_confirmation" && event.tool_use_id === write.id
      && event.result === "allow")).toHaveLength(1);
    expect(events.filter((event) => event.type === "agent.tool_result" && event.tool_use_id === write.id)).toHaveLength(1);
  });
  await beat("The original customer email task finishes after your approval.", answer, 3200);

  await click(page.getByRole("navigation", { name: /Session views|会话视图/ }).getByRole("link", { name: /Artifacts|产物/, exact: true }));
  const artifactRow = sessionArtifactRow(page, artifact.filename);
  await checkpoint("the post-restart artifact remains attached to the original Session", async () => {
    await expect(artifactRow).toBeVisible({ timeout: 15_000 });
    const content = await downloadArtifact(page, artifact.filename, click, expect);
    expect(customerEmailTextMatches(content)).toBe(true);
    expect(content).toContain(MARKER);
  });
  await beat("One Session now holds the pre-restart request and post-restart result.", artifactRow, 3200);

  await clearCaption();
  await aha(story.aha, 5200);
  await wait(800);
  await clearCaption();
}
