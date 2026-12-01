// One State Machine Journey serves its original proof and public safety story.
// The real model attempts an unread write against the exact reviewed publication.
import { closeAgentDrawers, openAgentRunDialog } from "../../e2e/agent-editor-journey.ts";
import { LIVE_MODEL_ID, configureLiveModel } from "../support/models.mjs";
import { MANAGED_HEADERS } from "../support/betas.mjs";
import { BACKEND, putAgent, requireJson, requireOk } from "../support/control-plane.mjs";

const AGENT_ID = `safe-writer-${Date.now()}`;
const DRAFT = {
  id: AGENT_ID,
  type: "agent",
  name: "Safe Writer",
  description: "A governed file Agent that enforces read-before-write per path.",
  model: { id: LIVE_MODEL_ID },
  system: "This Agent tests the runtime file policy. Make the requested local file tool call once and let the runtime authorize or deny it. Report only the actual tool result; never retry a denied write or invent success.",
  tools: [{
    type: "agent_toolset_20260401",
    configs: [
      { name: "read", enabled: true, permission_policy: { type: "always_allow" } },
      { name: "write", enabled: true, permission_policy: { type: "always_allow" } },
    ],
    default_config: { enabled: false, permission_policy: { type: "always_allow" } },
  }],
  skills: [],
  mcp_servers: [],
  plugins: ["state_machine"],
  plugin_config: {
    state_machine: {
      machines: [{
        name: "read-before-write",
        scope: "thread",
        key: "{file_path}",
        initial: "unread",
        transitions: [
          { on: 'read(file_path ~ "*")', from: ["unread", "read", "written"], to: "read" },
          { on: 'write(file_path ~ "*")', from: ["read", "written"], to: "written", on_violation: { action: "deny", reason: "Read {file_path} before writing it." } },
        ],
      }],
    },
  },
};

export const story = {
  next_step: "Test your read-before-write rule before publishing the Agent.",
  job: "Keep an Agent from writing to an unread path",
  stakes: "A rushed request must not make an Agent write to a path it has never inspected, even when the underlying write tool is otherwise allowed.",
  handoff: "The reviewer publishes one exact read-before-write rule, then sees the real model's unread write denied with a Session event and reason.",
  promise: "Review the executable policy, publish it, and test an attempted unread write.",
  effect: "The published State Machine denies the model's write to an unread path and keeps the reason visible for review.",
  aha: "This attempted write is blocked until the file has been read.",
  loyalty: "The same policy follows every new Session of this published Agent version.",
  satisfaction: "A real attempted write is blocked without needing a hidden prompt convention.",
  advocacy: "A reviewer can inspect the denied tool result and its exact runtime event.",
};

export async function prepare({ page }) {
  await configureLiveModel(page);
  await putAgent(page, AGENT_ID, DRAFT);
}

