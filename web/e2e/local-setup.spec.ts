import {expect,test,type Page} from "@playwright/test";
import {authoringFixture} from "./authoring-fixture";
import {logicalApiPath} from "./workspace";
import en from "../src/locales/en";
import zh from "../src/locales/zh";
import ja from "../src/locales/ja";
import ar from "../src/locales/ar";

async function localAuth(page:Page) {
  await authoringFixture(page);
  const state={authorized:false,failContext:false,mode:"success" as "success"|"unknown"|"refused",commits:true,
    handoffs:0,handoffStatus:200,handoffWait:Promise.resolve(),
    submissions:[] as unknown[],sessionReads:0,contextReads:0,revocations:0,refuseLogout:false,wait:Promise.resolve()};
  await page.route("**/v1/**",async route=>{
    const path=logicalApiPath(route.request().url()).split("?")[0];
    if(path==="/v1/session") {
      if(route.request().method()==="DELETE") {
        state.revocations++;
        if(state.refuseLogout)return route.fulfill({status:503,json:{detail:"Private logout diagnostic"}});
        state.authorized=false;
        return route.fulfill({status:204});
      }
      state.sessionReads++;
      return route.fulfill(state.authorized?{json:{authenticated:true}}:{status:401,json:{detail:"Local sign-in required"}});
    }
    if(path==="/v1/config/capabilities")return route.fulfill({json:{
      identity:{mode:"self-managed",authenticated:state.authorized,cloud_login_enabled:false},
      models:{byok_enabled:true,local_catalog_enabled:true,cloud_models_enabled:false,profile_authoring_enabled:true},
      surfaces:{managed_runtime:true,access_management:true},
    }});
    if(path==="/v1/config/workspace-context") {
      state.contextReads++;
      if(state.failContext)return route.fulfill({status:503,json:{detail:"Workspace read fixture"}});
      return route.fallback();
    }
    if(path==="/v1/config/iam/local-browser-handoff") {
      state.handoffs++;await state.handoffWait;
      return route.fulfill(state.handoffStatus===200
        ?{json:{setup_token:`inert-browser-handoff-${state.handoffs}`,expires_at:new Date(Date.now()+300_000).toISOString()}}
        :{status:state.handoffStatus,json:{detail:"private-handoff-diagnostic"}});
    }
    if(path!=="/v1/auth/local/exchange")return route.fallback();
    state.submissions.push(route.request().postDataJSON());
    await state.wait;
    if(state.mode==="refused")return route.fulfill({status:403,json:{detail:"private-exchange-diagnostic"}});
    state.authorized=state.commits;
    return state.mode==="unknown"?route.fulfill({status:503,json:{detail:"Unknown exchange fixture"}}):route.fulfill({json:{}});
  });
  return state;
}

test("a local fragment authorizes once and disappears before ordinary product reads",async({page})=>{
  // DT-LOCAL H1 standalone + valid dedicated handoff + unauthenticated cookie
  // -> one existing IAM exchange and a Workspace read. StrictMode, discovery
  // and rerenders cannot exchange twice. URL/storage never retain the token.
  const state=await localAuth(page);
  await page.goto("/w/default/overview#local-setup=fixture-private-local");
  await expect(page.locator(".shell")).toBeVisible();
  expect(state.submissions).toEqual([{setup_token:"fixture-private-local"}]); // awaken-allow(secret): inert controlled-browser challenge, never issued by IAM
  expect(new URL(page.url()).hash).toBe("");
  expect(await page.evaluate(()=>JSON.stringify([localStorage,sessionStorage]))).not.toContain("fixture-private-local");
  expect(state.sessionReads).toBeGreaterThanOrEqual(2);
});

test("local sign-out observes the original revocation before showing the setup gate",async({page})=>{
  // DT-LOCAL H10 explicit local IAM -> local account action. H11 failed DELETE
  // -> remain signed in with a public retry, no raw diagnostic or false ACK.
  // H12 successful retry -> original gate clears product queries, re-reads
  // IAM, and shows setup. Reload cannot restore a revoked browser cookie.
  const state=await localAuth(page);state.authorized=true;state.refuseLogout=true;
  await page.goto("/w/default/overview");
  await page.locator(".identity-trigger").click();
  const logout=page.getByRole("button",{name:"Sign out of this browser",exact:true});
  await logout.click();
  await expect(page.locator(".identity-menu").getByRole("alert")).toContainText("Sign-out was not confirmed. Try again.");
  await expect(page.locator(".shell")).toBeVisible();
  expect(await page.locator("body").innerText()).not.toContain("Private logout diagnostic");
  state.refuseLogout=false;await logout.click();
  await expect(page.getByLabel("Setup token",{exact:true})).toBeEditable();
  await page.reload();await expect(page.getByLabel("Setup token",{exact:true})).toBeEditable();
  expect(state.revocations).toBe(2);expect(state.submissions).toHaveLength(0);
});

