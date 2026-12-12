// Schedule a useful feedback brief. The input is an explicitly fixed sample,
// not an automatically refreshed customer-system connection.
import { typedAgentTools } from "../../test-support/agent-tools.mjs";
import { closeAgentDrawers, openAgentConfiguration } from "../../e2e/agent-editor-journey.ts";
import { customerFeedbackCsv, weeklyFeedbackMatches } from "../support/customer-feedback.mjs";
import { LIVE_MODEL_ID, configureLiveModel } from "../support/models.mjs";
import { MANAGED_HEADERS } from "../support/betas.mjs";
import {
  BACKEND,
  putAgent,
  putAgentResources,
  requireJson,
  requireOk,
} from "../support/control-plane.mjs";

const AGENT_ID = "customer-feedback-agent";
const MODEL_ID = LIVE_MODEL_ID;
const ENVIRONMENT_ID = "env_default";
const DEPLOYMENT_NAME = "Weekly customer feedback";
const SNAPSHOT_PATH = "/mnt/files/customer-feedback.csv";
const TOOL_PATH = `/mnt/session/uploads${SNAPSHOT_PATH}`;
const RECORDING_FIXTURE_NAMES = new Set([
  DEPLOYMENT_NAME,
  "Recurring release decision",
  "Recurring release review",
]);

export const story = {
  next_step: "Attach your feedback sample and test the saved schedule.",
  job: "Schedule a weekly customer feedback brief",
  stakes: "Counting requests is not enough: the team needs to see which problem blocks customers and what to investigate first.",
  handoff: "A scheduled run keeps the supplied feedback snapshot, its counts, the top customer problem and a proposed next action together.",
  promise: "Read a customer feedback sample and prepare a short prioritised brief on a saved schedule.",
  effect: "Run once reads the bound CSV, reports all 18 mentions and prioritises the sign-in problem without changing customer records.",
  aha: "Eighteen mentions become one clear customer problem to investigate first.",
  loyalty: "Reuse the saved review; replace its input when fresh feedback is ready.",
  satisfaction: "The team receives a short brief with counts, customer impact and a useful next action.",
  advocacy: "Compare the brief with the supplied feedback rather than trusting an unexplained priority.",
};

export async function prepare({ page }) {
  await configureLiveModel(page);
  await putAgent(page, AGENT_ID, {
      id: AGENT_ID, name: "Customer feedback reviewer", model: { id: MODEL_ID },
      system: `First call read exactly once on ${TOOL_PATH}. Use only that CSV. Write under 100 words with headings Feedback, Top priority, Next action. Count total mentions and state the top issue's count and supplied customer impact. Rank a problem that blocks sign-in before a preference. Propose investigating it, never claim a fix or invent an owner. This bound sample is not refreshed automatically.`,
      // Snapshot decision rule: C1 the maintenance source is mounted read-only;
      // E1 exactly one typed Agent ToolSet enables the sole required `read` call.
      tools: typedAgentTools(["read"]), mcp_servers: [], skills: [],
      plugins: [], plugin_config: {}, context_policy: { kind: "keep_all" }, max_steps: 4,
  });
  await putAgentResources(page, AGENT_ID, []);
}

