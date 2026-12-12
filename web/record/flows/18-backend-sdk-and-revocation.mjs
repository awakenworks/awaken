import { openManagedSession, managedConsolePath, observe } from "../../../examples/application/support.mjs";
import { configureLiveModel } from "../support/models.mjs";
import { BACKEND, requireJson, requireOk } from "../support/control-plane.mjs";
import { COURSE_AGENT as DEFAULT_COURSE_AGENT, CLAIM, SDK_PRINCIPAL, preparePolicyAgent, mintCourseKey, officialSDK, waitForPolicyResult } from "../support/standalone-course.mjs";

export const story = {
  title: "05 · 接入自己的后端，用完可以撤销",
  job: "Call a published expense reviewer from the displayed SDK example and revoke its access",
  stakes: "A developer needs a working integration, the same inspectable Session and an effective revocation boundary.",
  handoff: "The backend-created Session stays inspectable while the revoked credential can no longer start work.",
  promise: "Run the Console's official SDK example, inspect its actual answer and revoke the test key.",
  effect: "A cookie-free SDK calls the exact published Agent version; UI revocation causes the same SDK credential to be refused.",
  aha: "一次后端调用，有完整结果；撤销后访问立即被拒绝。",
  next_step: "下一集：重启后回到同一个任务继续工作。",
  loyalty: "The generated example retains the selected Agent, version, environment and acknowledged Console link.",
  satisfaction: "The committed SDK reply cites the policy clause and USD30 overage.",
  advocacy: "The integration is demonstrated by real requests rather than a documentation-only screen.",
};
let prepared, preparedKey;
export async function prepare({ page }) {
  await configureLiveModel(page);
  prepared = await preparePolicyAgent(page, DEFAULT_COURSE_AGENT, { published: true });
  preparedKey = await mintCourseKey(page); // No page/video exists; secret stays in memory.
}
export async function run({ page, goto, intro, say, beat, type, click, checkpoint, runtimeCheckpoint, aha, expect,
  agentId = DEFAULT_COURSE_AGENT, publicationVersion = prepared?.version, serviceKey = preparedKey, includeRevocation = true, requireStreaming = true }) {
  const COURSE_AGENT = agentId;
  const key = serviceKey;
  if (!publicationVersion || !key?.token) throw new Error("A published revision and privately prepared service key are required");
  const ws = key.api_token?.workspace_id ?? "default";
  try {
  await goto(`/w/${encodeURIComponent(ws)}/protocols?agent=${COURSE_AGENT}&version=${publicationVersion}&environment=env_default`);
  await intro("把审核 Agent 接到自己的应用，并保留可追溯的结果。", "执行页面提供的 SDK 示例，再撤销测试凭据。");
  await say("使用教学政策，执行真实 SDK 请求与模型调用。", 4800);
  await say("起点：Agent 已发布；应用 Key 已在录制外安全创建并保管。", 4600);
  if (includeRevocation) {
    await goto(`/w/${encodeURIComponent(ws)}/access`);
    await beat("在应用访问页创建后端 Key；实际密钥只显示一次，须私密保管。", page.getByLabel("Service principal", { exact: true }), 4600);
    await beat("本片使用这个专用测试 Key，完成调用后会撤销。", page.getByRole("row").filter({ hasText: key.api_token.id }), 4100);
    await goto(`/w/${encodeURIComponent(ws)}/protocols?agent=${COURSE_AGENT}&version=${publicationVersion}&environment=env_default`);
  }
  const setup = page.locator("#protocol-managed details.protocol-key-setup");
  if (await setup.count() && !(await setup.evaluate((element) => element.open))) {
    await click(setup.locator("summary").first());
  }
  const example = page.locator("#protocol-managed section.protocol-example pre.code-block");
  await beat("供应商 Key 用于模型；应用 Key 只保存在你的后端。", example, 4500);
  const code = await example.innerText();
  const Anthropic = officialSDK();
  const output = [];
  // DT-CAMERA: create acknowledged -> open its exact Console URL -> send once.
  // Hold only the original SDK method while the camera navigates. Provider
  // text, request bytes, retries and durable identity remain unchanged.
  let releaseSend;
  const sendGate = new Promise(resolve => { releaseSend = resolve; });
  class FramedSDK extends Anthropic {
    constructor(options) {
      super(options);
      const send = this.beta.sessions.events.send.bind(this.beta.sessions.events);
      this.beta.sessions.events.send = async (...args) => { await sendGate; return send(...args); };
    }
  }
  const AsyncFunction = Object.getPrototypeOf(async () => {}).constructor;
  const invocation = new AsyncFunction(
    "Anthropic", "readCommand", "openManagedSession", "managedConsolePath", "observe", "process", "console",
    code.replace(/^import .*;\n/gm, ""),
  )(
    FramedSDK,
    () => ({ values: {}, positionals: [], timeoutMs: 300_000 }),
    openManagedSession,
    managedConsolePath,
    observe,
    { env: { AWAKEN_BASE_URL: BACKEND, AWAKEN_API_KEY: key.token, AWAKEN_AGENT_ID: COURSE_AGENT, AWAKEN_ENVIRONMENT_ID: "env_default", AWAKEN_TEST_TASK: CLAIM, AWAKEN_SESSION_TITLE: "Hotel expense policy check" } },
    { log: line => output.push(String(line)), error: line => output.push(String(line)) },
  );
  invocation.catch((error) => { output.push(`INVOCATION_ERROR: ${error?.message ?? error}`); });
  let consoleLine;
  await checkpoint("the displayed SDK example starts the pinned Agent from a trusted backend", async () => {
    await expect.poll(() => output.join("\n"), { timeout: 30_000 }).toMatch(/\/sessions\/sesn_/);
    consoleLine = output.find(line => /\/sessions\/sesn_/.test(line));
  });
  const sessionId = consoleLine.match(/\/sessions\/(sesn_[^\s]+)/)[1];
  await goto(`/w/${encodeURIComponent(ws)}/sessions/${sessionId}`);
  await expect(page.getByRole("heading", { name: "Hotel expense policy check", exact: true })).toBeVisible();
  await runtimeCheckpoint("the exact SDK Session reads policy and commits the USD30 finding", async () => {
    releaseSend(); await invocation;
    await waitForPolicyResult(page, sessionId, expect);
    const session = await requireJson(await page.request.get(`${BACKEND}/v1/sessions/${sessionId}`, { headers: { "anthropic-beta": "managed-agents-2026-04-01" } }), "SDK Session version");
    expect(session.agent.version).toBe(publicationVersion);
  }, { requireStreaming });
  await beat("浏览器里看到的就是后端创建的同一个任务和实际结论。", page.locator('[data-role="assistant"]').last(), 4800);
  if (!includeRevocation) return { sessionId, agentId, version: publicationVersion };
  await goto(`/w/${encodeURIComponent(ws)}/access`);
  const row = page.getByRole("row").filter({ hasText: SDK_PRINCIPAL }).filter({ hasText: key.api_token.id });
  await beat("测试结束，在应用访问页面撤销这个服务账户的 Key。", row, 4500);
  await click(row.getByRole("button", { name: "Revoke", exact: true }));
  await click(page.getByRole("alertdialog").getByRole("button", { name: "Revoke", exact: true }));
  await checkpoint("the revoked key is denied without the browser cookie", async () => {
    // DT-REVOKE: this credential previously created work; after UI revoke,
    // creating against the same valid published target must fail with an
    // authorization status. A privacy-preserving retrieve404 is insufficient.
    await expect(row.getByRole("button", { name: "Revoked", exact: true })).toBeDisabled();
    const client = new Anthropic({ apiKey: key.token, baseURL: BACKEND, maxRetries: 0 });
    let refusal;
    try {
      await client.beta.sessions.create({ agent: { id: COURSE_AGENT, type: "agent", version: publicationVersion }, environment_id: "env_default", betas: ["managed-agents-2026-04-01"] });
    } catch (error) { refusal = error.status; }
    expect([401, 403]).toContain(refusal);
  });
  key.token = "";
  await aha(story.aha, 3800);
  } finally {
    if (includeRevocation && key.token && key.api_token?.id) {
      await requireOk(await page.request.delete(`${BACKEND}/v1/config/iam/tokens/${encodeURIComponent(key.api_token.id)}`), "private tutorial key cleanup");
      key.token = "";
    }
  }
}