test("manual authorization keeps the anchor, clears private input and recovers a later read",async({page})=>{
  // DT-LOCAL H2 ordinary anchor -> no automatic exchange; H3 pending explicit
  // exchange -> cleared masked field and synchronous double-submit fence;
  // H4 acknowledged exchange + failed Workspace read -> retry reads only.
  const state=await localAuth(page);let release!:()=>void;
  state.wait=new Promise<void>(resolve=>{release=resolve;});
  await page.goto("/w/default/overview#keep-this-anchor");
  const field=page.getByLabel("Setup token",{exact:true});
  await expect(field).toHaveAttribute("type","password");
  expect(state.submissions).toHaveLength(0);expect(state.contextReads).toBe(0);
  await field.fill("fixture-manual-local");
  await field.locator("xpath=ancestor::form").evaluate(form=>{
    for(let i=0;i<2;i++)form.dispatchEvent(new Event("submit",{bubbles:true,cancelable:true}));
  });
  await expect(field).toHaveValue("");await expect(field).toBeDisabled();
  expect(state.submissions).toHaveLength(1);
  state.failContext=true;release();
  await expect(page.getByRole("heading",{name:"Awaken is not reachable",exact:true})).toBeVisible();
  state.failContext=false;
  await page.getByRole("button",{name:"Try again",exact:true}).click();
  await expect(page.locator(".shell")).toBeVisible();
  expect(state.submissions).toHaveLength(1);expect(new URL(page.url()).hash).toBe("#keep-this-anchor");
});

for(const committed of [true,false])test(`a lost exchange observes the browser before new input (committed=${committed})`,async({page})=>{
  // DT-LOCAL H5 lost response does not attest authentication. Keep submission
  // disabled and offer the original Session read, never an automatic POST.
  // H6 readable cookie -> continue; H7 401 -> fresh explicit input, not a replay.
  const state=await localAuth(page);state.mode="unknown";state.commits=committed;
  await page.goto("/w/default/overview#local-setup=fixture-unknown-local");
  await page.getByRole("button",{name:"Check browser authorization",exact:true}).click();
  if(committed)await expect(page.locator(".shell")).toBeVisible();
  else await expect(page.getByLabel("Setup token",{exact:true})).toBeEditable();
  expect(state.submissions).toHaveLength(1);
});

for(const locale of ["en","zh","ja","ar"] as const)test(`expired local authorization has a meaningful recovery (${locale})`,async({page})=>{
  // DT-LOCAL H8 expired/replayed/refused token -> no raw diagnostic or retained
  // secret; an owner command renews through IAM without restarting the process.
  // Same rule crosses all admitted languages, without relying on a lazy chunk.
  const state=await localAuth(page);state.mode="refused";
  await page.addInitScript(value=>localStorage.setItem("awaken.console.locale",value),locale);
  await page.goto("/w/default/overview#local-setup=fixture-expired-local");
  const messages={en,zh,ja,ar}[locale];
  await expect(page.getByRole("heading",{name:messages["Authorize this browser"],exact:true})).toBeVisible();
  const warning=page.getByRole("alert");
  await expect(warning).toContainText(messages["This setup token is invalid, expired, or already used. Run the command below for a new one; Awaken can keep running."]);
  await expect(page.getByRole("button",{name:messages["Copy command"],exact:true})).toBeVisible();
  await expect(page.locator("code").filter({hasText:"awaken console"})).toContainText("--no-browser");
  await expect(page.getByLabel(messages["Setup token"],{exact:true})).toHaveValue("");
  expect(await page.locator("body").innerText()).not.toContain("private-exchange-diagnostic");
  expect(new URL(page.url()).hash).toBe("");expect(state.submissions).toHaveLength(1);
});

