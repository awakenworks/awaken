import { randomUUID } from "node:crypto";
import { describe, expect, it } from "vitest";
import { DefaultChatTransport, readUIMessageStream } from "ai";
import { HttpAgent } from "@ag-ui/client";
import { applicationSdkExample, llmGatewayExample, managedSdkExample, mcpClientExample, type ManagedSdkContext } from "./sdk-examples";
import { agentVersionFromQuery } from "./agent-versions";

// Shared test-only invocation receives this owner's ACTUAL rendered source;
// Console supplies DOM text to the same canonical support/official SDK seam.
const { executeManagedSource } = await import(new URL("../../test-support/managed-sdk-example.mjs", import.meta.url).href);
const AsyncFunction = Object.getPrototypeOf(async () => {}).constructor;

async function executeManagedModule(context: ManagedSdkContext, task?: string, positionals: readonly string[] = [],
  control: { env?: Record<string, string | undefined>; failure?: "create" | "send"; title?: string } = {}) {
  const calls: { method: string; path: string; headers: Headers; body: Record<string, unknown> }[] = [];
  const receipt = "receipt-rendered-input";
  const processed_at = "2026-01-01T00:00:00Z";
  const fakeFetch: typeof globalThis.fetch = async (input, init) => {
    const request = new Request(input, init);
    const path = new URL(request.url).pathname;
    const body = request.body ? await request.json() : {};
    calls.push({ method: request.method, path, headers: request.headers, body });
    if ((control.failure === "create" && path === "/v1/sessions")
      || (control.failure === "send" && request.method === "POST" && path.endsWith("/events"))) {
      return Response.json({ error: { type: "api_error", message: "Controlled unconfirmed write" } }, { status: 503 });
    }
    if (request.method === "POST" && path === "/v1/sessions") {
      return Response.json({ id: "session-rendered", agent: body.agent, environment_id: body.environment_id, status: "idle" });
    }
    if (request.method === "POST" && path === "/v1/sessions/session-rendered/events") {
      return Response.json({ data: [{ id: receipt, processed_at, type: "user.message" }] });
    }
    if (request.method === "GET" && path === "/v1/sessions/session-rendered/events") {
      return Response.json({ has_more: false, data: [
        { id: "old-answer", processed_at, type: "agent.message", content: [{ type: "text", text: "OLD ANSWER" }] },
        { id: "old-idle", processed_at, type: "session.status_idle", stop_reason: { type: "end_turn" } },
        { id: receipt, processed_at, type: "user.message" },
        { id: "current-answer", processed_at, type: "agent.message", content: [{ type: "text", text: "CURRENT ANSWER" }] },
        { id: "current-idle", processed_at, type: "session.status_idle", stop_reason: { type: "end_turn" } },
      ] });
    }
    throw new Error(`Unexpected controlled SDK request: ${request.method} ${path}`);
  };
  const source = managedSdkExample(context);
  const env: Record<string, string | undefined> = { ...(control.env ?? { AWAKEN_BASE_URL: "https://agents.example.test", AWAKEN_API_KEY: "inert-backend-key" }) }; // awaken-allow(secret): inert SDK fixture credential
  if (task !== undefined) env.AWAKEN_TEST_TASK = task;
  if (control.title !== undefined) env.AWAKEN_SESSION_TITLE = control.title;
  const result = await executeManagedSource(source, { env, fetch: fakeFetch, positionals, timeoutMs: 3000 });
  return { source, calls, outputs: result.outputs, errors: result.errors, constructed: result.constructed, exitCode: result.exitCode };
}

