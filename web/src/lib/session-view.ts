// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: URL selection projects Session views without granting commands.

export const SESSION_VIEWS = ["chat", "activity", "artifacts", "inputs", "integrations", "configuration", "usage"] as const;
export type SessionView = typeof SESSION_VIEWS[number];

/** Existing saved Trace/child links resolve into the one activity surface. */
export function sessionViewFromSearch(view: string | null, event: string | null): SessionView {
  if (event || view === "trace" || view === "collaboration") return "activity";
  return SESSION_VIEWS.includes(view as SessionView) ? view as SessionView : "chat";
}

/** Three tabs: Conversation (chat and inputs), Artifacts (outputs) and Trace
 * (activity, frozen configuration and integrations). Usage is the one side view. */
export function sessionPrimaryView(view: SessionView): "chat" | "activity" | "artifacts" {
  if (view === "artifacts") return "artifacts";
  if (view === "activity" || view === "configuration" || view === "integrations") return "activity";
  return "chat";
}

export function sessionViewSearch(search: URLSearchParams, next: SessionView): URLSearchParams {
  const params = new URLSearchParams(search);
  if (next === "chat") params.delete("view"); else params.set("view", next);
  if (next !== "activity") { params.delete("event"); params.delete("thread"); }
  return params;
}

export function sessionEventSearch(search: URLSearchParams, event: string | null): URLSearchParams {
  const params = sessionViewSearch(search, "activity");
  if (event) params.set("event", event); else params.delete("event");
  return params;
}

export function sessionThreadSearch(search: URLSearchParams, thread: string | null): URLSearchParams {
  const params = sessionViewSearch(search, "activity");
  params.delete("event");
  if (thread) params.set("thread", thread); else params.delete("thread");
  return params;
}
