import { expect, test, type Page } from "@playwright/test";
import { authoringFixture } from "./authoring-fixture";
import { logicalApiPath } from "./workspace";

for (const width of [390, 1440]) for (const catalogState of ["empty", "metadata-only"] as const) test(`Models starts with the directory and one access action (${catalogState}, ${width}px)`, async ({ page }) => {
  // DT-MODEL-ENTRY: empty/metadata-only catalog x phone/desktop x many provider
  // descriptors -> directory precedes connection administration; one Add action
  // remains on the first screen even with zero Offerings. Opening that existing
  // form does not mutate credentials or dispatch a model/Agent Session.
  const state = await authoringFixture(page);
  await page.route("**/v1/**", route => {
    const path = logicalApiPath(route.request().url());
    if (path === "/v1/config/catalog") return route.fulfill({ json: {
      providers: {}, endpoints: {}, offerings: [],
      model_attributes: catalogState === "metadata-only" ? { "catalog-model": { context_window: 32_000 } } : {},
    } });
    if (path === "/v1/config/executable-models" || path === "/v1/config/provider-descriptors") return route.fulfill({ json: [] });
    if (path === "/v1/config/provider-connections") return route.fulfill({ json: Array.from({ length: 8 }, (_, index) => ({
      provider_id: `provider-${index}`, display_name: `Provider ${index}`, status: "not_connected",
      endpoint_ids: [], active_credentials: 0, active_models: 0, unavailable_models: 0,
    })) });
    return route.fallback();
  });
  await page.setViewportSize({ width, height: 900 });
  await page.goto("/w/default/models");
  const models = page.getByRole("region", { name: "Available models", exact: true });
  const providers = page.getByRole("region", { name: "Model providers", exact: true });
  await expect(models.getByRole("heading", { name: "Available models", exact: true })).toBeVisible();
  await expect(providers.getByText("Provider 7", { exact: true })).toBeAttached();
  const add = page.getByRole("button", { name: "Add model access", exact: true });
  await expect(add).toHaveCount(1); await expect(add).toBeInViewport();
  expect((await models.boundingBox())!.y).toBeLessThan((await providers.boundingBox())!.y);
  if (catalogState === "metadata-only") await expect(models.getByRole("button", { name: "catalog-model", exact: true })).toBeInViewport();
  else await expect(models.getByRole("heading", { name: "No models yet", exact: true })).toBeVisible();
  await add.click();
  await expect(page.getByRole("dialog", { name: "Configure model access", exact: true })).toBeVisible();
  expect(state.writes).toEqual([]);
});

async function fixture(page: Page, mode: "success" | "unknown" | "conflict" | "wrong-read") {
  await authoringFixture(page);
  const source = { id: "source-deepseek", workspace_id: "default", kind: "vault", provider_id: "deepseek", status: "active", version: 1 };
  const state = { source, writes: [] as Record<string, unknown>[], reads: 0 };
  await page.route("**/v1/**", async route => {
    const path = logicalApiPath(route.request().url());
    if (path === "/v1/config/catalog") return route.fulfill({ json: { providers: {}, endpoints: {}, offerings: [], model_attributes: {} } });
    if (path === "/v1/config/provider-connections" || path === "/v1/config/provider-descriptors") return route.fulfill({ json: [] });
    if (path === "/v1/config/credentials") return route.fulfill({ json: [state.source] });
    if (path === "/v1/config/credentials/source-deepseek/rotate") {
      state.writes.push(route.request().postDataJSON());
      if (mode === "unknown" && state.writes.length === 1) return route.fulfill({ status: 503, json: { detail: "Unknown response fixture" } });
      if (mode === "wrong-read") return route.fulfill({ status: 503, json: { detail: "Unknown response fixture" } });
      if (mode === "conflict" && state.writes.length === 1) { state.source.version = 2; return route.fulfill({ status: 409, json: { detail: "Concurrent revision fixture" } }); }
      state.source.version++; return route.fulfill({ json: state.source });
    }
    if (path === "/v1/config/credentials/source-deepseek") {
      state.reads++;
      return route.fulfill({ json: mode === "wrong-read" ? { ...state.source, workspace_id: "foreign" } : state.source });
    }
    return route.fallback();
  });
  await page.goto("/w/default/models#models-advanced");
  await page.getByRole("button", { name: "Update key", exact: true }).click();
  const dialog = page.getByRole("dialog", { name: "Update provider key", exact: true });
  await dialog.getByLabel("New API key (write-only)", { exact: true }).fill("inert-new-key-for-fixture");
  await dialog.getByRole("button", { name: "Save new key", exact: true }).click();
  return { state, dialog };
}