describe("executable first-call examples", () => {
  it("uses the actual dependency bindings and restores CLI inputs after failure", async () => {
    // DT-IMPORT: changed relative dependency -> reject before HTTP, never a
    // hidden replacement template. DT-LIFETIME: parser failure/unknown write
    // -> original argv, timeout, exit code and console are restored in finally.
    const argv = process.argv, timeout = process.env.AWAKEN_TIMEOUT_MS, code = process.exitCode;
    const log = console.log, error = console.error;
    const displayed = managedSdkExample();
    for (const source of [displayed.replace("'./support.mjs'", "'./unreviewed.mjs'"),
      displayed.replace(/^import \{.*support\.mjs['"];\n/m, "")]) {
      await expect(executeManagedSource(source,
        { env: {}, fetch: async () => { throw new Error("unexpected HTTP"); } })).rejects.toThrow("actual SDK and support imports");
    }
    const failed = await executeManagedModule({ agentId: "reviewer", environmentId: "local" }, undefined,
      ["--history"]);
    expect(failed.exitCode).toBe(1);
    expect(failed.calls).toEqual([]);
    expect(process.argv).toBe(argv);
    expect(process.env.AWAKEN_TIMEOUT_MS).toBe(timeout);
    expect(process.exitCode).toBe(code);
    expect(console.log).toBe(log); expect(console.error).toBe(error);
  });

  for (const protocol of ["managed", "ai-sdk", "ag-ui"] as const) {
    it.each([
      { noLogin: false, env: { AWAKEN_API_KEY: "inert-backend-key" }, missing: "AWAKEN_BASE_URL" }, // awaken-allow(secret): inert backend fixture
      { noLogin: true, env: {}, missing: "AWAKEN_BASE_URL" },
      { noLogin: false, env: { AWAKEN_BASE_URL: "https://agents.example.test", ANTHROPIC_API_KEY: "inert-provider-key" }, missing: "AWAKEN_API_KEY" }, // awaken-allow(secret): inert ambient-provider sentinel
    ])(`${protocol} rejects missing $missing before constructing a client`, async ({ noLogin, env, missing }) => {
      // DT-SDK-CONFIG C1/C3 missing explicit Awaken URL, including no-login;
      // C2 missing backend key with provider sentinel -> the SAME canonical
      // setup guard, zero actual SDK construction/HTTP and no provider default.
      if (protocol === "managed") {
        const result = await executeManagedModule({ noLogin }, undefined, [], { env });
        expect(result.exitCode).toBe(1); // actual CLI module catches and reports
        expect(JSON.stringify(result.errors)).toContain(`Set ${missing}`);
        expect(result.constructed).toBe(0);
        expect(result.calls).toEqual([]);
      } else {
        let fetched = 0;
        const source = applicationSdkExample(protocol, { noLogin });
        expect(source).not.toContain("@anthropic-ai/sdk");
        expect(source).not.toContain("./support.mjs");
        const run = new AsyncFunction("randomUUID", "DefaultChatTransport", "readUIMessageStream", "HttpAgent", "fetch", "process", "console",
          source.replace(/^import .*;\n/gm, ""));
        await expect(run(randomUUID, DefaultChatTransport, readUIMessageStream, HttpAgent, async () => {
          fetched++;
          throw new Error("Unexpected HTTP");
        }, { env, on() {} }, { log() {} })).rejects.toThrow(`Set ${missing}`);
        expect(fetched).toBe(0);
      }
    });
  }

  it.each(["create", "send"] as const)("does not repeat an unconfirmed %s and preserves an acknowledged Session link", async failure => {
    // DT-SDK-WRITE W1 create503 -> one actual attempt, no invented Session or
    // send. W2 create ACK + send503 -> one send and original link already
    // visible. The actual raw module catches to exit1/HTTP503, retaining ACK
    // context. The fixture DOES NOT override maxRetries: production setup owns0.
    const result = await executeManagedModule({ agentId: "reviewer", agentVersion: 7, environmentId: "local" }, undefined, [], { failure });
    expect(result.exitCode).toBe(1);
    expect(JSON.stringify(result.errors)).toContain("HTTP 503");
    expect(result.calls.filter(call => call.path === "/v1/sessions")).toHaveLength(1);
    expect(result.calls.filter(call => call.path.endsWith("/events"))).toHaveLength(failure === "send" ? 1 : 0);
    if (failure === "send") expect(JSON.stringify(result.outputs)).toContain("https://agents.example.test/w/default/sessions/session-rendered");
    else expect(result.outputs).toEqual([]);
  });

  it.each([
    { task: undefined, title: undefined },
    { task: "Check this hotel claim: USD 210 for one night.", title: undefined },
    { task: undefined, title: "Hotel expense policy check" },
    { task: "Check this hotel claim: USD 210 for one night.", title: "Hotel expense policy check" },
  ])("Managed SDK preserves explicit task and title $title", async ({ task, title }) => {
    // DT-TASK: T1 absent sample -> neutral capability question; T2 supplied
    // environment sample -> exact business text; T3 real CLI positionals ->
    // those words take precedence over either sample. The actual displayed
    // raw program/parser/setup/observe and installed SDK own every step.
    // DT-TITLE: independent absent/explicit title -> neutral/exact metadata,
    // never task-derived. All four combinations keep the same three requests.
    const context = { agentId: "expense-reviewer", agentVersion: 7, environmentId: "local" };
    const result = await executeManagedModule(context, task, [], { title });
    expect(result.exitCode, JSON.stringify(result.errors)).toBeUndefined();
    expect(result.calls).toHaveLength(3); // create + send + committed receipt observation
    expect(result.calls[0].body).toMatchObject({ agent: { id: "expense-reviewer", type: "agent", version: 7 }, environment_id: "local", title: title ?? "SDK integration task" });
    expect(result.calls[1]).toMatchObject({ method: "POST", path: "/v1/sessions/session-rendered/events", body: {
      events: [{ type: "user.message", content: [{ type: "text", text: task ?? "Explain what you can help me with." }] }],
    } });
    expect(result.calls[2]).toMatchObject({ method: "GET", path: "/v1/sessions/session-rendered/events" });
    expect(JSON.stringify(result.outputs)).toContain("receipt=receipt-rendered-input");
    const explicit = await executeManagedModule(context, task, ["Use", "this", "explicit", "CLI", "task."], { title });
    expect(explicit.exitCode, JSON.stringify(explicit.errors)).toBeUndefined();
    expect(explicit.calls[1].body.events).toEqual([{ type: "user.message", content: [{ type: "text", text: "Use this explicit CLI task." }] }]);
  });

  // Causes: exact publication/env; protocol; first request accepted/401/503.
  // Effects: POST /v1/sessions creates one standard user-blind Managed Session
  // with Idempotency-Key and POST /v1/awaken/sessions/:id/tokens mints a narrow
  // token bound to that Session/Thread without importing @anthropic-ai/sdk;
  // official transport consumes the answer. 401 alone renews via
  // POST /v1/awaken/sessions/:id/tokens (never re-creating the Session) and
  // replays the original payload; 503 never retries.
  for (const protocol of ["ai-sdk", "ag-ui"] as const) {
    it.each([200, 401, 503])(`${protocol} executes with the installed clients after HTTP %s`, async status => {
      const calls: { path: string; headers: Headers; body: Record<string, unknown> }[] = [];
      let runs = 0, grants = 0;
      const fakeFetch = async (input: RequestInfo | URL, init?: RequestInit) => {
        const request = new Request(input, init);
        const body = request.body ? await request.json() : {};
        const path = new URL(request.url).pathname;
        calls.push({ path, headers: request.headers, body });
        if (path === "/v1/sessions") {
          return Response.json({
            id: "session-exact",
            type: "session",
            agent: { id: "reviewer", type: "agent", version: 7 },
            environment_id: "env/test",
            status: "idle",
          });
        }
        if (path === "/v1/awaken/sessions/session-exact/tokens") {
          grants++;
          const tid = String(body.external_thread_id);
          return Response.json({
            id: `tok_${grants}`,
            access_token: `inert-grant-${grants}`, // awaken-allow(secret): inert controlled transport grant
            expires_at: "2099-01-01T00:00:00Z",
            session_id: "session-exact",
            external_thread_id: tid,
            endpoints: {
              ai_sdk: `/v1/ai-sdk/threads/${encodeURIComponent(tid)}/runs`,
              ag_ui: "/v1/ag-ui",
              ai_sdk_messages: `/v1/ai-sdk/threads/${encodeURIComponent(tid)}/messages`,
            },
          });
        }
        runs++;
        if (runs === 1 && status !== 200) return new Response("Controlled refusal", { status });
        const events = protocol === "ai-sdk" ? [
          { type: "start", messageId: "answer" }, { type: "text-start", id: "text" },
          { type: "text-delta", id: "text", delta: "One useful answer." }, { type: "text-end", id: "text" }, { type: "finish" },
        ] : [
          { type: "RUN_STARTED", threadId: body.threadId, runId: body.runId },
          { type: "TEXT_MESSAGE_START", messageId: "answer", role: "assistant" },
          { type: "TEXT_MESSAGE_CONTENT", messageId: "answer", delta: "One useful answer." },
          { type: "TEXT_MESSAGE_END", messageId: "answer" }, { type: "RUN_FINISHED", threadId: body.threadId, runId: body.runId },
        ];
        return new Response(events.map(event => `data: ${JSON.stringify(event)}\n\n`).join("") + (protocol === "ai-sdk" ? "data: [DONE]\n\n" : ""), {
          headers: { "content-type": "text/event-stream", ...(protocol === "ai-sdk" ? { "x-vercel-ai-ui-message-stream": "v1" } : {}) },
        });
      };
      const logs: unknown[][] = [];
      const source = applicationSdkExample(protocol, { agentId: "reviewer", agentVersion: 7, environmentId: "env/test", workspaceId: "team space" });
      expect(source).not.toContain("/v1/awaken/client-tokens");
      expect(source).not.toContain("/v1/awaken/client-sessions");
      const run = new AsyncFunction("randomUUID", "DefaultChatTransport", "readUIMessageStream", "HttpAgent", "fetch", "process", "console",
        source.replace(/^import .*;\n/gm, ""));
      const execution = run(randomUUID, DefaultChatTransport, readUIMessageStream, HttpAgent, fakeFetch,
        { env: { AWAKEN_BASE_URL: "https://agents.example.test", AWAKEN_API_KEY: "inert-backend-key" }, on() {} }, // awaken-allow(secret): inert SDK fixture credential
        { log: (...values: unknown[]) => logs.push(values), error() {} });
      if (status === 503) await expect(execution).rejects.toThrow(); else await execution;
      expect(calls.filter(call => call.path === "/v1/awaken/client-sessions")).toHaveLength(0);
      expect(calls.filter(call => call.path === "/v1/awaken/client-tokens")).toHaveLength(0);
      const creates = calls.filter(call => call.path === "/v1/sessions");
      const mints = calls.filter(call => call.path === "/v1/awaken/sessions/session-exact/tokens");
      expect(creates).toHaveLength(1);
      expect(mints).toHaveLength(status === 401 ? 2 : 1);
      expect(creates[0].headers.get("authorization")).toBe("Bearer inert-backend-key");
      expect(creates[0].headers.get("anthropic-beta")).toBe("managed-agents-2026-04-01");
      expect(creates[0].headers.get("idempotency-key")).toBeTruthy();
      expect(creates[0].body).toMatchObject({
        agent: { id: "reviewer", type: "agent", version: 7 },
        environment_id: "env/test",
      });
      for (const field of ["owner", "authority_id", "application_scope", "actor_key", "thread_namespace"]) {
        expect(creates[0].body).not.toHaveProperty(field);
      }
      expect(mints[0].body).toMatchObject({
        protocols: [protocol],
        operations: ["thread.run", "thread.messages.read"],
        expires_in_seconds: 300,
      });
      if (status === 401) {
        // Renewal MUST call /v1/awaken/sessions/:id/tokens and NEVER create a second Session.
        expect(mints[1].body).toMatchObject({
          external_thread_id: mints[0].body.external_thread_id,
          protocols: [protocol],
          operations: ["thread.run", "thread.messages.read"],
          expires_in_seconds: 300,
        });
        expect(mints[1].headers.get("idempotency-key")).toBeNull();
      }
      const operations = calls.filter(call => call.path !== "/v1/sessions" && !call.path.startsWith("/v1/awaken/sessions/"));
      expect(operations).toHaveLength(status === 401 ? 2 : 1);
      expect(operations.every(call => !call.headers.get("authorization")?.includes("backend-key"))).toBe(true);
      if (status === 401) expect(operations[1].body).toEqual(operations[0].body);
      if (status !== 503) expect(JSON.stringify(logs)).toContain("One useful answer.");
      expect(JSON.stringify(logs)).toContain("/w/team%20space/sessions/session-exact");
    });
  }

  it("llm-gateway example calls stateless POST /v1/messages without beta header", async () => {
    const source = llmGatewayExample();
    expect(source).toContain("new Anthropic");
    expect(source).toContain("client.messages.create");
    expect(source).not.toContain("client.beta");
    expect(source).not.toContain("betas:");
    expect(source).not.toContain("/v1/awaken/client-tokens");
    const calls: { path: string; body: Record<string, unknown>; beta: string | null }[] = [];
    const logs: unknown[][] = [];
    class FakeAnthropic {
      constructor(public opts: Record<string, unknown>) {}
      messages = {
        create: async (body: Record<string, unknown>) => {
          calls.push({ path: "/v1/messages", body, beta: null });
          return { content: [{ type: "text", text: "Gateway reply OK" }] };
        },
      };
    }
    const run = new AsyncFunction("Anthropic", "process", "console", source.replace(/^import .*;\n/gm, ""));
    await run(
      FakeAnthropic,
      { env: { AWAKEN_BASE_URL: "https://agents.example.test", AWAKEN_API_KEY: "inert-key", AWAKEN_MODEL_ID: "deepseek-chat" } }, // awaken-allow(secret): inert SDK fixture credential
      { log: (...v: unknown[]) => logs.push(v) },
    );
    expect(calls).toHaveLength(1);
    expect(calls[0].body).toMatchObject({ model: "deepseek-chat", max_tokens: 256 });
    expect(JSON.stringify(logs)).toContain("Gateway reply OK");
  });

  it.each(["0", "-1", "1.2", "01", "NaN", "9007199254740993", "", null])("refuses unsafe URL version %s", raw => {
    // DT-VERSION: malformed/unsafe coordinate -> absent, never rounding or
    // falling back to a different publication. The UI retains the raw value.
    expect(agentVersionFromQuery(raw)).toBeUndefined();
  });

  it("keeps exact safe coordinates and rejects impossible personalized examples", () => {
    expect(agentVersionFromQuery("7")).toBe(7);
    expect(managedSdkExample({ agentId: "reviewer", agentVersion: 7 })).toContain('agent: {"id":"reviewer","type":"agent","version":7}');
    expect(() => managedSdkExample({ agentVersion: 7 })).toThrow("exact published");
    expect(() => managedSdkExample({ agentId: "reviewer", agentVersion: 1.5 })).toThrow("exact published");
    // Dedicated MCP discovery has a different issuer and never implies Session
    // creation or tool-operation verification.
    expect(mcpClientExample()).toContain("AWAKEN_MCP_TOKEN");
    expect(mcpClientExample()).not.toContain("AWAKEN_API_KEY");
    expect(mcpClientExample()).not.toContain("sessions.create");
  });
  it("personalizes the one Managed SDK template without changing its credential boundary", async () => {
    // Cause/effect decision table: R1 absent context -> environment-variable
    // placeholders; R2 Session Agent + Environment + Workspace -> safely
    // quoted exact coordinates and an encoded Console path. Both rules retain
    // backend-only API key/base URL variables and the same SDK lifecycle.
    // R3 execute every non-import statement of the ACTUAL displayed raw module
    // with its real canonical imports and installed official SDK. Original
    // create/send/list methods, exact version/env/beta, original receipt cut,
    // Console path and key boundary are observed, not inferred from a string.
    const result = await executeManagedModule({
      agentId: 'reviewer "one"',
      agentVersion: 7,
      environmentId: "env/one",
      workspaceId: "team space",
    });
    const contextual = result.source;
    expect(contextual).toContain(JSON.stringify('reviewer "one"'));
    expect(contextual).toContain('environmentId: "env/one"');
    expect(contextual).toContain('managedConsolePath(session.id, "team space")');
    expect(contextual).toContain("const serviceKey = process.env.AWAKEN_API_KEY");
    expect(contextual).toContain("const baseURL = process.env.AWAKEN_BASE_URL");
    expect(contextual).not.toContain("AWAKEN_AGENT_ID");
    expect(contextual).not.toContain("AWAKEN_ENVIRONMENT_ID");
    expect(result.exitCode, JSON.stringify(result.errors)).toBeUndefined();
    expect(result.errors).toEqual([]);
    expect(result.calls.map(call => `${call.method} ${call.path}`)).toEqual([
      "POST /v1/sessions", "POST /v1/sessions/session-rendered/events", "GET /v1/sessions/session-rendered/events",
    ]);
    expect(result.calls[0].body).toMatchObject({
      agent: { id: 'reviewer "one"', type: "agent", version: 7 }, environment_id: "env/one",
    });
    for (const call of result.calls) {
      expect(call.headers.get("anthropic-beta")).toContain("managed-agents-2026-04-01");
      const observedKey = call.headers.get("x-api-key") ?? call.headers.get("authorization")?.replace(/^Bearer /, "");
      expect(observedKey).toBe("inert-backend-key");
    }
    expect(result.calls[1].body.events).toEqual([{ type: "user.message", content: [{ type: "text", text: "Explain what you can help me with." }] }]);
    const output = JSON.stringify(result.outputs);
    expect(output).toContain("receipt=receipt-rendered-input");
    expect(output).toContain("CURRENT ANSWER");
    expect(output).not.toContain("OLD ANSWER");
    expect(output).toContain("status=end_turn");
    expect(output).toContain("/w/team%20space/sessions/session-rendered");
  });

  it("supplies an SDK placeholder only for explicit local no-login discovery", async () => {
    // DT-SDKKEY S1 discovered no-login -> SDK constructor still receives a
    // non-secret placeholder, no required nonexistent Key. S2 absent/false
    // discovery -> normal backend environment credential, never a fallback
    // that could silently bypass authenticated deployment requirements.
    expect(managedSdkExample({ noLogin: true })).toContain('const serviceKey = "local-no-login"'); // awaken-allow(secret): explicit no-login SDK placeholder, not a credential
    expect(managedSdkExample()).toContain("const serviceKey = process.env.AWAKEN_API_KEY");
    expect(managedSdkExample({ noLogin: false })).not.toContain("local-no-login");
    // S3 both real modules execute through their actual imports and official
    // SDK, with the observed header matching that chosen boundary. Controlled
    // HTTP execution is not a live Provider or Hosted credential qualification.
    for (const noLogin of [false, true]) {
      const result = await executeManagedModule({ agentId: "reviewer", environmentId: "env/test", noLogin });
      expect(result.exitCode, JSON.stringify(result.errors)).toBeUndefined();
      expect(result.calls).toHaveLength(3);
      expect(result.calls.every(call => (call.headers.get("x-api-key") ?? call.headers.get("authorization")?.replace(/^Bearer /, "")) === (noLogin ? "local-no-login" : "inert-backend-key"))).toBe(true);
    }
  });

});
