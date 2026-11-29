import { expect, type APIRequestContext, type Page } from "@playwright/test";

export function logicalApiPath(url: string): string {
  return new URL(url).pathname.replace(/^\/v1\/workspaces\/[^/]+/, "/v1");
}

export function isApiRequest(url: string, path: string): boolean {
  return logicalApiPath(url) === path;
}

export async function workspaceId(request: APIRequestContext): Promise<string> {
  const response = await request.get("/v1/config/workspace-context");
  expect(response.ok(), await response.text()).toBe(true);
  const context = await response.json() as { workspace_id: string };
  return context.workspace_id;
}

export async function workspaceApiPath(request: APIRequestContext, path: string): Promise<string> {
  return path.replace(/^\/v1/, `/v1/workspaces/${encodeURIComponent(await workspaceId(request))}`);
}

export async function navigateAppPath(page: Page, path: string) {
  // Model an in-app browser-history transition with the router's real index;
  // the existing unsaved guard still owns confirmation and replay.
  await page.evaluate((destination) => {
    const state = { ...history.state, idx: (history.state?.idx ?? 0) + 1 };
    history.pushState(state, "", destination);
    window.dispatchEvent(new PopStateEvent("popstate", { state }));
  }, path);
}
