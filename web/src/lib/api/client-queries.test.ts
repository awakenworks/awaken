import { afterEach, describe, expect, it, vi } from "vitest";
import { QueryClient } from "@tanstack/react-query";
import { api, agentConfigQuery, agentResourcesQuery, filesQuery, memoryEntriesQuery, setResolvedWorkspace, skillsQuery } from "./client";

describe("canonical Agent configuration observation", () => {
  it("shares the complete Skill catalog only within its frozen Workspace", async () => {
    // DT-SKILL-CACHE: same resolved Workspace + two consumers -> one pending
    // read and cache entry; navigation before execution -> original path stays
    // frozen; equal Skill ids in another Workspace -> distinct data/cache.
    vi.stubGlobal("location", { pathname: "/w/team-a/skills" });
    const first = skillsQuery(), picker = skillsQuery();
    vi.stubGlobal("location", { pathname: "/w/team-b/skills" });
    const second = skillsQuery();
    const fetch = vi.fn().mockImplementation(async path => Response.json({
      data: [{ id: "same-skill", display_title: String(path).includes("team-a") ? "A Skill" : "B Skill" }], has_more: false,
    }));
    vi.stubGlobal("fetch", fetch);
    const client = new QueryClient();
    try {
      const [catalog, choice] = await Promise.all([client.fetchQuery(first), client.fetchQuery(picker)]);
      expect(catalog).toEqual(choice); expect(catalog.data[0].display_title).toBe("A Skill");
      expect(fetch).toHaveBeenCalledOnce();
      expect((await client.fetchQuery(second)).data[0].display_title).toBe("B Skill");
      expect(first.queryKey).not.toEqual(second.queryKey);
      expect(fetch.mock.calls.map(([path]) => path)).toEqual(["/v1/workspaces/team-a/skills", "/v1/workspaces/team-b/skills"]);
    } finally { client.clear(); }
  });
  it("shares complete Memory content across editor and comparison without crossing Workspaces", async () => {
    // DT-MEMORY: editor+comparison at A -> same scoped query and all pages;
    // a route switch before execution -> still A; equal store id at B ->
    // independent cache. A second-page error is covered by getAll's atomic
    // refusal rules below, rather than accepting a prefix as no changes.
    vi.stubGlobal("location", { pathname: "/w/team-a/memory" });
    const editor = memoryEntriesQuery("same-store"), comparison = memoryEntriesQuery("same-store");
    vi.stubGlobal("location", { pathname: "/w/team-b/memory" });
    const other = memoryEntriesQuery("same-store");
    const fetch = vi.fn().mockImplementation(async path => Response.json({
      data: [{ id: String(path).includes("team-b") ? "B" : String(path).includes("page=") ? "A2" : "A1" }],
      next_page: String(path).includes("team-a") && !String(path).includes("page=") ? "next" : null,
    }));
    vi.stubGlobal("fetch", fetch);
    const client = new QueryClient();
    try {
      const [a, b] = await Promise.all([client.fetchQuery(editor), client.fetchQuery(comparison)]);
      expect(a).toEqual(b); expect(a.data.map(row => row.id)).toEqual(["A1", "A2"]); expect(fetch).toHaveBeenCalledTimes(2);
      expect((await client.fetchQuery(other)).data.map(row => row.id)).toEqual(["B"]);
      expect(editor.queryKey).not.toEqual(other.queryKey);
    } finally { client.clear(); }
  });
  it.each(["get", "post", "del"] as const)("forwards cancellation for %s through the existing HTTP boundary", async (method) => {
    // DT-HTTP-SIGNAL S1 caller provides a signal -> the same fetch/auth/beta
    // boundary receives it; S2 no signal -> existing calls remain unchanged.
    // No retry, alternate credential, or token-expiry policy is introduced.
    const signal = new AbortController().signal;
    const fetch = vi.fn().mockResolvedValue(new Response("{}", { headers: { "content-type": "application/json" } }));
    vi.stubGlobal("fetch", fetch);
    if (method === "post") await api.post("/v1/config/iam/tokens", {}, undefined, signal);
    else await api[method]("/v1/config/iam/tokens", signal);
    expect(fetch.mock.calls[0][1].signal).toBe(signal);
  });
  afterEach(() => { vi.unstubAllGlobals(); setResolvedWorkspace(""); });
  it.each(["route", "resolved", "standalone"])("freezes the %s path and shares one pending read", async (scope) => {
    // Causes: explicit route/resolved default/no trusted scope; multiple card,
    // editor and review observations; navigation before query execution.
    // DT-Q1 route wins; Q2 resolved default; Q3 standalone flat API. Every row
    // freezes its path and one cache key before async work; three observations
    // coalesce, and a later route cannot redirect the earlier read to another
    // Workspace. This does not create an authorization or configuration store.
    vi.stubGlobal("location", { pathname: scope === "route" ? "/w/team-a/agents/reviewer" : "/w/default/agents/new" });
    setResolvedWorkspace(scope === "standalone" ? "" : "resolved-a");
    const display = scope === "route" ? "team-a" : "default";
    const queries = Array.from({ length: 3 }, () => agentConfigQuery(display, "reviewer/one"));
    vi.stubGlobal("location", { pathname: "/w/team-b/agents/another" });
    const fetch = vi.fn().mockResolvedValue(new Response(JSON.stringify({ id: "reviewer/one", name: "Reviewer", published: false }), { headers: { "content-type": "application/json" } }));
    vi.stubGlobal("fetch", fetch);
    const client = new QueryClient();
    try {
      const values = await Promise.all(queries.map((query) => client.fetchQuery(query)));
      expect(values.map((value) => value.id)).toEqual(["reviewer/one", "reviewer/one", "reviewer/one"]);
      expect(fetch).toHaveBeenCalledOnce();
      expect(fetch.mock.calls[0][0]).toBe(`${scope === "route" ? "/v1/workspaces/team-a" : scope === "resolved" ? "/v1/workspaces/resolved-a" : "/v1"}/config/agents/reviewer%2Fone`);
      expect(queries.map((query) => query.queryKey)).toEqual(Array.from({ length: 3 }, () => ["config-agent", display, "reviewer/one"]));
    } finally { client.clear(); }
  });
  it("isolates resource bindings for equal Agent ids in different Workspaces", async () => {
    // DT-Q4 resource identity is (Workspace, Agent), never Agent alone. The
    // original query and invalidation share one key and frozen request path.
    vi.stubGlobal("location", { pathname: "/w/team-a/agents/reviewer" });
    const first = agentResourcesQuery("team-a", "reviewer");
    vi.stubGlobal("location", { pathname: "/w/team-b/agents/reviewer" });
    const second = agentResourcesQuery("team-b", "reviewer");
    const fetch = vi.fn().mockImplementation(async () => new Response(JSON.stringify({ agent_id: "reviewer", inputs: [], revision: 0 }), { headers: { "content-type": "application/json" } }));
    vi.stubGlobal("fetch", fetch);
    await first.queryFn(); await second.queryFn();
    expect(first.queryKey).toEqual(["agent-resources", "team-a", "reviewer"]);
    expect(second.queryKey).toEqual(["agent-resources", "team-b", "reviewer"]);
    expect(fetch.mock.calls.map(([path]) => path)).toEqual(["/v1/workspaces/team-a/config/agents/reviewer/resources", "/v1/workspaces/team-b/config/agents/reviewer/resources"]);
  });
});


