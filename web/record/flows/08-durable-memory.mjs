// One Memory journey serves the original proof and a task-shaped public story:
// a real-model Session writes a policy; a fresh Session recalls it without chat history.
import { closeAgentDrawers, openAgentConfiguration } from "../../e2e/agent-editor-journey.ts";
import { LIVE_MODEL_ID, configureLiveModel } from "../support/models.mjs";
import { MANAGED_HEADERS, MEMORY_HEADERS } from "../support/betas.mjs";
import { BACKEND, createManagedSession, putAgent, requireJson, requireOk } from "../support/control-plane.mjs";
import { typedAgentTools } from "../../test-support/agent-tools.mjs";
import { durablePolicy, hasWritingPreferenceFacts } from "../support/customer-writing-preferences.mjs";

const RUN = Date.now();
const AGENT = `customer-preferences-assistant-${RUN}`;
const MEMORY_POLICY_PATH = "/mnt/memory/project/customer-preferences.txt";
let prepared;

export const story = {
  next_step: "Save a team preference and verify it in a fresh conversation.",
  job: "Keep customer-writing preferences across conversations",
  stakes: "A team cannot rely on a safety rule that disappears when one Agent conversation closes or gets silently inferred from an older chat.",
  handoff: "The second Session states the exact customer-writing preference from the durable Memory store, with its own history and a traceable source.",
  promise: "Record a reviewed operating rule once, then recall it in an independent new Session.",
  effect: "The first Session writes the bound Memory; after archive, a new real-model Session recalls the rule without shared chat history.",
  aha: "The new conversation recalls the saved writing preferences without the previous chat history.",
  loyalty: "The reviewed rule stays available for later work rather than depending on one transcript.",
  satisfaction: "The operator sees both the Memory readback and a fresh answer with the saved communication preferences.",
  advocacy: "A reviewer can compare the durable store with the new Session instead of trusting a remembered chat claim.",
};

export async function prepare({ page }) {
  await configureLiveModel(page);
  const store = await requireJson(await page.request.post(`${BACKEND}/v1/memory_stores`, {
    headers: MEMORY_HEADERS,
    data: { name: "Customer communication preferences" },
  }), "Memory Store create");
  await putAgent(page, AGENT, {
      id: AGENT,
      name: "Customer follow-up assistant",
      model: { id: LIVE_MODEL_ID },
      system: `Persistent project Memory is mounted at /mnt/memory/project. For a write request, call write once at ${MEMORY_POLICY_PATH}. Use this absolute bound path, not a workspace-relative directory. For a recall request, use the recalled durable Memory context and answer concisely. Never inspect directories.`,
      tools: typedAgentTools(["read", "write"]),
      plugins: [],
      plugin_config: {},
      context_policy: { kind: "keep_all" },
      max_steps: 3,
  });
  prepared = { store };
}