test("a malformed handoff is removed without consuming any challenge",async({page})=>{
  // DT-LOCAL H9 ambiguous/mixed fragment -> no guessed token. Remove the
  // private coordinate and present the original manual IAM handoff.
  const state=await localAuth(page);
  await page.goto("/w/default/overview#local-setup=one&local-setup=two");
  await expect(page.getByLabel("Setup token",{exact:true})).toBeEditable();
  expect(state.submissions).toEqual([]);expect(new URL(page.url()).hash).toBe("");
});

for(const locale of ["en","ar"] as const)test(`recovery remains readable on a narrow screen (${locale})`,async({page},testInfo)=>{
  // DT-LOCAL H13 320px + LTR/RTL + no session -> readable command, reachable
  // keyboard input and no horizontal overflow. H14 manual authorization ->
  // preserve the exact original target/query; do not navigate to a new task.
  const state=await localAuth(page);
  await page.setViewportSize({width:320,height:780});
  await page.addInitScript(value=>localStorage.setItem("awaken.console.locale",value),locale);
  await page.goto("/w/default/overview?view=active");
  const messages={en,ar}[locale];
  await expect(page.getByRole("button",{name:messages["Copy command"],exact:true})).toBeVisible();
  expect(await page.evaluate(()=>document.documentElement.scrollWidth<=window.innerWidth)).toBe(true);
  const field=page.getByLabel(messages["Setup token"],{exact:true});
  await field.focus();await expect(field).toBeFocused();
  await page.screenshot({path:testInfo.outputPath("local-recovery-mobile.png")});
  await field.fill("inert-renewed-local");
  await page.getByRole("button",{name:messages["Continue to Awaken"],exact:true}).click();
  await expect(page.locator(".shell")).toBeVisible();
  expect(new URL(page.url()).pathname+new URL(page.url()).search).toBe("/w/default/overview?view=active");
  expect(state.submissions).toHaveLength(1);
});

test("an administrator explicitly creates a private link and closing the menu forgets it",async({page})=>{
  // DT-LOCAL H15 authenticated local browser + explicit request -> exactly one
  // original privileged POST, never an automatic request on menu open. H16 a
  // private handoff -> copy action only, no DOM/URL/storage disclosure; closing
  // then reopening removes it and never auto-renews. The API/PDP test owns
  // actual Org permission and the production process test owns exchange.
  const state=await localAuth(page);state.authorized=true;
  let release!:()=>void;state.handoffWait=new Promise<void>(resolve=>{release=resolve;});
  await page.goto("/w/default/overview?view=active");
  await page.locator(".identity-trigger").click();
  expect(state.handoffs).toBe(0);
  const issue=page.getByRole("button",{name:"Authorize another browser",exact:true});
  await issue.click();await expect(issue).toBeDisabled();
  release();
  await expect(page.getByRole("button",{name:"Copy sign-in link",exact:true})).toBeVisible();
  expect(state.handoffs).toBe(1);
  expect(await page.locator("body").innerText()).not.toContain("inert-browser-handoff");
  expect(await page.evaluate(()=>JSON.stringify([localStorage,sessionStorage,window.location.href]))).not.toContain("inert-browser-handoff");
  await page.keyboard.press("Escape");await page.locator(".identity-trigger").click();
  await expect(issue).toBeVisible();
  await expect(page.getByRole("button",{name:"Copy sign-in link",exact:true})).toHaveCount(0);
  expect(state.handoffs).toBe(1);
});

for(const status of [403,503])test(`handoff refusal is actionable and never repeats itself (${status})`,async({page})=>{
  // H17 insufficient Org authority -> public permission explanation. H18 lost
  // issuance -> explicit replace-and-invalidate action, no automatic retry or
  // leaked diagnostics. Both preserve the original page and signed-in session.
  const state=await localAuth(page);state.authorized=true;state.handoffStatus=status;
  await page.goto("/w/default/overview");await page.locator(".identity-trigger").click();
  await page.getByRole("button",{name:"Authorize another browser",exact:true}).click();
  await expect(page.locator(".identity-menu").getByRole("alert")).toContainText(status===403
    ?"Only an organization administrator":"Link creation was not confirmed");
  expect(state.handoffs).toBe(1);
  expect(await page.locator("body").innerText()).not.toContain("private-handoff-diagnostic");
  state.handoffStatus=200;
  await page.getByRole("button",{name:"Authorize another browser",exact:true}).click();
  await expect(page.getByRole("button",{name:"Copy sign-in link",exact:true})).toBeVisible();
  expect(state.handoffs).toBe(2);
});
