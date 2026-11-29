import { expect, test, type Page } from "@playwright/test";

async function interruptModule(page: Page, path: string, moduleUrl: RegExp, failures = 1) {
  const observed = { requests: 0, documents: 0, retryDelays: [] as number[] };
  let interruptedAt = 0;
  await page.route(moduleUrl, async route => {
    observed.requests += 1;
    if (observed.requests > 1) observed.retryDelays.push(performance.now() - interruptedAt);
    if (observed.requests <= failures) {
      interruptedAt = performance.now();
      await route.abort("internetdisconnected");
    } else {
      await route.continue();
    }
  });
  page.on("request", request => {
    if (request.resourceType() === "document" && new URL(request.url()).pathname === path) observed.documents += 1;
  });
  return observed;
}

for (const [failures, outcome] of [
  [1, "recovers before React mounts"],
  [2, "recovers after a second interrupted entry"],
  [3, "stops when both retries fail"],
] as const) {
  test(`an interrupted Console entry ${outcome}`, async ({ page }) => {
    // C1 an eager entry dependency fails before React or its routes mount.
    // C2 the dependency fails on the first retry; C3 it fails on the second.
    // B1=C1+!C2 and B2=C1+C2+!C3 recover the original URL and clear the guard.
    // B3=C1+C2+C3 shows the startup failure after the delayed attempts.
    const path = "/w/default/agents";
    const observed = await interruptModule(
      page,
      path,
      /\/(?:LocalBrowserHandoff\.tsx|react-vendor-[^/]+\.js)(?:\?.*)?$/,
      failures,
    );

    await page.goto(path, { waitUntil: "commit" });

    const reloadRecord = () => page.evaluate(() => sessionStorage.getItem("awaken.console.surfaceReloadAt"));
    if (failures === 3) {
      await expect(page.getByRole("alert")).toHaveText("Awaken Agents could not load. Reload this page to try again.");
      expect(await reloadRecord()).not.toBeNull();
    } else {
      await expect(page.getByRole("button", { name: "Search…", exact: true })).toBeVisible();
      await expect.poll(reloadRecord).toBeNull();
    }
    await expect(page).toHaveURL(/\/w\/default\/agents$/);
    const documents = failures === 1 ? 2 : 3;
    expect(observed).toMatchObject({ requests: documents, documents });
    expect(observed.retryDelays[0]).toBeGreaterThanOrEqual(800);
    if (documents === 3) expect(observed.retryDelays[1]).toBeGreaterThanOrEqual(1_800);
  });
}

// Surface load recovery table (web/src/lib/surface-load.ts):
// C1 the surface module fetch is interrupted once (as Chromium does on a host
// network change, net::ERR_NETWORK_CHANGED); C2 the next fetch succeeds.
// E1 the page reloads exactly once; E2 the surface renders instead of the
// router error boundary; E3 the reload record is cleared after the success.
test("an interrupted surface fetch recovers with one reload instead of the error boundary", async ({ page }) => {
  // L1: an interrupted lazy module uses the same delay before the new document.
  const path = "/w/default/agents/new";
  // Dev serves /src/surfaces/agent-editor.tsx; a build serves a hashed chunk.
  const observed = await interruptModule(page, path, /\/(?:agent-editor\.tsx|agent-editor-[^/]+\.js)(?:\?.*)?$/);

  await page.goto(path, { waitUntil: "commit" });

  await expect(page.getByPlaceholder("coding-agent")).toBeVisible();
  expect(observed).toMatchObject({ requests: 2, documents: 2 });
  expect(observed.retryDelays[0]).toBeGreaterThanOrEqual(800);
  expect(await page.evaluate(() => sessionStorage.getItem("awaken.console.surfaceReloadAt"))).toBeNull();
});