test("credential update uses the existing exact-version command and clears the private form", async ({ page }) => {
  // DT-C1 active scalar source + acknowledged revision+1 -> close form, refresh
  // original directory; no new source, secret echo or Session is produced.
  const { state, dialog } = await fixture(page, "success");
  await expect(dialog).toHaveCount(0);
  expect(state.writes).toEqual([{ expected_version: 1, secret: "inert-new-key-for-fixture" }]); // awaken-allow(secret): inert controlled-test material, never sent to a provider.
  await expect(page.getByText("source-deepseek", { exact: true })).toBeVisible();
});
test("an unknown rotation retains its original CAS payload and refuses dismissal", async ({ page }) => {
  // DT-C2 unknown reply + still-current read -> explicit same request only;
  // Escape cannot discard it. A late first commit can only cause a CAS conflict,
  // never two rotations. Acknowledgement closes and removes the key field.
  const { state, dialog } = await fixture(page, "unknown");
  await dialog.getByRole("button", { name: "Read current revision", exact: true }).click();
  await expect(dialog.getByRole("button", { name: "Retry the same request", exact: true })).toBeVisible();
  await dialog.press("Escape"); await expect(dialog).toBeVisible();
  await dialog.getByRole("button", { name: "Retry the same request", exact: true }).click();
  await expect(dialog).toHaveCount(0); expect(state.reads).toBe(1);
  expect(state.writes).toHaveLength(2); expect(state.writes[1]).toEqual(state.writes[0]);
});
test("a concurrent revision requires explicit review and a fresh key entry", async ({ page }) => {
  // DT-C3 known 409 OR changed read -> cannot claim original success/replay
  // against a new head. Read + human confirmation + fresh form -> CAS at head2.
  const { state, dialog } = await fixture(page, "conflict");
  await dialog.getByRole("button", { name: "Read current revision", exact: true }).click();
  await expect(dialog.getByText("Current revision: 2", { exact: false })).toBeVisible();
  await dialog.getByRole("button", { name: "Use current revision", exact: true }).click();
  await page.getByRole("alertdialog").getByRole("button", { name: "Use current revision", exact: true }).click();
  await expect(dialog.getByLabel("New API key (write-only)", { exact: true })).toHaveValue("");
  await dialog.getByLabel("New API key (write-only)", { exact: true }).fill("inert-reviewed-replacement");
  await dialog.getByRole("button", { name: "Save new key", exact: true }).click();
  await expect(dialog).toHaveCount(0); expect(state.writes[1]).toEqual({ expected_version: 2, secret: "inert-reviewed-replacement" }); // awaken-allow(secret): inert controlled-test material, never sent to a provider.
});
test("a foreign source read never unlocks a replacement or acknowledges a lost update", async ({ page }) => {
  // DT-C4 read receipt outside exact source+Workspace -> typed error, original
  // command retained, no new write and no fabricated saved result.
  const { state, dialog } = await fixture(page, "wrong-read");
  await dialog.getByRole("button", { name: "Read current revision", exact: true }).click();
  await dialog.getByText("Diagnostic details", { exact: true }).click();
  await expect(dialog.getByText("Credential update receipt could not be verified.")).toBeVisible();
  await expect(dialog.getByRole("button", { name: "Retry the same request", exact: true })).toHaveCount(0);
  expect(state.writes).toHaveLength(1);
});