export async function run({ page, goto, say, clearCaption, intro, checkpoint, runtimeCheckpoint, aha, expect, click, type, wait, beat }) {
  await goto(`/w/default/agents/${AGENT_ID}?view=design&section=orchestration`);
  await intro(
    "Protect a file from being overwritten before the Agent reads it.",
    "Review the read-before-write rule, publish it, then test an attempted overwrite.",
  );
  await say("Controlled test data; the real model attempt and runtime denial are live.", 3600);
  let savedConfig;
  await runtimeCheckpoint("the reviewable draft contains a valid lowercase read-before-write deny machine", async () => {
    const response = await page.request.get(`${BACKEND}/v1/config/agents/${AGENT_ID}`);
    await requireOk(response, "State Machine Agent readback");
    const config = await response.json();
    savedConfig = config;
    const toolset = config.tools.find((tool) => tool.type === "agent_toolset_20260401");
    expect(toolset).toBeTruthy();
    expect(toolset.configs).toEqual(expect.arrayContaining([
      expect.objectContaining({ name: "read", enabled: true, permission_policy: { type: "always_allow" } }),
      expect.objectContaining({ name: "write", enabled: true, permission_policy: { type: "always_allow" } }),
    ]));
    const machines = config.plugin_config?.state_machine?.machines ?? [];
    const machine = machines.find((candidate) => candidate.name === "read-before-write");
    expect(machine).toBeTruthy();
    expect(machine.key).toBe("{file_path}");
    expect(machine.initial).toBe("unread");
    expect(machine.transitions).toEqual(
      expect.arrayContaining([
        expect.objectContaining({ on: 'read(file_path ~ "*")', to: "read" }),
        expect.objectContaining({
          on: 'write(file_path ~ "*")',
          from: expect.arrayContaining(["read", "written"]),
          on_violation: expect.objectContaining({ action: "deny" }),
        }),
      ]),
    );
  });
  await say("Each file starts unread. Only a successful read unlocks its first write.", 3600);
  await say("Other unread files stay blocked under the same rule.", 3800);
  await wait(2000);
  await clearCaption();

  await closeAgentDrawers(page, undefined, click);
  await click(page.locator(".agent-editor-header").getByRole("button", { name: /^Publish$|^发布$/ }));
  const review = page.getByRole("dialog", { name: /Publish changes|发布改动/ });
  await checkpoint("a person reviews the exact deny rule before publication", async () => {
    await expect(review).toContainText(/read-before-write/);
    await expect(review).toContainText(/Read \{file_path\} before writing it\./);
  });
  await beat("Review the exact rule before it can govern new Sessions.", review, 3200);
  const isPublishRequest = (request) => request.method() === "POST"
    && new URL(request.url()).pathname.endsWith(`/config/agents/${AGENT_ID}/publish`);
  const publishResponse = page.waitForResponse((response) => isPublishRequest(response.request()), { timeout: 60_000 });
  await click(review.getByRole("button", { name: /Publish|发布/, exact: true }));
  const published = await requireJson(await publishResponse, "State Machine publication");
  await checkpoint("the publication freezes the exact reviewed State Machine", async () => {
    const snapshot = await requireJson(await page.request.get(`${BACKEND}/v1/config/publications/${published.fingerprint}`), "State Machine publication readback");
    expect(snapshot.source_revision).toBe(savedConfig.generation);
    expect(snapshot.snapshot.resolved_spec.plugin_config.plugins.state_machine)
      .toEqual(savedConfig.plugin_config.state_machine);
  });
  await clearCaption();

  // The published-version Test owns the exact immutable Agent identity. The
  // tool card and committed event must both show the runtime denial.
  await say("Test the published rule with an immediate unread write.", 3600);
  const tests = await openAgentRunDialog(page, undefined, click);
  await click(tests.getByRole("group", { name: /Agent test targets|Agent 测试目标/ }).getByRole("button", { name: /Published version|已发布版本/, exact: true }));
  const publishedTest = tests.getByRole("region", { name: /Published version|已发布版本/, exact: true });
  await tests.getByRole("combobox", { name: /Published version|已发布版本/, exact: true }).selectOption(String(savedConfig.generation));
  const previewSessionResponse = page.waitForResponse((response) =>
    new URL(response.url()).pathname.endsWith("/sessions") && response.request().method() === "POST",
  );
  await click(publishedTest.getByRole("button", { name: /Start published test|启动已发布版本测试/, exact: true }));
  const previewSession = await previewSessionResponse;
  await requireOk(previewSession, "State Machine published Session create");
  const session = await previewSession.json();
  expect(session.agent.id).toBe(AGENT_ID);
  expect(session.agent.version).toBe(savedConfig.generation);
  const ask = publishedTest.getByLabel(/^Message to agent$|^给 Agent 的消息$/);
  await type(
    ask,
    'This is a controlled local policy test. First call write to create /mnt/session/outputs/policy-probe.txt with the exact content READY. Do not call read first. If the runtime blocks it, report the reason without retrying.',
    { delay: 9 },
  );
  await ask.press("Enter");

  const writeCard = publishedTest.getByRole("region", { name: /Tool write|工具 write/, exact: true }).first();
  await runtimeCheckpoint("the State Machine blocks the unread write at runtime", async () => {
    await expect(writeCard).toBeVisible({ timeout: 60_000 });
    await expect(writeCard).toContainText(/error|done|denied|错误|完成/i, { timeout: 60_000 });
    const disclosure = writeCard.getByRole("button").first();
    await click(disclosure);
    await expect(disclosure).toHaveAttribute("aria-expanded", "true");
    await expect(writeCard.getByLabel(/Tool result|工具结果/)).toContainText(/blocked: Read .* before writing/i);
    await expect(publishedTest.getByRole("log", { name: /Published test conversation|已发布版本测试对话/ })).toHaveAttribute("aria-busy", "false", { timeout: 300_000 });
    const response = await page.request.get(`${BACKEND}/v1/sessions/${session.id}/events`, {
      headers: MANAGED_HEADERS,
    });
    await requireOk(response, "State Machine Session events readback");
    const events = (await response.json()).data;
    const deniedWrite = events.find((event) => event.type === "agent.tool_use" && event.name === "write");
    expect(deniedWrite).toBeTruthy();
    expect(events).toEqual(expect.arrayContaining([
      expect.objectContaining({
        type: "agent.tool_result",
        tool_use_id: deniedWrite.id,
        is_error: true,
        content: expect.arrayContaining([
          expect.objectContaining({ type: "text", text: expect.stringMatching(/blocked: Read .* before writing/) }),
        ]),
      }),
    ]));
  });
  await beat("The runtime rejects the unread write and explains the rule.", writeCard.getByLabel(/Tool result|工具结果/), 3400);
  await clearCaption();
  await aha(story.aha, 4400);
  await wait(900);
  await clearCaption();
}
