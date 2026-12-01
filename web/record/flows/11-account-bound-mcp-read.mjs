import { responseBody } from "../support/ui-locators.mjs";
// One filmed MCP task reuses the browser acceptance journey and its exact
// account/approval/Session receipts. The source service is a local controlled
// fixture; the selected Provider model and Awaken MCP socket call are live.
import { randomBytes } from "node:crypto";
import { startTemplateMcp } from "../../../e2e/fixtures/template_mcp_fixture.mjs";
import { createMcpAccountCredentials, runMcpAccountReadJourney } from "../../e2e/journeys/mcp-account.mjs";
import { LIVE_MODEL_ID, configureLiveModel } from "../support/models.mjs";
import { MANAGED_HEADERS } from "../support/betas.mjs";
import { BACKEND, requireJson } from "../support/control-plane.mjs";

const runId = randomBytes(4).toString("hex");
const marker = "REQ-104";
let prepared;

export const story = {
  next_step: "Connect a source account and review one approved lookup.",
  job: "Look up a customer's open request through the chosen MCP account",
  stakes: "A useful follow-up needs the customer's actual request and missing materials, read from the right account with permission.",
  handoff: "The answer explains what Maya owes next, with the request reference, selected account and approved source read retained.",
  promise: "Connect a sample customer service, choose its account and ask what needs following up.",
  effect: "One approved read returns the customer request; the real model names the missing logo and screenshots and their due date.",
  aha: "Know what to ask the customer for next, with its source attached.",
  loyalty: "The saved account choice survives reload without silently pinning it to every Agent.",
  satisfaction: "The useful customer answer appears after the human approval and actual MCP call.",
  advocacy: "A reviewer can follow the full Session and verify the selected account against the external call.",
};

export async function prepare({ page }) {
  await configureLiveModel(page);
  const tokens = { product: randomBytes(24).toString("hex"), personal: randomBytes(24).toString("hex") };
  let mcp;
  try {
    mcp = await startTemplateMcp({ tools: { accounts: ["read_source"] }, records: { accounts: [{
      id: marker, marker, customer: "Northstar", contact: "Maya", request: "Two-page onboarding guide",
      status: "Awaiting customer materials", next_action: "Ask Maya for the logo and screenshots by 28 October",
    }] } },
      { accounts: { [tokens.product]: "Product", [tokens.personal]: "Personal" } });
    const accounts = await createMcpAccountCredentials({
      request: page.request, apiPath: async (path) => `${BACKEND}${path}`,
      mcpUrl: mcp.servers[0].url, tokens, runId, headers: MANAGED_HEADERS,
      credentialLabel: "source",
    });
    prepared = { mcp, accounts };
  } catch (error) {
    await mcp?.close();
    throw error;
  }
}

export async function run({ page, goto, intro, say, clearCaption, checkpoint, runtimeCheckpoint, aha, expect, beat, wait, click, type }) {
  if (!prepared) throw new Error("MCP story preparation did not create its owned server and accounts");
  const { mcp, accounts } = prepared;
  try {
    await goto("/w/default/mcp");
    await intro(
      "Find what a customer needs to send us before work can continue.",
      "Connect a sample customer service, then approve one request lookup.",
    );
    await say("Controlled test data; the model and MCP socket call are live.", 3400);
    await say("Two saved test accounts are available: Product and Personal.", 3200);
    const result = await runMcpAccountReadJourney({
      page, request: page.request, apiPath: async (path) => `${BACKEND}${path}`,
      mcp, marker, model: LIVE_MODEL_ID, accounts, runId, headers: MANAGED_HEADERS,
      credentialLabel: "source", serverDisplayName: "Demo customer requests",
      serverIdPrefix: "controlled-source",
      click, type: (target, text) => type(target, text, { sequentialLimit: 240, delay: 24 }),
      task: "Read Maya's customer request once. Tell me its status and what to ask her for next. Include the request reference and chosen account. Do not change it.",
      expectedFacts: [/Maya/, /logo/i, /screenshots/i, /28\s+October|October\s+28/i, /REQ-104/],
      narrate: async (milestone, target) => {
        if (milestone === "server_saved") await beat("The source is registered once; its address is visible before any Agent uses it.", target, 3100);
        if (milestone === "account_selected") await beat("Choose Personal. The other account is not silently substituted.", target, 3400);
        if (milestone === "account_verified") await beat("Check the live connection with this account before starting work.", target, 3000);
        if (milestone === "default_retained") await beat("Reload: Personal stays selected; existing Agents stay unchanged.", target, 3300);
        if (milestone === "session_ready") await beat("A separate debug Session records this exact test and can be reopened.", target, 3000);
        if (milestone === "approval_waiting") await beat("Before the external read, the Agent stops for a human decision.", target, 3200);
        if (milestone === "result_ready") await beat("Maya needs to send the logo and screenshots by 28 October.", target, 4200);
      },
    });
    await goto(`/w/default/sessions/${result.sessionId}`);
    const customerAnswer = responseBody(page.locator('[data-role="assistant"]').last());
    await expect(customerAnswer).toContainText(/Maya/);
    await customerAnswer.scrollIntoViewIfNeeded();
    await expect(customerAnswer).toBeInViewport({ ratio: 0.99 });
    await beat("The answer keeps the request reference and the account it used.", customerAnswer, 4000);
    await runtimeCheckpoint("the chosen account and exact Session own one read-only MCP result", async () => {
      expect(result.actualCalls.filter((call) => call.connector === "accounts"
        && call.name === "read_source" && call.account === "Personal")).toHaveLength(1);
      expect(mcp.state.effects).toHaveLength(0);
      const session = await requireJson(await page.request.get(`${BACKEND}/v1/sessions/${result.sessionId}`,
        { headers: MANAGED_HEADERS }), "MCP story Session readback");
      expect(session.id).toBe(result.sessionId);
    });
    await clearCaption();
    await aha(story.aha, 4400);
    await wait(900);
    await clearCaption();
  } finally {
    await mcp.close();
  }
}
