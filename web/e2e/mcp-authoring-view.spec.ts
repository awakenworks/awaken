import { expect, test } from "@playwright/test";

test("an explicitly shared design seeds only the new connection URL and never overwrites its edited form", async ({ page }) => {
  // Cause/effect graph: C1 exact parent + admitted request, C2 no endpoint row,
  // C3 explicit Add, C4 already edited form, C5 unrelated/credential-bearing
  // packet. Rules: R1 C1+C2 -> show request, no write/Session; R2 R1+C3 -> seed
  // only public endpoint in original form; R3 C4+new same-endpoint brief -> keep
  // typed draft; R4 C5 -> reject before form/transport. Existing account/Vault
  // selection and publication are deliberately NOT exercised by this UI test.
  const writes: string[] = [];
  page.on("request", request => { if (["POST", "PUT", "DELETE", "PATCH"].includes(request.method()) && new URL(request.url()).pathname.includes("/v1/")) writes.push(request.url()); });
  await page.route("**/config/mcp-servers", route => route.fulfill({ json: { revision: 1, servers: [], catalog: { revision: 0, source_url: null } } }));
  await page.goto("/w/default/overview");
  await expect(page.getByRole("heading", { level: 1 })).toBeVisible();
  await page.evaluate(() => {
    const frame = document.createElement("iframe"); frame.id = "authoring-test-frame";
    frame.src = "/w/default/mcp?embed=object-authoring"; frame.style.width = "100%"; frame.style.height = "900px";
    document.body.append(frame);
  });
  const view = page.frameLocator("#authoring-test-frame");
  await expect(view.getByRole("button", { name: "Add MCP server", exact: true })).toBeVisible();
  const endpoint = "https://objects.example/api/workspaces/native/mcp";
  const share = async (text: string, extra: Record<string, unknown> = {}) => page.evaluate(({ endpoint, text, extra }) => {
    const frame = document.querySelector<HTMLIFrameElement>("#authoring-test-frame")!;
    frame.contentWindow!.postMessage({ type: "awaken.objects-authoring.request", version: 1, id: crypto.randomUUID(), endpoint, text, ...extra }, location.origin);
  }, { endpoint, text, extra });
  await share("Rejected request", { token: "synthetic-forbidden-field" }); // awaken-allow(secret): rejection fixture, never a credential
  await expect(view.getByText("Rejected request", { exact: true })).toHaveCount(0);
  await share("Design customer records");
  await expect(view.getByText("Object type authoring", { exact: true })).toBeVisible();
  await view.getByRole("button", { name: "Add MCP server", exact: true }).click();
  const form = view.getByRole("dialog");
  await expect(form.getByLabel("MCP URL", { exact: true })).toHaveValue(endpoint);
  await expect(form.getByLabel("Server ID", { exact: true })).toHaveValue("");
  await expect(form.getByLabel("Display name", { exact: true })).toHaveValue("");
  await form.getByLabel("MCP URL", { exact: true }).fill("https://objects.example/api/workspaces/reviewed/mcp");
  await share("Updated design request");
  await expect(form.getByLabel("MCP URL", { exact: true })).toHaveValue("https://objects.example/api/workspaces/reviewed/mcp");
  expect(writes).toEqual([]);
});

test("ordinary standalone connection creation stays blank without an Objects request", async ({ page }) => {
  // DT-MCP-SEED-R5 no handoff -> original blank HTTP form; rendering or Add
  // never saves a definition, selects an account or starts an execution.
  await page.route("**/config/mcp-servers", route => route.fulfill({ json: { revision: 1, servers: [], catalog: { revision: 0, source_url: null } } }));
  await page.goto("/w/default/mcp");
  await page.getByRole("button", { name: "Add MCP server", exact: true }).click();
  await expect(page.getByRole("dialog").getByLabel("MCP URL", { exact: true })).toHaveValue("");
});