export async function run({ page, goto, say, clearCaption, intro, checkpoint, runtimeCheckpoint, aha, expect, click, type, wait, beat }) {
  if (!prepared) throw new Error("Memory story preparation did not create its owned store and Agent");
  const { store } = prepared;

  await goto(`/w/default/agents/${AGENT}`);
  await intro(
    "Remember our team's customer-writing preferences in a new conversation.",
    "Save the writing preferences and use them in a fresh conversation.",
  );
  await say("Controlled test data; Memory writes and real model recall are live.", 3500);
  await openAgentConfiguration(page, "knowledge", undefined, click);
  await say("Save the team's customer-writing preferences here.", 2200);
  await click(page.getByRole("button", { name: /bind a store|绑定记忆库/ }));
  await page.getByLabel(/Store|记忆库/).selectOption(store.id);
  await type(page.getByLabel(/Mount path|挂载路径/), "/mnt/memory/project");
  await type(
    page.getByLabel(/Instructions for this resource|该资源的注入提示词/),
    "Write requested facts here and read them back in every fresh session.",
    { delay: 9 },
  );
  await say("Review this Memory binding before publishing the Agent.", 2200);
  await closeAgentDrawers(page, undefined, click);
  await click(page.locator(".agent-editor-header").getByRole("button", { name: /^Publish$|^发布$/ }));
  const publishModal = page.getByRole("dialog", { name: /Publish changes|发布改动/ });
  let savedConfig;
  let savedResources;
  await checkpoint("the publication confirmation includes the exact Memory binding", async () => {
    await expect(publishModal.getByText(/Version used by new Sessions|新 Session 使用的版本/)).toBeVisible();
    await expect(publishModal.getByText("/mnt/memory/project", { exact: true })).toBeVisible();
    savedConfig = await requireJson(await page.request.get(`${BACKEND}/v1/config/agents/${AGENT}`), "Memory Agent readback");
    savedResources = await requireJson(await page.request.get(`${BACKEND}/v1/config/agents/${AGENT}/resources`), "Memory Resource readback");
    expect(savedResources.revision).toBe(1);
    expect(savedResources.inputs[0].target.id).toBe(store.id);
  });
  const isPublishRequest = (request) =>
    new URL(request.url()).pathname.endsWith(`/config/agents/${AGENT}/publish`) &&
    request.method() === "POST";
  const publishRequest = page.waitForRequest(isPublishRequest, { timeout: 60_000 });
  const publishResponse = page.waitForResponse(
    (response) => isPublishRequest(response.request()),
    { timeout: 60_000 },
  );
  await click(publishModal.getByRole("button", { name: /Publish|发布/, exact: true }));
  await publishRequest;
  const publishHttp = await publishResponse;
  expect(publishHttp.ok()).toBeTruthy();
  const publish = await publishHttp.json();
  await checkpoint("the published fingerprint freezes Agent config and Resource revision 1", async () => {
    const response = await page.request.get(`${BACKEND}/v1/config/publications/${publish.fingerprint}`);
    await requireOk(response, "Memory publication readback");
    const publication = await response.json();
    expect(publication.source_revision).toBe(savedConfig.generation);
    expect(publication.agent_inputs.revision).toBe(savedResources.revision);
    expect(publication.agent_inputs.inputs).toEqual(savedResources.inputs);
  });

  const first = await createManagedSession(page, { agent: AGENT, title: "Write durable memory" }, MANAGED_HEADERS);
  await goto(`/w/default/sessions/${first.id}`);
  await beat("Save British English and a clear next action as team preferences.", page.locator(".transcript-composer"), 2200);
  const firstComposer = page.getByLabel(/Message to agent|给 Agent 的消息/);
  await expect(firstComposer).toBeEnabled({ timeout: 60_000 });
  await type(firstComposer, `Save this team writing preference for our future customer follow-ups: ${durablePolicy}`, { delay: 24 });
  await firstComposer.press("Enter");
  await say("The real model writes the rule into project Memory.", 2000);

  await runtimeCheckpoint("session one writes the durable customer-writing preferences into the bound store", async () => {
    await expect.poll(async () => hasWritingPreferenceFacts(
      await page.locator('article[data-role="assistant"]').last().innerText(),
    ), { timeout: 60_000 }).toBe(true);
    await expect.poll(async () => {
      const current = await requireJson(
        await page.request.get(`${BACKEND}/v1/sessions/${first.id}`, { headers: MANAGED_HEADERS }),
        "Memory writer Session readback",
      );
      return current.status;
    }, { timeout: 30_000 }).toBe("idle");
    // DT-MEMORY-WRITE: correct prose alone is not persistence. Require the
    // exact bound absolute path, both user facts and successful native receipt;
    // a workspace-relative lookalike must fail before any saved-memory claim.
    const events = await requireJson(await page.request.get(
      `${BACKEND}/v1/sessions/${first.id}/events`, { headers: MANAGED_HEADERS },
    ), "Memory native write receipt");
    const write = events.data.find(event => event.type === "agent.tool_use" && event.name === "write"
      && event.input?.file_path === MEMORY_POLICY_PATH && hasWritingPreferenceFacts(event.input?.content ?? ""));
    expect(write).toBeTruthy();
    expect(events.data.some(event => event.type === "agent.tool_result"
      && event.tool_use_id === write.id && event.is_error !== true)).toBe(true);
    // R1 aggregate idle + UI catches up -> narrate Archive; R2 stale visible
    // active state -> wait, never pair an idle claim with a Stop control.
    await expect(page.getByLabel("Execution status", { exact: true })).toContainText("Ready for your next message", { timeout: 30_000 });
    await expect(page.getByRole("button", { name: /Stop run|End pending run|Recover run/i })).toHaveCount(0);
  });

  await say("Archiving closes the Session. The policy remains available.", 2400);
  await click(page.locator(".session-more-actions > summary"));
  await click(page.getByRole("button", { name: /Archive|归档/, exact: false }));
  await click(page.getByRole("alertdialog").getByRole("button", { name: /^Archive$|^归档$/ }));
  await checkpoint("the terminal lifecycle writes Memory back to its authoritative store", async () => {
    await expect(page.locator(".ui-status-pill").filter({ hasText: /archived|已归档/ })).toBeVisible({ timeout: 30_000 });
    await expect.poll(async () => {
      const memories = await requireJson(await page.request.get(
        `${BACKEND}/v1/memory_stores/${store.id}/memories?view=full`,
        { headers: MEMORY_HEADERS },
      ), "Memory content readback");
      return hasWritingPreferenceFacts((memories.data ?? []).map((memory) => memory.content ?? "").join("\n"));
    }, { timeout: 60_000 }).toBe(true);
  });

  const second = await createManagedSession(page, { agent: AGENT, title: "Recall durable memory" }, MANAGED_HEADERS);
  await goto(`/w/default/sessions/${second.id}`);
  await say("The next request starts in a clean Session without the earlier conversation.", 2200);
  const secondComposer = page.getByLabel(/Message to agent|给 Agent 的消息/);
  await expect(secondComposer).toBeEnabled({ timeout: 60_000 });
  await type(secondComposer, "What writing preferences did we save for customer follow-ups? State them, then draft a two-sentence example.", { delay: 12 });
  await secondComposer.press("Enter");

  await runtimeCheckpoint("a fresh Agent session recalls the durable customer-writing preferences from Memory", async () => {
    const recalledAnswer = page.locator('article[data-role="assistant"]').last();
    await expect(recalledAnswer).toContainText(/British/i, { timeout: 45_000 });
    const recalledText = await recalledAnswer.innerText();
    // The model may lead with the controlled action or the approval boundary;
    // require all meaning-bearing facts without prescribing prose order.
    expect(recalledText).toMatch(/British/i);
    expect(recalledText).toMatch(/English/i);
    expect(recalledText).toMatch(/next action/i);
    await expect.poll(async () => {
      const current = await requireJson(
        await page.request.get(`${BACKEND}/v1/sessions/${second.id}`, { headers: MANAGED_HEADERS }),
        "Memory reader Session readback",
      );
      return current.status;
    }, { timeout: 30_000 }).toBe("idle");
  });
  const recalledAnswer = page.locator('article[data-role="assistant"]').last();
  await beat("The new Session states the same writing preferences without old chat history.", recalledAnswer, 3400);
  await click(page.getByRole("navigation", { name: /Session views|会话视图/ }).getByRole("link", { name: /Trace|Activity|追踪|活动/, exact: true }));
  await say("This new Session has its own activity history.", 2000);
  await click(page.getByRole("navigation", { name: /Session views|会话视图/ }).getByRole("link", { name: /Conversation|Chat|对话/, exact: true }));
  await checkpoint("the fresh Session ends on its own durable-policy answer", async () => {
    await expect(recalledAnswer).toContainText(/British[\s\S]*English/i);
    await expect(recalledAnswer).toContainText(/next action/i);
  });
  await clearCaption();
  await aha(story.aha, 4400);
  await wait(400);
  await clearCaption();
}
