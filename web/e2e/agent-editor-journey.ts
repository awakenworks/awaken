import { expect, type Locator, type Page } from "@playwright/test";

type Translate = (key: string) => string;
const identity: Translate = (key) => key;
type Activate = (locator: Locator) => Promise<unknown>;
const activate: Activate = (locator) => locator.click();
/** Context-panel rows that open each configuration drawer. */
const rows = { model: "Model", tools: "Tools", integrations: "MCP servers", knowledge: "Memory & files" } as const;
const advanced = { orchestration: "Orchestration & sub-Agents", extensions: "Plugin configuration", source: "Raw configuration", review: "Publish comparison" } as const;
type Section = "instructions" | keyof typeof rows | keyof typeof advanced;

/** Close any open context drawer or run dialog through its own Close button. */
export async function closeAgentDrawers(page: Page, t: Translate = identity, click: Activate = activate) {
  // Deep links (section=, mcp=, view=test) open their drawer on mount; wait
  // for the editor so a drawer that is about to open is not missed.
  await expect(page.locator(".agent-workspace")).toBeVisible();
  const open = page.locator(".context-drawer").filter({ visible: true });
  for (let index = await open.count(); index > 0; index -= 1) {
    await click(open.first().locator(".context-drawer__header").getByRole("button", { name: t("Close"), exact: true }));
  }
  await expect(open).toHaveCount(0);
}

/** The editor has no embedded assistant; the global Console Assistant targets the Agent. */
export async function openAgentDesignAssistant(page: Page, t: Translate = identity) {
  const panel = page.locator(".assistant-fab-panel");
  const toggle = page.locator(".topbar").getByRole("button", { name: t("Console Assistant"), exact: true });
  // An authoring-Session link opens the panel itself; never toggle it closed.
  if (await toggle.getAttribute("aria-expanded") !== "true") await toggle.click();
  await expect(panel).toBeVisible();
}

/** Public controls only: the main column, a context-panel row, or Advanced. */
export async function openAgentConfiguration(page: Page, section: Section = "instructions", t: Translate = identity, click: Activate = activate) {
  await closeAgentDrawers(page, t, click);
  if (section === "instructions") return;
  if (section in rows) {
    const label = t(rows[section as keyof typeof rows]);
    await click(page.locator(".agent-context-panel").getByRole("button", { name: new RegExp(`^${label.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}(\\s|$)`) }));
    return;
  }
  const details = page.locator("details.agent-advanced");
  if (await details.getAttribute("open") === null) await click(details.locator("summary").first());
  await click(details.getByRole("group", { name: t("Advanced settings"), exact: true }).getByRole("button", { name: t(advanced[section as keyof typeof advanced]), exact: true }));
}

/** Header actions sit under an open drawer; close drawers first, as a person would. */
export async function saveAgentDraft(page: Page, t: Translate = identity, click: Activate = activate) {
  await closeAgentDrawers(page, t, click);
  const save = page.getByRole("button", { name: t("Save draft"), exact: true });
  await click(save);
  // DT-SAVE-ACK: click dispatch is earlier than persisted draft/resources.
  // The original editor hides Save only after its save owner clears dirty;
  // on error/conflict it stays visible. Never inspect/test an old snapshot.
  await expect(save).toBeHidden();
}

/** The one run dialog. */
export async function openAgentRunDialog(page: Page, t: Translate = identity, click: Activate = activate) {
  const dialog = page.getByRole("dialog", { name: t("Try run"), exact: true });
  if (!await dialog.isVisible()) {
    await closeAgentDrawers(page, t, click);
    await click(page.getByRole("button", { name: t("Try run"), exact: true }));
  }
  await expect(dialog).toBeVisible();
  return dialog;
}

