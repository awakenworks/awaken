import { expect, test, type Page } from "@playwright/test";
import { authoringFixture } from "./authoring-fixture";
import { logicalApiPath } from "./workspace";
import en from "../src/locales/en";
import zh from "../src/locales/zh";
import ja from "../src/locales/ja";
import ar from "../src/locales/ar";
import AxeBuilder from "@axe-core/playwright";

async function localKeySurface(page: Page) {
  await authoringFixture(page);
  // The UI fault boundary is fixture-controlled; management_tokens.rs owns
  // actual IAM grant/mint/revoke qualification. No key/model auth is bypassed.
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/config\/capabilities(?:\?|$)/, (route) => route.fulfill({ json: {
    identity: { mode: "self-managed", authenticated: true, cloud_login_enabled: false },
    models: { local_catalog_enabled: true, byok_enabled: true, cloud_models_enabled: false, profile_authoring_enabled: true },
    surfaces: { managed_runtime: true, access_management: true },
  } }));
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/config\/iam\/tokens(?:\?|$)/, (route) => {
    if (route.request().method() !== "GET") return route.fallback();
    return route.fulfill({ json: [] });
  });
}

for (const [locale, width] of [["en", 1440], ["zh", 390], ["ja", 1440], ["ar", 390]] as const) test(`authorized Access presentation is readable (${locale})`, async ({ page }) => {
  // DT-ACCESS-READ: an explicitly enabled IAM surface x desktop/phone/RTL ->
  // named editable controls, one heading, bounded layout and no serious WCAG
  // issue. These controlled capabilities never qualify actual authorization;
  // opening the key form must issue no credential command.
  await localKeySurface(page);
  let writes = 0;
  page.on("request", request => { if (request.method() !== "GET" && logicalApiPath(request.url()).startsWith("/v1/config/iam/tokens")) writes++; });
  await page.addInitScript(value => localStorage.setItem("awaken.console.locale", value), locale);
  await page.setViewportSize({ width, height: 1000 });
  await page.goto("/w/default/access");
  await expect(page.getByLabel({ en, zh, ja, ar }[locale]["Service principal"], { exact: true })).toBeEditable();
  // MAIN-IDENTITY: default is server-assigned, never a shared service-console identity.
  await expect(page.getByLabel({ en, zh, ja, ar }[locale]["Service principal"], { exact: true })).toHaveValue("");
  await expect(page.getByRole("heading", { level: 1 })).toHaveCount(1);
  const audit = await new AxeBuilder({ page }).withTags(["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"]).analyze();
  expect(audit.violations.filter(item => ["serious", "critical"].includes(item.impact ?? ""))).toEqual([]);
  expect(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1)).toBe(false);
  expect(writes).toBe(0);
});

test("unconfirmed local issuance keeps the exact input and requires reviewed new intent", async ({ page }) => {
  // DT-LOCAL-KEY U1 lost/5xx receipt -> one POST, frozen full request and no
  // guessed secret/id. U2 directory read + Cancel -> still frozen. U3 explicit
  // new-operation confirmation -> editable, never an automatic second POST.
  await localKeySurface(page);
  const writes: unknown[] = [];
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/config\/iam\/tokens(?:\?|$)/, (route) => {
    if (route.request().method() !== "POST") return route.fallback();
    writes.push(route.request().postDataJSON());
    return route.fulfill({ status: 503, json: { error: { type: "unavailable", message: "Issuance unavailable" } } });
  });
  await page.goto("/w/default/access");
  await page.getByLabel("Service principal", { exact: true }).fill("integration-worker");
  await page.getByLabel("Role", { exact: true }).selectOption("workspace_admin");
  await page.getByRole("button", { name: "Create key", exact: true }).click();
  await expect(page.getByText(/Key creation was not confirmed/)).toBeVisible();
  await expect(page.getByLabel("Service principal", { exact: true })).toHaveValue("integration-worker");
  await expect(page.getByLabel("Service principal", { exact: true })).toBeDisabled();
  await page.getByRole("button", { name: "Review keys before continuing", exact: true }).click();
  const review = page.getByRole("alertdialog");
  await expect(review).toContainText("another key, not a retry");
  await review.getByRole("button", { name: "Cancel", exact: true }).click();
  await expect(page.getByLabel("Service principal", { exact: true })).toBeDisabled();
  await page.getByRole("button", { name: "Review keys before continuing", exact: true }).click();
  await review.getByRole("button", { name: "Start a new request", exact: true }).click();
  await expect(page.getByLabel("Service principal", { exact: true })).toBeEnabled();
  expect(writes).toHaveLength(1);
  expect(writes[0]).toMatchObject({ principal_id: "integration-worker", role: "workspace_admin" });
});

