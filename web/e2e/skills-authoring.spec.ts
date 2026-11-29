import { expect, test, type Page } from "@playwright/test";
import { assistantSessionFixture, authoringFixture } from "./authoring-fixture";
import { openAgentConfiguration } from "./agent-editor-journey";
import { logicalApiPath, navigateAppPath } from "./workspace";
import { skillTarFixture } from "../test-support/skill-fixtures";

async function skillFixture(page: Page) {
  await authoringFixture(page);
  const reads: string[] = [], writes: string[] = [];
  const state = { latest: "2", content: new Map<string, string>() };
  await page.route("**/v1/**", route => {
    const request = route.request(), path = logicalApiPath(request.url());
    if (!path.startsWith("/v1/skills")) return route.fallback();
    const owner = new URL(request.url()).pathname.includes("/team-b/") ? "B" : "A";
    if (request.method() !== "GET") { writes.push(new URL(request.url()).pathname); return route.fulfill({ status: 409, json: { error: { message: "Unexpected Skill write" } } }); }
    reads.push(new URL(request.url()).pathname);
    if (path === "/v1/skills") return route.fulfill({ json: { data: [{ id: "same-skill", display_title: `${owner} Skill`, latest_version: "1" }], has_more: false } });
    if (path.endsWith("/versions/latest")) return route.fulfill({ json: { id: `skver-same-${state.latest}`, type: "skill_version", skill_id: "same-skill", version: state.latest, name: "review", description: "Pinned edit", directory: "review", created_at: "2026-11-03T00:00:00Z" } });
    if (/\/versions\/[1-9]\d*\/content$/.test(path)) {
      const version = path.match(/\/versions\/(\d+)\/content$/)![1];
      return route.fulfill({ contentType: "application/x-tar", body: Buffer.from(skillTarFixture([["review/SKILL.md", state.content.get(version) ?? `---\nname: review\n---\n${owner} immutable version ${version}.`]])) });
    }
    return route.fulfill({ status: 404, json: {} });
  });
  return { reads, writes, state };
}

test("equal Skill ids in another Workspace never reuse the earlier catalog or editor", async ({ page }) => {
  // DT-SKILL-SCOPE S1 same public id in A/B + in-app navigation -> separate
  // catalog and runtime reads, old editor unmounted. S2 opening Create in A
  // before navigation -> no modal/input can submit a mutation into B.
  const { reads, writes } = await skillFixture(page);
  await page.goto("/w/team-a/skills");
  await expect(page.getByText("A Skill", { exact: true })).toBeVisible();
  await page.getByRole("button", { name: "Create Skill", exact: true }).click();
  await page.getByLabel("Skill id", { exact: true }).fill("Keep this A draft.");
  await navigateAppPath(page, "/w/team-b/skills");
  await expect(page.getByText("B Skill", { exact: true })).toBeVisible();
  await expect(page.getByText("A Skill", { exact: true })).toHaveCount(0);
  await expect(page.getByRole("dialog")).toHaveCount(0);
  expect(reads).toContain("/v1/workspaces/team-a/skills");
  expect(reads).toContain("/v1/workspaces/team-b/skills");
  expect(writes).toEqual([]);
});