/** Wait for the newly acknowledged Session, not the still-mounted old composer. */
export async function startAgentDraftPreview(page: Page, restart = false, click: Activate = activate) {
  const dialog = await openAgentRunDialog(page, identity, click);
  const link = dialog.getByRole("link", { name: "Open full Session", exact: true });
  const before = await link.count() ? await link.getAttribute("href") : null;
  const accepted = page.waitForResponse(response => response.request().method() === "POST"
    && /\/sessions$/.test(new URL(response.url()).pathname));
  await click(dialog.getByRole("button", { name: restart ? "New preview" : "Start preview", exact: true }));
  const response = await accepted;
  expect(response.ok(), "The original Session create must be acknowledged").toBe(true);
  const session = await response.json() as { id: string };
  await expect(link).toBeVisible();
  await expect.poll(async () => {
    const href = await link.getAttribute("href");
    return href ? decodeURIComponent(new URL(href, page.url()).pathname.split("/").at(-1)!) : null;
  }).toBe(session.id);
  if (before) expect(await link.getAttribute("href")).not.toBe(before);
  await expect(dialog.getByRole("textbox", { name: "Message to agent", exact: true })).toBeEditable();
  return dialog;
}

export async function openAgentFirstRun(page: Page, t: Translate = identity) {
  const dialog = await openAgentRunDialog(page, t);
  await dialog.getByRole("group", { name: t("Agent test targets"), exact: true }).getByRole("button", { name: t("Publish and run"), exact: true }).click();
  await expect(dialog.getByRole("region", { name: t("Publish and run"), exact: true })).toBeVisible();
}

export async function setAgentApiId(page: Page, id: string, t: Translate = identity) {
  await openAgentConfiguration(page, "instructions", t);
  await page.getByLabel(t("Agent ID"), { exact: true }).fill(id);
}


export async function openAgentReview(page: Page, t: Translate = identity, click: Activate = activate) {
  await openAgentConfiguration(page, "review", t, click);
}

/** Reveal the original protocol inspector only when examining execution. */
export async function openAgentExecutionDetails(page: Page, t: Translate = identity, click: Activate = activate) {
  const details = page.locator(".agent-test-execution-details").filter({ visible: true });
  await expect(details).toHaveCount(1);
  const summary = details.locator(":scope > summary").filter({ hasText: t("Execution details") });
  if (await details.getAttribute("open") === null) await click(summary);
  return summary;
}

export async function openAgentDisclosure(page: Page, title: string, click: Activate = activate) {
  const summary = page.locator("summary").filter({ hasText: title });
  if (await summary.locator("..").getAttribute("open") === null) await click(summary);
}

/** Select the actual public control's retained intent. Same-name routes must
 * have one matching source; tests/recordings never take the first candidate. */
export async function selectAgentModel(page: Page, modelId: string, source: {
  providerId?: string; dialect?: string; backendRef?: string;
} = {}, t: Translate = identity) {
  // The model select lives in the Model settings drawer.
  const control = page.getByRole("combobox", { name: t("Model"), exact: true });
  if (!await control.isVisible()) await openAgentConfiguration(page, "model", t);
  const readChoices = () => control.locator("option").evaluateAll((elements, requested) => elements.flatMap(element => {
    const option = element as HTMLOptionElement;
    if (option.disabled) return [];
    let value: { id?: string; mode?: string; backend_ref?: string; target?: { model_id?: string; provider_id?: string; api_dialect?: string } };
    try { value = JSON.parse(option.value); } catch { return []; }
    if (value.mode === "target") {
      if (value.target?.model_id !== requested.modelId
        || requested.source.providerId && value.target.provider_id !== requested.source.providerId
        || requested.source.dialect && value.target.api_dialect !== requested.source.dialect
        || requested.source.backendRef && value.backend_ref !== requested.source.backendRef) return [];
    } else if (value.id !== requested.modelId || Object.keys(requested.source).length) return [];
    return [option.value];
  }), { modelId, source });
  // DT-MODEL-READY: visible drawer + pending offering query -> wait for the
  // exact source; one match -> select; multiple matches -> fail immediately.
  // Never treat a temporarily empty list as missing configuration or pick a
  // different provider/model to make a test pass.
  let choices: string[] = [];
  await expect.poll(async () => {
    choices = await readChoices();
    if (choices.length > 1) throw new Error("Choose an exact model source; do not silently resolve an ambiguous name");
    return choices.length;
  }, { timeout: 30_000, message: "The exact configured model source must finish loading" }).toBe(1);
  await control.selectOption(choices[0]);
  return JSON.parse(choices[0]);
}
