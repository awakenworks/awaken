import { beforeEach, describe, expect, it, vi } from "vitest";
import { applicationProtocolFetch, issueApplicationAccessToken, type IssuedApplicationAccessToken } from "./client";
import { applicationProtocolAccessRequest, createApplicationProtocolAccess } from "./application-protocol";

vi.mock("./client", async original => ({
  ...await original<typeof import("./client")>(),
  applicationProtocolFetch: vi.fn(), issueApplicationAccessToken: vi.fn(),
}));

const binding = { agentId: "reviewer", sessionId: "session-original", threadId: "app/thread original" };
const grant = (access_token = "inert-application-grant", expires_at = "2099-01-01T00:00:00Z"): IssuedApplicationAccessToken => ({ // awaken-allow(secret): inert test capability
  id: "grant", object: "application_access_token", token_type: "Bearer", access_token, expires_at,
  protocols: ["ai-sdk", "ag-ui"], operations: ["thread.run", "thread.messages.read"],
});
beforeEach(() => {
  vi.mocked(applicationProtocolFetch).mockReset().mockResolvedValue(new Response("{}"));
  vi.mocked(issueApplicationAccessToken).mockReset().mockResolvedValue(grant("renewed-inert-grant"));
});

describe("one Session-bound application capability", () => {
  // Cause graph: C1 fresh/expired/refused grant; C2 safe reusable request body;
  // C3 concurrent callers; C4 exact original Session/Thread. A1 fresh -> direct;
  // A2 expired or 401 + C2 -> one renewal, same request/binding; A3 +C3 -> share
  // renewal; A4 403/5xx/network/unsafe body -> no replay; A5 malformed grant ->
  // no protocol dispatch. No row creates a Session or a credential store.
  it.each(["ai-sdk", "ag-ui"])("A1 uses the same original grant for %s without minting", async protocol => {
    const access = createApplicationProtocolAccess(binding, grant());
    const path = `/v1/${protocol}/threads/thread/messages`;
    await access.request(path);
    expect(applicationProtocolFetch).toHaveBeenCalledExactlyOnceWith("inert-application-grant", path, {});
    expect(issueApplicationAccessToken).not.toHaveBeenCalled();
  });

  it("A2/A3 renews an expired grant once for concurrent clients without changing their binding", async () => {
    let finish!: (value: IssuedApplicationAccessToken) => void;
    vi.mocked(issueApplicationAccessToken).mockImplementation(() => new Promise(resolve => { finish = resolve; }));
    const original = { ...binding };
    const access = createApplicationProtocolAccess(original, grant("expired-inert-grant", "2000-01-01T00:00:00Z"));
    original.sessionId = "later-selection";
    const first = access.request("/v1/ai-sdk/threads/thread/messages");
    const second = access.request("/v1/ag-ui/threads/thread/messages");
    expect(issueApplicationAccessToken).toHaveBeenCalledExactlyOnceWith(applicationProtocolAccessRequest(binding.threadId, binding.sessionId));
    expect(applicationProtocolFetch).not.toHaveBeenCalled();
    finish(grant("renewed-inert-grant"));
    await Promise.all([first, second]);
    expect(applicationProtocolFetch).toHaveBeenCalledTimes(2);
    expect(vi.mocked(applicationProtocolFetch).mock.calls.every(([token]) => token === "renewed-inert-grant")).toBe(true);
    expect(access.sessionId).toBe(binding.sessionId);
  });

  it("A2 replays only an authentication refusal with the exact original JSON body", async () => {
    vi.mocked(applicationProtocolFetch).mockResolvedValueOnce(new Response(null, { status: 401 }))
      .mockResolvedValueOnce(new Response("accepted"));
    const access = createApplicationProtocolAccess(binding, grant());
    const input = { method: "POST", body: JSON.stringify({ messages: [{ id: "original-input", role: "user", parts: [{ type: "text", text: "Read one record" }] }] }) };
    await access.request("/v1/ai-sdk/threads/thread/runs", input);
    expect(vi.mocked(applicationProtocolFetch).mock.calls.map(([, path, request]) => [path, request])).toEqual([
      ["/v1/ai-sdk/threads/thread/runs", input], ["/v1/ai-sdk/threads/thread/runs", input],
    ]);
    expect(issueApplicationAccessToken).toHaveBeenCalledTimes(1);
  });

  it.each([403, 409, 500, 503])("A4 never retries HTTP %s as a new model request", async status => {
    vi.mocked(applicationProtocolFetch).mockResolvedValue(new Response(null, { status }));
    const access = createApplicationProtocolAccess(binding, grant());
    expect((await access.request("/v1/ai-sdk/chat", { method: "POST", body: "{}" })).status).toBe(status);
    expect(applicationProtocolFetch).toHaveBeenCalledTimes(1);
    expect(issueApplicationAccessToken).not.toHaveBeenCalled();
  });

  it("A4 retains an unknown network outcome without issuing or replaying anything", async () => {
    vi.mocked(applicationProtocolFetch).mockRejectedValue(new Error("response lost"));
    await expect(createApplicationProtocolAccess(binding, grant()).request("/v1/ai-sdk/chat", { method: "POST", body: "{}" })).rejects.toThrow("response lost");
    expect(applicationProtocolFetch).toHaveBeenCalledTimes(1);
    expect(issueApplicationAccessToken).not.toHaveBeenCalled();
  });

  it("A4 refuses to replay a consumed Request body after 401", async () => {
    vi.mocked(applicationProtocolFetch).mockResolvedValue(new Response(null, { status: 401 }));
    const request = new Request("http://fixture.invalid/v1/ai-sdk/chat", { method: "POST", body: "{}" });
    await createApplicationProtocolAccess(binding, grant()).request(request);
    expect(applicationProtocolFetch).toHaveBeenCalledTimes(1);
    expect(issueApplicationAccessToken).not.toHaveBeenCalled();
  });

  it.each([
    { expires_at: "2000-01-01T00:00:00Z" }, { access_token: "" },
    { protocols: ["ai-sdk"] as IssuedApplicationAccessToken["protocols"] },
    { operations: ["thread.messages.read"] as IssuedApplicationAccessToken["operations"] },
  ])("A5 rejects an incomplete renewed grant %j before protocol IO", async patch => {
    vi.mocked(issueApplicationAccessToken).mockResolvedValue({ ...grant(), ...patch });
    const access = createApplicationProtocolAccess(binding, grant("expired-inert-grant", "2000-01-01T00:00:00Z"));
    await expect(access.request("/v1/ai-sdk/chat", { method: "POST", body: "{}" })).rejects.toThrow("Session access could not be renewed");
    expect(applicationProtocolFetch).not.toHaveBeenCalled();
  });
});