for (const outcome of ["conflict", "unknown"] as const) test(`Skill save ${outcome} reads exact recorded files before another publication`, async ({ page }) => {
  // DT-SKILL-SAVE R1 stale If-Match=2 -> 409; explicit comparison reads v3,
  // retains every local edit, then the explicit retry uses If-Match=3. R2 lost/
  // 5xx receipt after real commit -> submit disabled; read exact v3 bytes and
  // matching candidate -> adopt that receipt, zero additional POSTs. These are
  // controlled HTTP receipts, not durability/real-provider qualification.
  const { state } = await skillFixture(page);
  const posts: string[] = [];
  const local = "---\nname: review\n---\nKeep this exact operator revision.";
  await page.route("**/v1/**", route => {
    if (!logicalApiPath(route.request().url()).endsWith("/same-skill/versions") || route.request().method() !== "POST") return route.fallback();
    posts.push(route.request().headers()["if-match"]);
    if (posts.length === 1) {
      state.latest = "3";
      if (outcome === "unknown") state.content.set("3", local);
      return route.fulfill({ status: outcome === "conflict" ? 409 : 503, json: { error: { message: "Controlled save receipt" } } });
    }
    return route.fulfill({ status: 201, json: { id: "skver-same-4", type: "skill_version", skill_id: "same-skill", version: "4" } });
  });
  await page.goto("/w/team-a/skills");
  await page.getByRole("button", { name: "Edit", exact: true }).click();
  const editor = page.getByRole("dialog");
  const file = editor.getByRole("textbox", { name: "File content", exact: true });
  await expect(file).toHaveValue(/immutable version 2/);
  await file.fill(local);
  const publish = editor.getByRole("button", { name: "Publish new version", exact: true });
  await publish.click();
  await expect.poll(() => posts).toEqual(["2"]);
  if (outcome === "conflict") {
    await editor.getByRole("button", { name: "Reload published version for comparison", exact: true }).click();
    await expect(editor).toContainText("v3");
    await expect(file).toHaveValue(local);
    await publish.click();
    await expect(editor).toHaveCount(0);
    expect(posts).toEqual(["2", "3"]);
  } else {
    await expect(publish).toBeDisabled();
    await editor.getByRole("button", { name: "Read saved result", exact: true }).click();
    await expect(editor).toHaveCount(0);
    expect(posts).toEqual(["2"]);
  }
});

test("a moving latest pointer cannot combine one version's metadata with another bundle", async ({ page }) => {
  // DT-SKILL-PIN P1 catalog still advertises v1 -> runtime check reads v1.
  // P2 editor resolves latest metadata as v2 -> then fetches exact v2 content,
  // never /latest/content. P3 merely opening/reviewing edits writes nothing;
  // the existing explicit publish/If-Match boundary remains authoritative.
  const { reads, writes } = await skillFixture(page);
  await page.goto("/w/team-a/skills");
  await expect(page.getByText("A Skill", { exact: true })).toBeVisible();
  await expect.poll(() => reads.some(path => path.endsWith("/versions/1/content"))).toBe(true);
  await page.getByRole("button", { name: "Edit", exact: true }).click();
  const editor = page.getByRole("dialog");
  await expect(editor.getByRole("textbox").last()).toHaveValue(/A immutable version 2\./);
  expect(reads.some(path => path.endsWith("/versions/2/content"))).toBe(true);
  expect(reads.some(path => path.endsWith("/latest/content"))).toBe(false);
  expect(writes).toEqual([]);
});

