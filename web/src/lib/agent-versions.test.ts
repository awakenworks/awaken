import { describe, expect, it } from "vitest";
import { agentVersionLifecycle, agentVersionRows, safeAgentVersion } from "./agent-versions";
import { modelSelectionLabel } from "./agent-model-selection";
import type { ConfigAgentVersion } from "./api/types";
import type { Agent } from "./api/types";

const version = (value: number, patch: Partial<Agent> = {}): Agent => ({
  id: "reviewer", type: "agent", name: "Reviewer", model: "model", tools: [], mcp_servers: [], skills: [],
  version: value, metadata: {}, status: "published", created_at: "2026-09-01", updated_at: "2026-09-01", ...patch,
});

describe("one publication-history projection", () => {
  it("keeps exact configuration models and lifecycle evidence without a Managed-wire approximation", () => {
    // C1 exact Catalog target -> readable model name and complete retained
    // source; C2 the config row itself is disabled -> never executable; C3
    // auto/profile -> truthful labels without replacing their selection.
    const target: ConfigAgentVersion = { ...version(2), model: { mode: "target", backend_ref: "genai", target: { model_id: "exact-model", provider_id: "provider", protocol_endpoint_id: "endpoint", api_dialect: "open_ai_chat" } } };
    expect(modelSelectionLabel(target.model)).toBe("exact-model");
    expect((target.model as { target: { protocol_endpoint_id: string } }).target.protocol_endpoint_id).toBe("endpoint");
    expect(agentVersionLifecycle({ ...target, disabled_at: "now" })).toBe("disabled");
    expect(modelSelectionLabel({ mode: "profile", profile_id: "approved" })).toBe("profile:approved");
    expect(modelSelectionLabel({ mode: "auto" })).toBe("Automatic");
  });
  it("coalesces cursor overlap without a second current-version cache", () => {
    // V1 config reads are authoritatively newest-first; V2 a refetched page
    // overlaps a coordinate -> one row; V3 rendering never mutates API pages.
    const pages = [{ data: [version(501), version(3), version(2)], next_page: "2" }, { data: [version(2), version(1)], next_page: null }];
    expect(agentVersionRows(pages).map((row) => row.version)).toEqual([501, 3, 2, 1]);
    expect(pages[0].data.map((row) => row.version)).toEqual([501, 3, 2]);
  });
  it("separates lifecycle snapshots from immutable publications using the owning config evidence", () => {
    // V4 lifecycle comes from the same exact configuration row, not an
    // official-wire extension or a newer mutable draft. V5/V6 disabled and
    // archived rows cannot receive a latest-published badge.
    expect(agentVersionLifecycle(version(2))).toBe("published");
    expect(agentVersionLifecycle(version(3, { disabled_at: "now" }))).toBe("disabled");
    expect(agentVersionLifecycle(version(3, { archived_at: "now" }))).toBe("archived");
  });
  it.each([0, -1, 1.5, NaN, Infinity, Number.MAX_SAFE_INTEGER + 1])("refuses unsafe version %s instead of rounding its identity", (value) => {
    // V7 nonpositive/noninteger/nonfinite/unrepresentable version -> no exact
    // browser execution; a rounded coordinate could run the wrong publication.
    expect(safeAgentVersion(value)).toBe(false);
  });
});