describe("explicit durable Stop", () => {
  // Stop table: S1 DELETE 202 with exact Session receipt -> SDK may close;
  // S2 refusal, lost response or unbound receipt -> reject, stream stays attached;
  // S3 concurrent stop clicks -> one command; S4 expiry -> same-binding grant
  // renewal precedes the exact encoded protocol route. No local abort is proof.
  it.each(["ai-sdk", "ag-ui"] as const)("S1 acknowledges %s before local stream closure", async protocol => {
    const close = vi.fn();
    vi.mocked(applicationProtocolFetch).mockImplementation(async () => {
      expect(close).not.toHaveBeenCalled();
      return Response.json({ id: "stop-original", thread_id: binding.sessionId }, { status: 202 });
    });
    const access = createApplicationProtocolAccess(binding, grant());
    await access.interrupt(protocol).then(close);
    expect(applicationProtocolFetch).toHaveBeenCalledExactlyOnceWith("inert-application-grant", `/v1/${protocol}/threads/app%2Fthread%20original/runs`, { method: "DELETE" });
    expect(close).toHaveBeenCalledOnce();
  });

  it.each([200, 202, 204, 401, 403, 503])("S2 HTTP %s cannot become a local Stop receipt", async status => {
    const close = vi.fn();
    vi.mocked(applicationProtocolFetch).mockResolvedValue(new Response(null, { status }));
    await expect(createApplicationProtocolAccess(binding, grant()).interrupt("ai-sdk").then(close)).rejects.toThrow("Stop was not confirmed");
    expect(close).not.toHaveBeenCalled();
  });

  it("S2 refuses a 202 receipt for another Session", async () => {
    const close = vi.fn();
    vi.mocked(applicationProtocolFetch).mockResolvedValue(Response.json({ id: "stop-foreign", thread_id: "another-session" }, { status: 202 }));
    await expect(createApplicationProtocolAccess(binding, grant()).interrupt("ai-sdk").then(close)).rejects.toThrow("Stop was not confirmed");
    expect(close).not.toHaveBeenCalled();
  });

  it("S2/S3 coalesces an unknown Stop without closing or repeating it", async () => {
    let fail!: (cause: Error) => void;
    vi.mocked(applicationProtocolFetch).mockImplementation(() => new Promise((_, reject) => { fail = reject; }));
    const access = createApplicationProtocolAccess(binding, grant());
    const first = access.interrupt("ai-sdk"), second = access.interrupt("ai-sdk");
    expect(first).toBe(second);
    fail(new Error("response lost"));
    await expect(first).rejects.toThrow("response lost");
    expect(applicationProtocolFetch).toHaveBeenCalledTimes(1);
  });
});

describe("read-only original result check", () => {
  // DT-READ: exact scoped GET + array receipt -> caller may project messages;
  // refusal or malformed body -> explicit failure, never empty success or Run
  // dispatch. The same method owns initial history and pre-retry inspection.
  it.each(["ai-sdk", "ag-ui"] as const)("reads %s on its original encoded Thread", async protocol => {
    vi.mocked(applicationProtocolFetch).mockResolvedValue(Response.json({ items: [{ id: "original-input", role: "user" }] }));
    const access = createApplicationProtocolAccess(binding, grant());
    expect(await access.readMessages(protocol)).toEqual([{ id: "original-input", role: "user" }]);
    expect(applicationProtocolFetch).toHaveBeenCalledExactlyOnceWith("inert-application-grant", `/v1/${protocol}/threads/app%2Fthread%20original/messages`, { signal: undefined });
  });
  it.each([Response.json({}), Response.json({ items: null }), new Response(null, { status: 503 })])("never turns a missing read receipt into empty history", async response => {
    vi.mocked(applicationProtocolFetch).mockResolvedValue(response);
    await expect(createApplicationProtocolAccess(binding, grant()).readMessages("ai-sdk")).rejects.toThrow();
    expect(applicationProtocolFetch).toHaveBeenCalledOnce();
  });
});