test("a conversational Skill candidate keeps chat and local file edits until explicit save and versioned test handoff", async ({ page }, info) => {
  // DT-SKILL-AUTHOR A1 committed candidate -> same Assistant history + shared
  // file editor, zero writes. A2 later candidate -> new card, old manual files
  // unchanged. A3 explicit Save -> one Skills multipart command and exact
  // receipt. A4 Try -> original Agent editor with that immutable binding;
  // navigation itself starts no Session, publication or model request.
  const { writes } = await skillFixture(page);
  const sid = "skill-authoring-session";
  const content = "---\nname: interview-notes\ndescription: Organize interview notes\n---\nExtract decisions and follow-up questions.";
  const candidate = { kind: "skill_bundle_proposal", published: false, display_title: "Interview notes", files: [{ path: "SKILL.md", content, executable: false }], bundle_sha256: `sha256:${"a".repeat(64)}` };
  const toolEvents = (suffix: string, value: typeof candidate) => [
    { id: `skill-tool-${suffix}`, type: "agent.tool_use", name: "admin_draft_skill", input: { files: value.files }, processed_at: "2026-11-03T00:00:01Z" },
    { id: `skill-result-${suffix}`, type: "agent.tool_result", tool_use_id: `skill-tool-${suffix}`, is_error: false, content: [{ type: "text", text: JSON.stringify(value) }], processed_at: "2026-11-03T00:00:02Z" },
  ];
  const events: Record<string, unknown>[] = [
    { id: "skill-request", type: "user.message", content: [{ type: "text", text: "Make a Skill for interview notes." }] },
    ...toolEvents("one", candidate),
    { id: "skill-reply", type: "agent.message", content: [{ type: "text", text: "Review the candidate files before saving." }] },
    { id: "skill-idle", type: "session.status_idle", stop_reason: { type: "end_turn" } },
  ];
  await assistantSessionFixture(page, { id: sid, events: () => events });
  const saves: string[] = [];
  await page.route("**/v1/**", route => {
    if (logicalApiPath(route.request().url()) !== "/v1/skills" || route.request().method() !== "POST") return route.fallback();
    saves.push(route.request().postData() ?? "");
    return route.fulfill({ status: 201, json: { id: "skill-saved", latest_version: "1", display_title: "Interview notes" } });
  });
  await page.goto(`/w/team-a/skills?assistant_session=${sid}`);
  const assistant = page.locator(".assistant-fab-panel");
  await expect(assistant).toContainText("Make a Skill for interview notes.");
  await assistant.getByRole("button", { name: "Review Skill files", exact: true }).click();
  const file = page.getByRole("textbox", { name: "File content", exact: true });
  await expect(file).toHaveValue(content);
  await file.fill(`${content}\nKeep this operator-specific condition.`);
  // A2a changing only the save target changes the comparison base, never the
  // candidate's manual files. A2b declining a newer candidate keeps this one.
  await page.getByRole("combobox", { name: "Save target", exact: true }).selectOption("same-skill");
  await expect(file).toHaveValue(/operator-specific condition/);
  await page.getByRole("combobox", { name: "Save target", exact: true }).selectOption("");
  await expect(file).toHaveValue(/operator-specific condition/);
  events.push(
    { id: "skill-request-two", type: "user.message", content: [{ type: "text", text: "Try a shorter format." }] },
    ...toolEvents("two", { ...candidate, display_title: "Another proposal", files: [{ path: "SKILL.md", content: "A later candidate.", executable: false }] }),
    { id: "skill-reply-two", type: "agent.message", content: [{ type: "text", text: "Another candidate is available for review." }] },
    { id: "skill-idle-two", type: "session.status_idle", stop_reason: { type: "end_turn" } },
  );
  await expect(assistant.getByRole("button", { name: "Review Skill files", exact: true })).toHaveCount(2, { timeout: 15_000 });
  page.once("dialog", dialog => dialog.dismiss());
  await assistant.getByRole("button", { name: "Review Skill files", exact: true }).last().click();
  await expect(file).toHaveValue(/operator-specific condition/);
  expect(saves).toEqual([]); expect(writes).toEqual([]);
  await page.screenshot({ path: info.outputPath("skill-conversation-review.png"), fullPage: true });
  await page.getByRole("button", { name: "Save Skill version", exact: true }).click();
  await expect(page.getByText("Skill version saved. This is not a test result.", { exact: true })).toBeVisible();
  expect(saves).toHaveLength(1); expect(saves[0]).toContain("operator-specific condition");
  await page.getByRole("link", { name: "Try this version with an Agent", exact: true }).click();
  await openAgentConfiguration(page, "source");
  const config = JSON.parse(await page.getByRole("textbox", { name: "Agent JSON", exact: true }).inputValue());
  expect(config.skills).toEqual([{ type: "custom", skill_id: "skill-saved", version: "1" }]);
  expect(saves).toHaveLength(1); expect(writes).toEqual([]);
});
