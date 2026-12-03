// Connect one published Agent to Vercel AI SDK, AG-UI, and Managed Agents on
// one shared durable Session, then inspect the combined history in Console.
import { configureLiveModel } from "../support/models.mjs";
import { MANAGED_HEADERS } from "../support/betas.mjs";
import { BACKEND, createManagedSession, requireJson, requireOk } from "../support/control-plane.mjs";
import { COURSE_AGENT, CLAIM, preparePolicyAgent } from "../support/standalone-course.mjs";

export const story = {
  title: "把已发布 Agent 接入前端流式协议与后端 SDK",
  job: "Connect one published expense-review Agent through Vercel AI SDK, AG-UI, and Managed Agents on one shared Session",
  stakes: "Frontend streaming clients and backend SDK workers drift out of sync when each protocol keeps its own unlinked chat history.",
  handoff: "Product teams inspect every AI SDK, AG-UI, and backend request inside one durable Console Session before deciding any action.",
  promise: "Stream from Vercel AI SDK, continue through AG-UI on the same thread, and inspect both replies in Console.",
  effect: "A narrow session-bound token drives both Vercel AI SDK and AG-UI over one durable Managed Session with shared history.",
  aha: "前端流式协议与后端 SDK 共用同一个 Session，全过程随时可审。",
  next_step: "在协议集成页选择 Vercel AI SDK、AG-UI 或 Managed Agents，直接接入你的应用。",
  loyalty: "Teams keep one published Agent revision while connecting multiple frontend and backend protocols.",
  satisfaction: "Both protocol streams answer from the mounted policy and appear together in Console.",
  advocacy: "Real wire streams across AI SDK and AG-UI replace static integration slides.",
};

function streamedText(body) {
  return body
    .split("\n")
    .filter((line) => line.startsWith("data: "))
    .flatMap((line) => {
      try {
        const event = JSON.parse(line.slice(6));
        return [event.delta, event.content, event.text].filter((value) => typeof value === "string");
      } catch {
        return [];
      }
    })
    .join("");
}

let prepared;
export async function prepare({ page }) {
  await configureLiveModel(page);
  prepared = await preparePolicyAgent(page, COURSE_AGENT, { published: true });
}

export async function run({ page, goto, intro, say, beat, checkpoint, runtimeCheckpoint, aha, expect }) {
  const publicationVersion = prepared?.version;
  if (!publicationVersion) throw new Error("A published policy Agent revision is required");

  await goto(`/w/default/protocols?agent=${COURSE_AGENT}&version=${publicationVersion}&environment=env_local`);
  await intro(
    "把定义好的 Agent 同时接入前端流式界面与后端服务。",
    "用 AI SDK 发起流式提问，再用 AG-UI 续接同一会话并回看留痕。",
  );
  await say("教学政策与真实模型，实测 AI SDK、AG-UI 与同一 Session。", 4600);
  await beat("在协议页查看 Vercel AI SDK 接入入口与会话绑定方式。", page.getByText("Vercel AI SDK", { exact: true }), 4200);
  await beat("同一个已发布版本也原生支持 AG-UI 事件流接入前端。", page.getByText("AG-UI", { exact: true }), 4200);

  const threadId = `protocol-film-${Date.now()}`;
  const session = await createManagedSession(page, {
    agent: { id: COURSE_AGENT, type: "agent", version: publicationVersion },
    environment_id: "env_local",
    title: "Frontend and SDK shared protocol session",
  }, MANAGED_HEADERS);

  const accessResponse = await page.request.post(`${BACKEND}/v1/application-access-tokens`, {
    data: {
      protocols: ["ai-sdk", "ag-ui"],
      operations: ["thread.run", "thread.messages.read"],
      thread_bindings: [{ external_thread_id: threadId, managed_session_id: session.id }],
      expires_in_seconds: 300,
    },
  });
  const access = await requireJson(accessResponse, "Session-bound application access token issue");
  const applicationHeaders = { authorization: `Bearer ${access.access_token}` };

  await runtimeCheckpoint("Vercel AI SDK streams a policy-grounded reply on the bound Session", async () => {
    const ai = await page.request.post(`${BACKEND}/v1/ai-sdk/threads/${threadId}/runs`, {
      headers: applicationHeaders,
      data: {
        threadId,
        messages: [{ id: "u-ai-1", role: "user", parts: [{ type: "text", text: CLAIM }] }],
      },
    });
    await requireOk(ai, "Vercel AI SDK run");
    const aiText = streamedText(await ai.text());
    expect(aiText).toMatch(/180|30/);
  });

  await runtimeCheckpoint("AG-UI continues the exact same thread with lifecycle events", async () => {
    const ag = await page.request.post(`${BACKEND}/v1/ag-ui/agents/${COURSE_AGENT}`, {
      headers: applicationHeaders,
      data: {
        threadId,
        runId: `ag-run-${Date.now()}`,
        messages: [{
          id: "u-ag-2",
          role: "user",
          content: "Summarize the exact policy cap and overage in one short sentence without submitting payment.",
        }],
      },
    });
    await requireOk(ag, "AG-UI follow-up run");
    const agStream = await ag.text();
    expect(agStream).toContain("RUN_STARTED");
    expect(streamedText(agStream)).toMatch(/180|30/);
    expect(agStream).toContain("RUN_FINISHED");
  });

  await goto(`/w/default/sessions/${session.id}`);
  await expect(page.getByRole("heading", { name: "Frontend and SDK shared protocol session", exact: true })).toBeVisible();

  await checkpoint("AI SDK, AG-UI, and Managed Agents expose one shared committed Session history", async () => {
    const [aiHistory, agHistory, managedSession] = await Promise.all([
      page.request.get(`${BACKEND}/v1/ai-sdk/threads/${threadId}/messages`, { headers: applicationHeaders }),
      page.request.get(`${BACKEND}/v1/ag-ui/threads/${threadId}/messages`, { headers: applicationHeaders }),
      page.request.get(`${BACKEND}/v1/sessions/${session.id}`, { headers: MANAGED_HEADERS }),
    ]);
    await requireOk(aiHistory, "AI SDK shared history");
    await requireOk(agHistory, "AG-UI shared history");
    await requireOk(managedSession, "Managed Session identity");
    const aiJson = JSON.stringify(await aiHistory.json());
    const agJson = JSON.stringify(await agHistory.json());
    const sessionBody = await managedSession.json();
    expect(sessionBody.agent.version).toBe(publicationVersion);
    expect(aiJson).toContain("210");
    expect(agJson).toContain("policy cap");
    await expect(page.locator('[data-role="assistant"]').last()).toBeVisible();
  });

  await beat("浏览器里打开的就是 AI SDK 与 AG-UI 共同写入的同一条会话。", page.locator('[data-role="assistant"]').last(), 4600);
  await aha(story.aha, 4000);
}