test("a local one-time secret cannot be overwritten or persisted by the page", async ({ page }) => {
  // U4 exact IAM receipt -> one display and the original SDK guide; U5 another
  // create while displayed -> disabled. U6 explicit Dismiss -> creation usable.
  // Clipboard/storage are not credential authorities; this is an inert fixture.
  await localKeySurface(page);
  let writes = 0;
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/config\/iam\/tokens(?:\?|$)/, (route) => {
    if (route.request().method() !== "POST") return route.fallback();
    writes += 1;
    // MAIN-IDENTITY: blank asks the issuer to allocate a dedicated principal.
    expect(route.request().postDataJSON()).not.toHaveProperty("principal_id");
    return route.fulfill({ status: 201, json: { token: "inert-once", api_token: { id: "token-exact" } } }); // awaken-allow(secret): inert UI fixture, never accepted by an issuer
  });
  await page.goto("/w/default/access");
  await page.getByRole("button", { name: "Create key", exact: true }).click();
  await expect(page.getByText("inert-once", { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Create key", exact: true })).toBeDisabled();
  await expect(page.getByRole("link", { name: "Open SDK setup", exact: true })).toBeVisible();
  expect(await page.evaluate(() => JSON.stringify([localStorage, sessionStorage]))).not.toContain("inert-once");
  await page.getByRole("button", { name: "Dismiss secret", exact: true }).click();
  await expect(page.getByText("inert-once", { exact: true })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Create key", exact: true })).toBeEnabled();
  expect(writes).toBe(1);
});

test("a stalled local mint reaches safe recovery without an implicit repeat", async ({ page }) => {
  // U7 never-acknowledged POST -> timeout + unknown, not a rollback claim.
  await localKeySurface(page);
  let writes = 0;
  await page.route((url) => logicalApiPath(url.href) === "/v1/config/iam/tokens", (route) => {
    if (route.request().method() !== "POST") return route.fallback();
    writes += 1;
  });
  await page.goto("/w/default/access");
  await page.getByRole("button", { name: "Create key", exact: true }).click();
  await expect(page.getByText(/Key creation was not confirmed/)).toBeVisible({ timeout: 20_000 });
  await expect(page.getByRole("button", { name: "Review keys before continuing", exact: true })).toBeEnabled();
  expect(writes).toBe(1);
});

test("API setup opens the existing Workspace key issuer before the SDK guide", async ({ page }) => {
  // DT-ENTRY K1 explicit local IAM -> one visible credential action, exact
  // Workspace issuer and create anchor. Merely following setup never mints.
  await localKeySurface(page);
  const writes: string[] = [];
  page.on("request", request => { if (request.method() === "POST") writes.push(request.url()); });
  await page.goto("/w/default/protocols?agent=reviewer&environment=local");
  const setup = page.getByRole("region", { name: "Credentials and authorization", exact: true });
  await expect(setup).toContainText("Provider keys entered under Models");
  await setup.getByRole("link", { name: "Create access key", exact: true }).click();
  await expect(page).toHaveURL(/\/w\/default\/access\?agent=reviewer&environment=local&protocol=managed#create-service-key$/);
  await expect(page.getByLabel("Service principal", { exact: true })).toBeVisible();
  expect(writes).toEqual([]);
});

test("key issuance returns to the selected integration without placing its secret in the URL", async ({ page }) => {
  // K6 exact AI SDK/version/environment intent -> the existing issuer receives
  // only presentation coordinates. Its one-time receipt links back to that
  // same guide, never Managed/default/latest and never a secret query value.
  await localKeySurface(page);
  await page.route(/\/config\/iam\/tokens(?:\?|$)/, route => route.request().method() === "POST"
    ? route.fulfill({ status: 201, json: { token: "inert-once", api_token: { id: "exact-key" } } }) // awaken-allow(secret): inert one-time UI fixture
    : route.fallback());
  await page.goto("/w/default/protocols?agent=reviewer&version=7&environment=env%2Ftest#protocol-ai-sdk");
  await page.getByRole("link", { name: "Create access key", exact: true }).click();
  await page.getByRole("button", { name: "Create key", exact: true }).click();
  const link = page.getByRole("link", { name: "Open SDK setup", exact: true });
  await expect(link).toHaveAttribute("href", "/w/default/protocols?agent=reviewer&environment=env%2Ftest&version=7#protocol-ai-sdk");
  await link.click();
  await expect(page.getByRole("region", { name: "Vercel AI SDK", exact: true })).toBeVisible();
  expect(page.url()).not.toContain("inert-once");
});

test("local no-login API setup explains that no service key is needed", async ({ page }) => {
  // K2 canonical no-login discovery -> executable placeholder guide and no
  // unavailable issuance CTA; model-provider keys remain explicitly separate.
  await authoringFixture(page);
  await page.goto("/w/default/protocols");
  const setup = page.getByRole("region", { name: "Credentials and authorization", exact: true });
  await expect(setup).toContainText("No key required in local no-login mode");
  await expect(setup.getByRole("link")).toHaveCount(0);
  await expect(page.locator("#protocol-managed").getByRole("region", { name: "Runnable first-call example", exact: true })).toContainText('const serviceKey = "local-no-login"'); // awaken-allow(secret): no-login SDK placeholder, not a credential
});

for (const projectedHub of [true, false]) {
  test(`Cloud key handoff uses its own issuer with suite projection ${projectedHub}`, async ({ page }) => {
    // K3 Cloud identity beats stale local Access=true. K4 exact suite hub ->
    // only that origin's Developer API, clean of continuation/query/fragment,
    // in a new tab so the original guide context survives. K5 absent hub ->
    // administrator handoff, no guessed Cloud address or local IAM link.
    await localKeySurface(page);
    await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/config\/capabilities(?:\?|$)/, route => route.fulfill({ json: {
      identity: { mode: "awaken-cloud", authenticated: true },
      models: { local_catalog_enabled: false, byok_enabled: false, cloud_models_enabled: true },
      surfaces: { managed_runtime: true, access_management: true },
    } }));
    if (projectedHub) {
      await page.addInitScript(() => sessionStorage.setItem("awaken.product.session-bearer", "inert-ui-fixture"));
      await page.route("**/.well-known/awaken-suite-navigation", route => route.fulfill({ json: {
        hub_url: "https://cloud.example.test/entry?continue=private#old",
      } }));
    }
    await page.goto("/w/default/protocols?agent=reviewer&environment=local");
    const setup = page.getByRole("region", { name: "Credentials and authorization", exact: true });
    await expect(setup).toContainText("Ask your organization administrator");
    await expect(setup.getByRole("link", { name: "Create access key", exact: true })).toHaveCount(0);
    const cloud = setup.getByRole("link", { name: "Open Cloud Developer API keys", exact: true });
    if (projectedHub) {
      await expect(cloud).toHaveAttribute("href", "https://cloud.example.test/admin/developer/keys");
      await expect(cloud).toHaveAttribute("target", "_blank");
    } else await expect(cloud).toHaveCount(0);
    await expect(page).toHaveURL(/protocols\?agent=reviewer&environment=local$/);
  });
}

for (const [locale, width] of [["en", 1440], ["en", 390], ["ar", 1280], ["ar", 390]] as const) test(`retained Assistant keeps credential actions reachable (${locale}, ${width})`, async ({ page }, info) => {
  // DT-DOCK D1 retained Assistant open + another management surface -> both
  // panes remain usable, never force-click through the conversation. D2 desktop
  // or phone/RTL -> original Revoke and confirmation receive real pointer input.
  // D3 explicit acknowledgement -> exactly one DELETE and the same row revoked;
  // opening the copilot itself must not mint or revoke a service credential.
  // D4 the destructive authorization action and Cancel need distinct names in
  // every locale; selecting by position would hide a dangerous RTL ambiguity.
  await localKeySurface(page);let revoked=false, deletes=0;
  await page.route("**/v1/**",route=>{
    const path=logicalApiPath(route.request().url());
    if(path==="/v1/config/iam/tokens"&&route.request().method()==="GET")return route.fulfill({json:[{
      id:"retained-local-key",principal_id:"integration-worker",role:"workspace_admin",revoked_at:revoked?"2026-11-04T00:00:00Z":null,
    }]});
    if(path==="/v1/config/iam/tokens/retained-local-key"&&route.request().method()==="DELETE"){
      deletes++;revoked=true;return route.fulfill({status:204});
    }
    return route.fallback();
  });
  await page.addInitScript(({locale})=>{localStorage.setItem("awaken.console.locale",locale);localStorage.setItem("awaken.console.assistantOpen","1");},{locale});
  await page.setViewportSize({width,height:900});await page.goto("/w/default/access");
  const messages={en,ar}[locale];const panel=page.locator(".assistant-fab-panel");await expect(panel).toBeVisible();
  await expect(panel.getByText(messages["Assistant scope and limits"], { exact: true }).locator("..")).not.toHaveAttribute("open");
  const action=page.getByRole("button",{name:messages["Revoke"],exact:true});
  await action.click();
  await page.getByRole("alertdialog").getByRole("button",{name:messages["Revoke"],exact:true}).click();
  await expect(page.getByRole("button",{name:messages["Revoked"],exact:true})).toBeDisabled();
  await expect(panel).toBeVisible();expect(deletes).toBe(1);
  expect(await page.evaluate(()=>document.documentElement.scrollWidth>innerWidth+1)).toBe(false);
  if ((locale === "en" && width === 1440) || (locale === "ar" && width === 390)) {
    await page.screenshot({ path: info.outputPath(`retained-assistant-${locale}-${width}.png`) });
  }
});
