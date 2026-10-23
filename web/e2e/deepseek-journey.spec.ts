import { expect, test } from "@playwright/test";
import { executeManagedSource } from "../test-support/managed-sdk-example.mjs";
import { loadQualifiedClients } from "../../packages/managed-sdk-oracle/src/conformance/clients.mjs";
import { MANAGED_HEADERS } from "./betas";

// Live, opt-in operator journey. The Key belongs only to the test and enters
// the same write-only UI as a human's key. The production harness removes all
// ambient provider keys. No private form, trace, screenshot or video is saved.
test.use({ trace: "off", screenshot: "off", video: "off" });
test.skip(process.env.AWAKEN_UIUX_LIVE !== "1" || !process.env.DEEPSEEK_API_KEY, "needs DEEPSEEK_API_KEY for the private live journey");
test("BYOK UI discovery, exact model check and the displayed Managed SDK example return real replies", async ({ page, request }, testInfo) => {
  test.setTimeout(240_000);
  if (process.env.PLAYWRIGHT_NO_COPY_PROMPT !== "1") throw new Error("Live private-form testing requires the protected evidence configuration");
  // DT-LIVE: valid provider access -> discovered ready source -> exact immutable
  // publication -> durable reply -> original developer example -> second real
  // reply. Any missing source, wrong version, model error or empty reply fails;
  // availability and HTTP startup alone never count as model acceptance.
  await page.goto("/w/default/models");
  await page.getByRole("button", { name: "Add model access", exact: true }).first().click();
  const form = page.getByRole("dialog", { name: "Configure model access", exact: true });
  await form.getByRole("combobox", { name: "Provider", exact: true }).selectOption("deepseek");
  const newKey = form.getByRole("button", { name: "New API key", exact: true });
  if (await newKey.count()) await newKey.click();
  // Never retain Playwright's fill call log (which can include its argument)
  // when a private-field operation fails. Only a fixed failure message escapes.
  try { await form.getByLabel("API key (write-only)", { exact: true }).fill(process.env.DEEPSEEK_API_KEY!); }
  catch { throw new Error("Private provider-key field could not be filled"); }
  await form.getByRole("button", { name: "Verify & import models", exact: true }).click();
  await expect(form.getByRole("button", { name: "View models", exact: true })).toBeVisible({ timeout: 90_000 });
  await form.getByRole("button", { name: "View models", exact: true }).click();
  const optionsResponse = await request.get("/v1/config/executable-models");
  expect(optionsResponse.ok()).toBe(true);
  const options = await optionsResponse.json();
  const available = options.filter((option: { provider_id: string; readiness: string; backend_ref: string }) => option.provider_id === "deepseek" && option.readiness === "ready" && option.backend_ref === "genai");
  // Read the current server-discovered inventory; an explicit model may be
  // provided for a particular acceptance run. Otherwise select by sorted name,
  // only for this test fixture, never as an application routing fallback.
  const model = process.env.AWAKEN_DEEPSEEK_TEST_MODEL || available.map((option: { model_id: string }) => option.model_id).sort()[0];
  expect(Boolean(model)).toBe(true);
  await page.getByRole("button", { name: model, exact: true }).click();
  await page.getByRole("dialog", { name: model, exact: true }).getByRole("button", { name: "Test", exact: true }).click();
  const modelTest = page.getByRole("dialog", { name: `Test model · ${model}`, exact: true });
  await expect(modelTest.locator('[data-role="assistant"]').getByText("MODEL READY", { exact: true })).toBeVisible({ timeout: 90_000 });
  const sessionHref = await modelTest.getByRole("link", { name: "Open Session", exact: true }).getAttribute("href");
  expect(Boolean(sessionHref)).toBe(true);
  const id = sessionHref!.split("/").pop()!;
  const session = await (await request.get(`/v1/sessions/${id}`, { headers: MANAGED_HEADERS })).json();
  expect(Number.isSafeInteger(session.agent.version) && session.agent.version > 0).toBe(true);
  const toolset = session.agent.tools.find((tool: { type: string }) => tool.type === "agent_toolset_20260401");
  expect(toolset?.default_config?.enabled).toBe(false);
  expect((toolset?.configs ?? []).some((tool: { enabled?: boolean }) => tool.enabled === true)).toBe(false);
  const integration = await modelTest.getByRole("link", { name: "Developer integrations", exact: true }).getAttribute("href");
  expect(integration).toContain(`version=${session.agent.version}`);
  // D1 private live mode off -> this file still collects, then uses its
  // original skip. Node must not evaluate Vite-only production ?raw imports.
  // D2 explicit live -> inspect the ACTUAL displayed module in a separate page
  // (keep modelTest for rotation), then use the same canonical imports and
  // qualified client seam as Console. No inline template/second evaluator.
  const qualified = (await loadQualifiedClients()).find(client => client.role === "current_oracle");
  if (!qualified) throw new Error("Current qualified SDK is required");
  const Anthropic = qualified.Client;
  const guide = await page.context().newPage();
  let sdkId: string | undefined;
  try {
    await guide.goto(new URL(integration!, page.url()).href);
    const example = guide.locator("#protocol-managed").getByRole("region", { name: "Runnable first-call example", exact: true });
    await expect(example).toContainText(`agent: ${JSON.stringify({ id: session.agent.id, type: "agent", version: session.agent.version })}`);
    await expect(example).toContainText(`environmentId: ${JSON.stringify(session.environment_id)}`);
    const code = await example.textContent();
    if (!code) throw new Error("Actual rendered Managed module is required");
    const executed = await executeManagedSource(code, {
      Client: Anthropic, env: { AWAKEN_BASE_URL: testInfo.project.use.baseURL },
    });
    expect(executed.errors).toEqual([]);
    expect(executed.exitCode).toBeUndefined();
    expect(executed.outputs.flat()).toEqual(expect.arrayContaining([expect.stringMatching(/^receipt=.+/), "status=end_turn"]));
    sdkId = executed.outputs.flat().find((line: unknown) => typeof line === "string" && line.startsWith("session="))?.slice("session=".length);
    expect(Boolean(sdkId)).toBe(true);
  } finally { await guide.close(); }
  let reply = "";
  await expect.poll(async () => {
    const events = await (await request.get(`/v1/sessions/${sdkId}/events`, { headers: MANAGED_HEADERS })).json();
    const rows = events.data ?? [];
    if (rows.some((row: { type: string }) => row.type === "session.error")) throw new Error("Real model execution failed; inspect the platform Session");
    reply = rows.filter((row: { type: string }) => row.type === "agent.message").flatMap((row: { content?: { text?: string }[] }) => (row.content ?? []).map(part => part.text ?? "")).join("\n");
    return Boolean(reply.trim()) && rows.some((row: { type: string }) => row.type === "session.status_idle");
  }, { timeout: 90_000, intervals: [1000, 2000] }).toBe(true);
  const sdkSession = await (await request.get(`/v1/sessions/${sdkId}`, { headers: MANAGED_HEADERS })).json();
  expect(sdkSession.agent.version).toBe(session.agent.version);
  // DT-LIFECYCLE: a real scalar-key rotation advances exactly one CAS revision;
  // archiving this fixture's sources makes a fresh model execution fail closed.
  // Old successful Sessions remain historical evidence, never a revocation test.
  await modelTest.getByRole("button", { name: "Close", exact: true }).click();
  await page.getByText("Advanced", { exact: true }).click();
  const sourceResponse = await request.get("/v1/config/credentials");
  const sources = (await sourceResponse.json()).filter((source: {provider_id?: string; status: string}) => source.provider_id === "deepseek" && source.status === "active");
  expect(sources.length).toBeGreaterThan(0);
  const source = sources[0];
  const sourceRow = page.getByRole("row").filter({ has: page.getByText(source.id, { exact: true }) });
  await sourceRow.getByRole("button", { name: "Update key", exact: true }).click();
  const rotation = page.getByRole("dialog", { name: "Update provider key", exact: true });
  try { await rotation.getByLabel("New API key (write-only)", { exact: true }).fill(process.env.DEEPSEEK_API_KEY!); }
  catch { throw new Error("Private rotation field could not be filled"); }
  await rotation.getByRole("button", { name: "Save new key", exact: true }).click();
  await expect(rotation).toHaveCount(0);
  const rotated = await (await request.get(`/v1/config/credentials/${encodeURIComponent(source.id)}`)).json();
  expect(rotated.version).toBe(source.version + 1);
  // Establish a successful NEW publication using the rotated material before
  // archiving it. Reusing the pre-rotation pin would confound revision mismatch
  // with archive refusal and could make this test pass for the wrong reason.
  await page.getByRole("button", { name: model, exact: true }).click();
  await page.getByRole("dialog", { name: model, exact: true }).getByRole("button", { name: "Test", exact: true }).click();
  const rotatedTest = page.getByRole("dialog", { name: `Test model · ${model}`, exact: true });
  await expect(rotatedTest.locator('[data-role="assistant"]').getByText("MODEL READY", { exact: true })).toBeVisible({ timeout: 90_000 });
  const rotatedHref = await rotatedTest.getByRole("link", { name: "Open Session", exact: true }).getAttribute("href");
  const rotatedSession = await (await request.get(`/v1/sessions/${rotatedHref!.split("/").pop()!}`, { headers: MANAGED_HEADERS })).json();
  await rotatedTest.getByRole("button", { name: "Close", exact: true }).click();
  for (const credential of sources) {
    const row = page.getByRole("row").filter({ has: page.getByText(credential.id, { exact: true }) });
    await row.getByRole("button", { name: "Archive", exact: true }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Archive", exact: true }).click();
    await expect(row.getByRole("button", { name: "Archive", exact: true })).toBeDisabled();
  }
  const client = new Anthropic({ apiKey: "local-no-login", baseURL: testInfo.project.use.baseURL, maxRetries: 0 }); // awaken-allow(secret): SDK-required placeholder for the explicit no-login fixture; not an authentication credential.
  const betas = ["managed-agents-2026-04-01"];
  let denied = false;
  try {
    const blocked = await client.beta.sessions.create({ agent: { id: rotatedSession.agent.id, type: "agent", version: rotatedSession.agent.version }, environment_id: rotatedSession.environment_id, betas });
    await client.beta.sessions.events.send(blocked.id, { events: [{ type: "user.message", content: [{ type: "text", text: "Reply with READY." }] }], betas });
    await expect.poll(async () => {
      const events = await (await request.get(`/v1/sessions/${blocked.id}/events`, { headers: MANAGED_HEADERS })).json();
      const rows = events.data ?? [];
      const failed = rows.some((row: {type: string}) => row.type === "session.error");
      const answered = rows.some((row: {type: string}) => row.type === "agent.message");
      if (answered) throw new Error("Archived model credential still produced a new reply");
      return failed;
    }, { timeout: 45_000, intervals: [1000] }).toBe(true);
    denied = true;
  } catch (cause) {
    const error = cause as {status?: number; message?: string};
    if (error.status && [400, 403, 409, 422].includes(error.status) && /credential|archiv|revision/i.test(error.message ?? "")) denied = true;
    else throw cause;
  }
  expect(denied).toBe(true);
  await testInfo.attach("live-model-receipt", { contentType: "application/json", body: Buffer.from(JSON.stringify({ provider: "deepseek", model, publication: session.agent, uiSessionId: id, sdkSessionId: sdkId, sdkReplyCharacters: reply.length, rotatedRevision: rotated.version, deniedAfterArchive: denied, usage: sdkSession.usage ?? null, credentialSource: "operator form", privateEvidence: false })) });
});