export async function run({ page, goto, intro, say, beat, clearCaption, checkpoint, runtimeCheckpoint, aha, expect, click, type, wait }) {
  await goto(`/w/default/agents/${AGENT_ID}`);
  await intro(
    "Prepare a weekly customer feedback brief with a clear priority.",
    "Attach feedback, save a schedule and inspect the brief.",
  );
  await say("Controlled test data; the CSV read and model result are live.", 3200);
  await openAgentConfiguration(page, "knowledge", undefined, click);
  await click(page.getByRole("button", { name: /attach a file/, exact: false }));
  const chooser = page.waitForEvent("filechooser");
  await click(page.getByRole("button", { name: "Upload…", exact: true }));
  const uploaded = page.waitForResponse(response => response.request().method() === "POST"
    && /^\/v1\/(?:workspaces\/[^/]+\/)?files$/.test(new URL(response.url()).pathname));
  await (await chooser).setFiles({ name: "customer-feedback.csv", mimeType: "text/csv", buffer: Buffer.from(customerFeedbackCsv) });
  const file = await requireJson(await uploaded, "visible feedback File upload");
  expect(file.filename).toBe("customer-feedback.csv");
  await expect(page.getByRole("button", { name: "customer-feedback.csv", exact: true })).toBeVisible();
  await expect(page.getByLabel("Mount path", { exact: true })).toHaveValue(SNAPSHOT_PATH);
  await page.getByLabel("Access", { exact: true }).selectOption("read_only");
  await beat("This feedback file is the sample used by every scheduled run.", page.getByRole("button", { name: "customer-feedback.csv", exact: true }), 4000);
  await closeAgentDrawers(page, undefined, click);
  await click(page.locator(".agent-editor-header").getByRole("button", { name: /^Publish$|^发布$/ }));
  const publication = page.waitForResponse(response => response.request().method() === "POST"
    && new URL(response.url()).pathname.endsWith(`/config/agents/${AGENT_ID}/publish`));
  await click(page.getByRole("dialog", { name: /Publish changes|发布改动/ }).getByRole("button", { name: /^Publish$|^发布$/ }));
  await checkpoint("the visible upload becomes the exact read-only default input", async () => {
    await requireJson(await publication, "feedback Agent publication");
    const resources = await requireJson(await page.request.get(`${BACKEND}/v1/config/agents/${AGENT_ID}/resources`), "feedback Agent inputs");
    expect(resources.inputs).toEqual([expect.objectContaining({ target: { kind: "file", id: file.id }, mount_path: SNAPSHOT_PATH, access: "read_only" })]);
  });
  const existing = await page.request.get(`${BACKEND}/v1/deployments`, { headers: MANAGED_HEADERS });
  await requireOk(existing, "Deployment fixture inventory");
  for (const deployment of (await existing.json()).data ?? []) {
    if (RECORDING_FIXTURE_NAMES.has(deployment.name)) {
      const archived = await page.request.post(
        `${BACKEND}/v1/deployments/${deployment.id}/archive`,
        { headers: MANAGED_HEADERS },
      );
      await requireOk(archived, `archive earlier recording Deployment ${deployment.id}`);
    }
  }
  await goto("/w/default/deployments");
  await say("One feedback sample is attached. Fresh data needs a new input.", 3000);
  await click(page.getByRole("button", { name: /New deployment|新建部署/ }));
  const modal = page.getByRole("dialog", { name: /New deployment|新建部署/ });
  await type(modal.getByPlaceholder("nightly-report"), DEPLOYMENT_NAME);
  await modal.getByLabel("Agent", { exact: true }).selectOption(AGENT_ID);
  await modal.getByLabel(/^Environment$|^运行环境$/, { exact: true }).selectOption(ENVIRONMENT_ID);
  await type(modal.getByPlaceholder("0 20 * * 5"), "0 9 * * 1");
  await type(modal.getByPlaceholder("UTC"), "Asia/Shanghai");
  await say("The brief will show the biggest problem and what to investigate.", 3000);
  await type(modal.locator("textarea"), "Read the attached customer-feedback.csv. Count the mentions, identify the top customer problem and propose a next action. Do not change records.", { sequentialLimit: 240, delay: 24 });
  await click(modal.getByRole("button", { name: /Create|创建/, exact: true }));

  const row = page.locator("tr").filter({ hasText: DEPLOYMENT_NAME });
  await checkpoint("the standing operation persists its schedule and environment", async () => {
    await expect(row).toContainText("0 9 * * 1");
    const response = await page.request.get(`${BACKEND}/v1/deployments`, { headers: MANAGED_HEADERS });
    await requireOk(response, "Deployment readback");
    const body = await response.json();
    expect(body.data).toEqual(expect.arrayContaining([
      expect.objectContaining({ name: DEPLOYMENT_NAME, environment_id: ENVIRONMENT_ID }),
    ]));
  });

  await say("Run once uses the Agent, Environment, task, and saved schedule.", 3200);
  const responsePromise = page.waitForResponse((response) => response.request().method() === "POST" && /\/deployments\/[^/]+\/run$/.test(new URL(response.url()).pathname));
  await click(row.getByRole("button", { name: /Run once|立即运行/, exact: true }));
  const runResponse = await responsePromise;
  expect(runResponse.ok()).toBeTruthy();
  const deploymentRun = await runResponse.json();
  const runRow = page.locator("tr").filter({ hasText: deploymentRun.id });
  await say("The trigger creates an inspectable Session with its snapshot and result.", 3000);
  await runtimeCheckpoint("the trigger creates a real Session with the Agent's output", async () => {
    await expect(page.getByText(/Deployment run created\.|部署运行已创建。/)).toBeVisible();
    await expect(runRow).toHaveCount(1);
    await expect(runRow.getByRole("link", { name: /Open Session|打开 Session/ })).toHaveAttribute(
      "href",
      `/w/default/sessions/${deploymentRun.session_id}`,
    );
    expect(deploymentRun.session_id).toMatch(/^sesn_/);
    const response = await page.request.get(`${BACKEND}/v1/deployment_runs?deployment_id=${deploymentRun.deployment_id}`, { headers: MANAGED_HEADERS });
    await requireOk(response, "Deployment Run readback");
    const body = await response.json();
    expect(body.data).toEqual(expect.arrayContaining([
      expect.objectContaining({ id: deploymentRun.id, session_id: deploymentRun.session_id, error: null }),
    ]));
    const session = await page.request.get(`${BACKEND}/v1/sessions/${deploymentRun.session_id}`, { headers: MANAGED_HEADERS });
    await requireOk(session, "Deployment Session readback");
    const sessionBody = await session.json();
    expect(sessionBody.deployment_id).toBe(deploymentRun.deployment_id);
    expect(sessionBody.title).toBe(DEPLOYMENT_NAME);
    await expect.poll(async () => {
      const events = await page.request.get(`${BACKEND}/v1/sessions/${deploymentRun.session_id}/events`, { headers: MANAGED_HEADERS });
      await requireOk(events, "Deployment Session events readback");
      const eventBody = await events.json();
      const terminalError = eventBody.data.find((event) => event.type === "session.error");
      if (terminalError) throw new Error(`Deployment Session failed: ${JSON.stringify(terminalError)}`);
      const sourceRead = eventBody.data.some(event => event.type === "agent.tool_use"
        && event.name === "read" && event.input?.file_path === TOOL_PATH);
      return sourceRead && eventBody.data.some(event => event.type === "agent.message"
        && weeklyFeedbackMatches((event.content ?? []).map(part => part.text ?? "").join("\n")));
    }, { timeout: 300_000 }).toBe(true);
  });
  await click(runRow.getByRole("link", { name: /Open Session|打开 Session/ }));
  await expect(page.getByRole("heading", { name: DEPLOYMENT_NAME, exact: true })).toBeVisible();
  await expect(page.getByText(/Read the attached customer-feedback.csv/i)).toBeVisible({ timeout: 15_000 });
  const brief = page.locator('[data-role="assistant"]').last();
  await expect(brief).toContainText(/Feedback/i, { timeout: 15_000 });
  expect(weeklyFeedbackMatches(await brief.innerText())).toBe(true);
  await expect(brief).toContainText(/Next action/i);
  // The article includes margins and earlier message chrome. Frame the actual
  // semantic paragraphs, not that oversized box; each claimed fact must fit.
  const counts = brief.locator("p,li").filter({ hasText: /18/ }).first();
  await counts.scrollIntoViewIfNeeded();
  await expect(counts).toBeInViewport({ ratio: 0.99 });
  await beat("The brief counts 18 mentions across the three customer requests.", counts, 3600);
  const action = brief.locator("p,li").filter({ hasText: /investigat|diagnos|reproduc|inspect/i }).last();
  await action.scrollIntoViewIfNeeded();
  await expect(action).toBeInViewport({ ratio: 0.99 });
  await beat("Investigate the sign-in problem before lower-impact requests.", action, 4000);
  await clearCaption();
  await aha(story.aha);
  await wait(900);
  await clearCaption();
}
