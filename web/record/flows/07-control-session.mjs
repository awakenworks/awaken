// One Session-control journey serves the public story and its original proof.
// It branches from the same real pending file review as story 04: the model
// returned a tool receipt before the operator closes the pending action.
import { prepare as preparePendingRepositoryReview, startRepositoryReview } from "./04-human-controlled-action.mjs";
import { FILES_HEADERS, MANAGED_HEADERS } from "../support/betas.mjs";
import { BACKEND, requireOk } from "../support/control-plane.mjs";
import { REVIEW_SOURCE } from "../support/review-source.mjs";
import { pendingFileReview } from "../support/ui-locators.mjs";

let prepared;

export const story = {
  next_step: "End an unwanted pending action and inspect its history.",
  job: "Close a protected Agent Session without approving its write",
  stakes: "A reviewed source and pending protected file write must be stoppable without erasing the request or allowing later work to restart it.",
  handoff: "The archived Session keeps the source read and interrupt receipt for review, while the same API refuses a late message.",
  promise: "End a pending protected action, retain its evidence, and close the Session against later work.",
  effect: "One pending write is interrupted without approval, the Session becomes idle and archived, and a late message receives HTTP 409.",
  aha: "End the pending write. Keep the evidence. Reject the late request.",
  loyalty: "Operators can close a protected action without losing the source and decision trail needed for review.",
  satisfaction: "Ending the run and archiving it each produce an independently readable owner receipt, with no approved file write.",
  advocacy: "A reviewer can open the same Session and verify that archived work cannot silently restart.",
};

export async function prepare({ page }) {
  prepared = await preparePendingRepositoryReview({ page });
  if (prepared?.files?.length !== REVIEW_SOURCE.files.length || !prepared?.session || !prepared?.artifactPath) {
    throw new Error("Session control needs the exact pending source review");
  }
}

export async function run({ page, goto, intro, say, clearCaption, checkpoint, runtimeCheckpoint, aha, expect, click, type, wait, beat }) {
  if (!prepared) throw new Error("Session-control preparation did not create its owned pending review");
  const { session, artifactPath } = prepared;

  await goto(`/w/default/sessions/${session.id}`);
  await intro(
    "Stop an unwanted file change while it is waiting for your approval.",
    "End the pending write, archive its history, and reject a late request.",
  );
  await say("A deterministic response prepares the file; Session controls are real.", 3600);
  const { write, reads } = await startRepositoryReview({ page, setup: prepared, expect, click, type, beat, runtimeCheckpoint });
  const writeCard = page.getByRole("region", { name: /Tool write|工具 write/, exact: true });
  await checkpoint("the Agent read the source and paused one exact write for a person", async () => {
    await expect(writeCard).toContainText(/awaiting approval|待确认/i);
    const read = await page.request.get(`${BACKEND}/v1/sessions/${session.id}/events`, { headers: MANAGED_HEADERS });
    await requireOk(read, "pending source review Event readback");
    const events = (await read.json()).data;
    expect(events.some((event) => event.type === "user.message")).toBe(true);
    // Same packet/source proof as 04; a single old read cannot certify both dependencies.
    expect(reads).toHaveLength(REVIEW_SOURCE.files.length);
    for (const source of reads) {
      expect(events.some((event) => event.type === "agent.tool_use" && event.name === "read"
        && event.id === source.read.id && event.input?.file_path === source.toolPath)).toBe(true);
      expect(events.some((event) => event.type === "agent.tool_result"
        && event.tool_use_id === source.read.id && event.is_error !== true)).toBe(true);
    }
    expect(events.some((event) => event.id === write.id && event.evaluated_permission === "ask")).toBe(true);
    expect(events.some((event) => event.type === "agent.tool_result" && event.tool_use_id === write.id)).toBe(false);
  });
  const review = await pendingFileReview(writeCard, write, artifactPath, expect);
  await beat("The source was read; this exact file is still waiting for approval.", review, 3400);

  const endPending = page.getByRole("button", { name: /End pending run|结束待确认的运行/i, exact: true });
  await expect(endPending).toBeEnabled();
  await say("End the pending action without approving its write.", 3000);
  await click(endPending);
  await click(page.getByRole("alertdialog").getByRole("button", { name: /End pending run|结束待确认的运行/i, exact: true }));
  await expect(page.getByText("Stop request received. Follow the execution status below.", { exact: true })).toBeVisible({ timeout: 15_000 });
  await checkpoint("the operator receives a visible interrupt receipt", async () => {
    const receipt = await page.request.get(`${BACKEND}/v1/sessions/${session.id}/events`, { headers: MANAGED_HEADERS });
    await requireOk(receipt, "Session interrupt receipt readback");
    const body = await receipt.json();
    expect(body.data.some((event) => event.type === "user.interrupt")).toBeTruthy();
    await expect(page.getByText("Stop request received. Follow the execution status below.", { exact: true })).toBeVisible();
  });
  await beat("The accepted source review remains; ending the run has its own receipt.",
    page.getByText("Stop request received. Follow the execution status below.", { exact: true }), 3200);

  await runtimeCheckpoint("the interrupted Run settles before archive is offered", async () => {
    // R1 terminal model receipt + pending protected write + interrupt ->
    // aggregate idle, no approved effect; R2 unknown/occupied predecessor ->
    // fail before an inadmissible archive or a false closure claim.
    await expect.poll(async () => {
      const response = await page.request.get(`${BACKEND}/v1/sessions/${session.id}`, { headers: MANAGED_HEADERS });
      await requireOk(response, "interrupted Session settlement readback");
      return (await response.json()).status;
    }, { timeout: 60_000 }).toBe("idle");
    await expect(endPending).toHaveCount(0);
    const artifact = await page.request.get(`${BACKEND}/v1/files?scope_id=${session.id}`, { headers: FILES_HEADERS });
    await requireOk(artifact, "unapproved Session artifact readback");
    expect((await artifact.json()).data.some((item) => item.filename === artifactPath.split("/").at(-1))).toBe(false);
  });

  await say("Archive fixes the recovered Session as a reviewable record.", 3400);
  await click(page.locator(".session-more-actions > summary"));
  await click(page.getByRole("button", { name: /archive|归档/i, exact: true }));
  await click(page.getByRole("alertdialog").getByRole("button", { name: /archive|归档/i, exact: true }));
  await checkpoint("archive is visible and the managed Session remains retrievable", async () => {
    await expect(page.getByText(/^archived$|^已归档$/, { exact: true })).toBeVisible();
    const read = await page.request.get(`${BACKEND}/v1/sessions/${session.id}`, { headers: MANAGED_HEADERS });
    await requireOk(read, "archived Session readback");
    const body = await read.json();
    expect(body.archived_at).toBeTruthy();
    const rejected = await page.request.post(`${BACKEND}/v1/sessions/${session.id}/events`, {
      headers: MANAGED_HEADERS,
      data: { events: [{ type: "user.message", content: [{ type: "text", text: "new work" }] }] },
    });
    expect(rejected.status()).toBe(409);
  });
  await beat("Archived history stays readable, but the same Session rejects new work.",
    page.getByText(/^archived$|^已归档$/, { exact: true }), 3200);
  await clearCaption();
  await aha(story.aha, 4200);
  await wait(900);
  await clearCaption();
}