it("reads every Files page through its own cursor dialect and freezes Workspace scope", async () => {
  // DT-FILES C1 complete pages -> all files in one scoped cache; C2 route
  // switches before execution -> original path; C3 missing/cyclic cursor or
  // failed continuation -> refuse, never publish a prefix as complete.
  vi.stubGlobal("location", { pathname: "/w/team-a/files" });
  const query = filesQuery();
  vi.stubGlobal("location", { pathname: "/w/team-b/files" });
  const fetch = vi.fn().mockImplementation(async path => Response.json(String(path).includes("after_id=")
    ? { data: [{ id: "f2" }], has_more: false, last_id: "f2" }
    : { data: [{ id: "f1" }], has_more: true, last_id: "f1" }));
  vi.stubGlobal("fetch", fetch);
  try {
    expect((await query.queryFn()).map(file => file.id)).toEqual(["f1", "f2"]);
    expect(fetch.mock.calls.map(([path]) => path)).toEqual(["/v1/workspaces/team-a/files?limit=100", "/v1/workspaces/team-a/files?limit=100&after_id=f1"]);
    for (const last_id of [undefined, "loop"]) {
      fetch.mockImplementation(async () => Response.json({ data: [], has_more: true, last_id }));
      await expect(query.queryFn()).rejects.toThrow("file list could not be loaded completely");
    }
    fetch.mockImplementation(async path => String(path).includes("after_id=") ? Response.json({ error: { message: "later failed" } }, { status: 503 }) : Response.json({ data: [{ id: "f1" }], has_more: true, last_id: "f1" }));
    await expect(query.queryFn()).rejects.toThrow();
  } finally { vi.unstubAllGlobals(); }
});


it("keeps one original multipart File operation identity across an explicit replay", async () => {
  // DT-UPLOAD same immutable File+key -> same auth/beta/header and bytes;
  // another human File selection gets another scope. The server owns logical
  // File replay; transport uncertainty does not allocate a replacement here.
  const fetch = vi.fn().mockImplementation(async () => Response.json({ id: "original-file" }));
  vi.stubGlobal("fetch", fetch);
  try {
    const file = new File(["same bytes"], "note.txt", { type: "text/plain" });
    for (let n = 0; n < 2; n++) await api.upload("/v1/files", file, undefined, { "idempotency-key": "original-operation" });
    expect(fetch.mock.calls.map(([, options]) => options.headers["idempotency-key"])).toEqual(["original-operation", "original-operation"]);
    expect(fetch.mock.calls.map(([, options]) => options.body.get("file").name)).toEqual(["note.txt", "note.txt"]);
  } finally { vi.unstubAllGlobals(); }
});

it("keeps an artifact scope on every original Files cursor page", async () => {
  // DT-FILES-SCOPE: scoped first page + has_more -> same scope/limit on next;
  // last page -> complete list. No unscoped replacement or partial result.
  const fetch = vi.fn().mockImplementation(async path => Response.json(String(path).includes("after_id=")
    ? { data: [{ id: "b" }], has_more: false }
    : { data: [{ id: "a" }], has_more: true, last_id: "a" }));
  vi.stubGlobal("fetch", fetch);
  try {
    expect((await filesQuery("/v1/workspaces/team/files?scope_id=session-one").queryFn()).map(file => file.id)).toEqual(["a", "b"]);
    for (const [path] of fetch.mock.calls) expect(new URL(path, "http://local").searchParams.get("scope_id")).toBe("session-one");
    expect(new URL(fetch.mock.calls[1][0], "http://local").searchParams.get("after_id")).toBe("a");
  } finally { vi.unstubAllGlobals(); }
});
