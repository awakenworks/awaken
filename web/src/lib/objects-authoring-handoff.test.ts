import { expect, it } from "vitest";
import { objectsAuthoringHandoff, objectAuthoringServer, objectAuthoringServers } from "./objects-authoring-handoff";
import type { McpServerRow } from "./api/mcp-types";
const valid = { type: "awaken.objects-authoring.request", version: 1, id: "request-1", endpoint: "https://objects.example/api/workspaces/native/mcp", text: "Design a customer type" };
it("accepts only one bounded secret-free handoff envelope", () => {
  // DT-HAND1 exact purpose/version/native endpoint/bounded content -> visible
  // user intent only. No Session, account, credential or tool authority exists.
  expect(objectsAuthoringHandoff(valid)).toEqual(valid);
  // HAND3 existing Console-delivery mount wraps that very same Workspace API;
  // percent-encoded logical coordinates remain equal, never reinterpreted.
  for (const endpoint of ["https://objects.example/w/native/api/workspaces/native/mcp", "https://objects.example/w/ws%3Anative/api/workspaces/ws%3Anative/mcp"]) {
    expect(objectsAuthoringHandoff({ ...valid, endpoint })).toEqual({ ...valid, endpoint });
  }
});

it("opens only a unique exact authoring connection without guessing an ambiguous or stale choice", () => {
  // DT-HAND4 zero matches -> no view; one exact URL -> existing settings;
  // multiple matches -> human choice. HAND5 explicit missing/foreign choice
  // -> no substitution, even when another exact row exists. No account or
  // inspection/Session command is selected by this read-only projection.
  const row = (key: string, endpoint: string): McpServerRow => ({ key, origin: "local", target_fingerprint: key,
    default_matches_target: true, default_credential: null, definition: { id: key, name: key, description: "Connection",
      icon: null, prompts_as_skills: false, transport: { type: "url", url: endpoint } } });
  const one = row("one", valid.endpoint); const two = row("two", valid.endpoint);
  const foreign = row("foreign", "https://objects.example/api/workspaces/other/mcp");
  expect(objectAuthoringServers([one, foreign, two], valid.endpoint)).toEqual([one, two]);
  expect(objectAuthoringServer([foreign], valid.endpoint, "")).toBeUndefined();
  expect(objectAuthoringServer([one, foreign], valid.endpoint, "")).toBe(one);
  expect(objectAuthoringServer([one, two], valid.endpoint, "")).toBeUndefined();
  expect(objectAuthoringServer([one, two], valid.endpoint, "two")).toBe(two);
  expect(objectAuthoringServer([one, foreign], valid.endpoint, "foreign")).toBeUndefined();
  expect(objectAuthoringServer([one], valid.endpoint, "retired")).toBeUndefined();
});
it.each([null, [], { ...valid, version: 2 }, { ...valid, token: "must-not-forward" }, { ...valid, id: "" }, // awaken-allow(secret): synthetic forbidden authority field
  { ...valid, id: "x".repeat(201) }, { ...valid, text: "" }, { ...valid, text: "x".repeat(131073) },
  { ...valid, endpoint: "https://user:password@objects.example/api/workspaces/native/mcp" },
  { ...valid, endpoint: "https://objects.example/api/workspaces/native/mcp?token=hidden" },
  { ...valid, endpoint: "https://objects.example/api/projects/native/mcp" }, { ...valid, endpoint: "invalid" },
  { ...valid, endpoint: "https://objects.example/w/other/api/workspaces/native/mcp" },
  { ...valid, endpoint: "https://objects.example/w/%zz/api/workspaces/native/mcp" },
  { ...valid, endpoint: "file:///api/workspaces/native/mcp" }])("refuses malformed or credential-bearing input %#", (value) => {
  // HAND2 any wrong coordinate/unknown authority field/oversize/secret URL ->
  // reject before selecting a binding or touching the runtime. Window-source
  // and exact endpoint selection are exercised by the browser composition.
  expect(objectsAuthoringHandoff(value)).toBeUndefined();
});
