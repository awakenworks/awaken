import { responseBody } from "../support/ui-locators.mjs";
// Connect a trusted backend with the official Anthropic SDK, send one useful
// developer handoff, and inspect the exact same durable Session in Console.

import { createRequire } from "node:module";
import { resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { LIVE_MODEL_ID, configureLiveModel } from "../support/models.mjs";
import { customerCall, customerEmailProcedure, customerEmailTextMatches } from "../support/customer-follow-up.mjs";
import { MANAGED_HEADERS } from "../support/betas.mjs";
import { BACKEND, publishAgent, putAgent, requireOk } from "../support/control-plane.mjs";

const requireFromE2e = createRequire(resolve(import.meta.dirname, "../../../e2e/package.json"));
const Anthropic = requireFromE2e("@anthropic-ai/sdk").default;

const AGENT_ID = "sdk-integration-handoff";
const SESSION_TITLE = "Customer follow-up from the SDK";
const TASK = "Draft a customer follow-up email from these confirmed notes. " + customerCall.confirmedBrief;

export const story = {
  next_step: "Submit a customer email task from your backend, then inspect its draft.",
  job: "Inspect a customer follow-up started by a backend",
  stakes: "An integration is incomplete if SDK work is split across histories that developers cannot hand off or inspect together.",
  handoff: "The official Anthropic SDK creates and runs one Session; Console opens that same identity, request, and committed result.",
  promise: "Inspect a task already submitted through the official Anthropic SDK, including its original request, result and durable Session.",
  effect: "The backend provides confirmed customer notes; the Agent drafts an unsent email in the same addressable Session.",
  aha: "One SDK request produces a customer email draft in the same Session.",
  loyalty: "Existing backend code can keep its SDK while Awaken adds one durable operational record.",
  satisfaction: "The integration returns a committed result and the HTTP receipt that accepted it.",
  advocacy: "A developer can show the exact request and result without reconstructing them from logs.",
};

let prepared;

async function listEvents(client, sessionId) {
  const events = [];
  for await (const event of client.beta.sessions.events.list(sessionId)) events.push(event);
  return events;
}

export async function prepare({ page }) {
  await configureLiveModel(page);
  await putAgent(page, AGENT_ID, {
    id: AGENT_ID,
    name: "Customer follow-up assistant",
    description: "Drafts a customer email from a trusted backend request.",
    model: { id: LIVE_MODEL_ID },
    system: customerEmailProcedure,
    tools: [],
    tool_overrides: [],
    mcp_servers: [],
    skills: [],
    max_steps: 4,
    plugins: ["compact"],
    plugin_config: { compact: {} },
    context_policy: { kind: "keep_last", keep_last: 12 },
  });
  await publishAgent(page, AGENT_ID);

  // In no-login all-in-one, the local placeholder is intentionally accepted.
  // Self-managed recordings supply a real Workspace service key via the named
  // environment variable; neither path exposes credential material on screen.
  const client = new Anthropic({
    apiKey: process.env.AWAKEN_RECORD_SERVICE_API_KEY ?? "local-no-login", // awaken-allow(secret):
    baseURL: BACKEND,
    maxRetries: 0,
  });
  const session = await client.beta.sessions.create({
    agent: AGENT_ID,
    environment_id: "env_default",
    title: SESSION_TITLE,
    metadata: { source: "official-anthropic-sdk", request_marker: "SDK-HANDOFF-27" },
  });
  const receipt = await client.beta.sessions.events.send(session.id, {
    events: [{ type: "user.message", content: [{ type: "text", text: TASK }] }],
  });
  const acceptedEventId = receipt.data[0]?.id;
  if (typeof acceptedEventId !== "string") {
    throw new Error(`official SDK did not return an accepted Event id: ${JSON.stringify(receipt)}`);
  }

  const deadline = Date.now() + 420_000;
  while (Date.now() < deadline) {
    const events = await listEvents(client, session.id);
    const failure = events.find((event) => event.type === "session.error");
    if (failure) throw new Error(`official SDK Session failed: ${JSON.stringify(failure)}`);
    const answer = events.find((event) => event.type === "agent.message"
      && (event.content ?? []).some((content) => {
        const text = content.text ?? "";
        return customerEmailTextMatches(text);
      }));
    const current = await page.request.get(`${BACKEND}/v1/sessions/${session.id}`, { headers: MANAGED_HEADERS });
    await requireOk(current, "official SDK terminal Session readback");
    const idle = (await current.json()).status === "idle";
    if (answer && idle) {
      prepared = { session, acceptedEventId, events };
      return;
    }
    if (idle && events.some(event => event.type === "agent.message")) {
      throw new Error(`The completed SDK email does not meet the requested customer facts. Inspect the retained Session ${session.id}; no request is replayed.`);
    }
    await delay(1_000);
  }
  throw new Error("official SDK integration handoff did not complete within 420000ms");
}

export async function run({ page, goto, intro, beat, say, clearCaption, checkpoint, aha, expect, click, wait }) {
  if (!prepared) await prepare({ page });
  const { session, acceptedEventId } = prepared;

  await goto("/w/default/protocols");
  await intro(
    "Inspect a customer email task your backend sent through the SDK.",
    "Open the original request, its result, and the same Session history.",
  );
  await say("An official SDK request has already created this Session.", 3000);
  await say("Controlled test data. The SDK request and model run are real.", 4000);

  const managedCard = page.getByRole("region", { name: "Managed Agents", exact: true });
  await beat(
    "Managed Agents is for trusted backends that need durable work.",
    managedCard.getByText(/A trusted backend must start durable Agent work/),
    2600,
  );
  const managedHelp = managedCard.locator("details.protocol-key-setup");
  if (!(await managedHelp.evaluate((element) => element.open))) {
    await click(managedHelp.locator("summary").first());
  }
  const sdkExample = managedCard.locator("section.protocol-example pre.code-block");
  await checkpoint("the Console documents the official SDK and its service-key boundary", async () => {
    await expect(sdkExample).toContainText('@anthropic-ai/sdk');
    await expect(sdkExample).toContainText(/openManagedSession|beta\.sessions\.create/);
    await expect(sdkExample).toContainText("beta.sessions.events.send");
    const accessLink = managedCard.getByRole("link", { name: /Create or manage service API keys/ });
    if (await accessLink.isVisible().catch(() => false)) {
      await expect(accessLink).toBeVisible();
    } else {
      await expect(managedCard).toContainText("No key required in local no-login mode");
    }
    await expect(managedCard.getByRole("link", { name: /Read Managed Agents documentation/ })).toHaveAttribute(
      "href",
      "https://awakenworks.com/docs/agents/protocols/managed-agents/",
    );
  });
  await beat("Service keys belong in the backend; this local sample needs none.", sdkExample, 3400);

  await goto(`/w/default/sessions/${session.id}`);
  const technicalId = page.locator("span.technical-id").filter({ hasText: session.id });
  await checkpoint("the API-created Session keeps the exact official-SDK identity and request", async () => {
    await expect(page.getByText(SESSION_TITLE, { exact: true })).toBeVisible({ timeout: 15_000 });
    await expect(technicalId.getByText(session.id, { exact: true })).toBeVisible({ timeout: 15_000 });
    const read = await page.request.get(`${BACKEND}/v1/sessions/${session.id}`, { headers: MANAGED_HEADERS });
    await requireOk(read, "official SDK Session Console readback");
    const body = await read.json();
    expect(body.agent.id).toBe(AGENT_ID);
    expect(body.metadata).toMatchObject({ source: "official-anthropic-sdk", request_marker: "SDK-HANDOFF-27" });
    const events = await page.request.get(`${BACKEND}/v1/sessions/${session.id}/events`, { headers: MANAGED_HEADERS });
    await requireOk(events, "official SDK Event Console readback");
    expect((await events.json()).data.some((event) => event.id === acceptedEventId && event.type === "user.message")).toBeTruthy();
  });
  await beat("The Console opens the exact Session created by the SDK.", technicalId, 2800);

  const answer = responseBody(page.locator('[data-role="assistant"]').last());
  await checkpoint("the backend request ends in the requested customer email draft", async () => {
    await expect(answer).toBeVisible({ timeout: 15_000 });
    expect(customerEmailTextMatches(await answer.innerText())).toBe(true);
    await answer.scrollIntoViewIfNeeded();
    await expect(answer).toBeInViewport({ ratio: 0.99 });
  });
  await beat("Review the email: confirmed dates, requested assets, and no send.", answer, 3400);
  await say("Share this Session instead of reconstructing work from application logs.", 3000);

  await clearCaption();
  await aha(story.aha, 5000);
  await wait(800);
  await clearCaption();
}
