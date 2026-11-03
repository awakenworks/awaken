import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import type { AgentConfig } from "../../lib/api/types";
import PublicationSnapshotSummary from "./PublicationSnapshotSummary";

const policy = {
  machines: [{ name: "read-before-write", scope: "thread", key: "{file_path}",
    initial: "unread", transitions: [
      { on: 'read(file_path ~ "*")', from: ["unread", "read", "written"], to: "read" },
      { on: 'write(file_path ~ "*")', from: ["read", "written"], to: "written",
        on_violation: { action: "deny", reason: "Read {file_path} before writing it." } },
    ] }],
};
const base: AgentConfig = {
  id: "reviewed-agent", model: { id: "model-1" }, tools: [], mcp_servers: [], skills: [],
  max_steps: 4, plugins: [], plugin_config: {}, context_policy: { kind: "keep_all" },
};

describe("publication policy review", () => {
  it("keeps the active State Machine rule readable even when the Draft has no diff", () => {
    // R1 active extension + complete authored transitions -> the existing
    // publication summary shows each trigger, source/target state and violation
    // reason before Publish. Raw exact values remain available; the modal must
    // not rely on ConfigDiff, which may be empty for an already-saved Draft.
    const html = renderToStaticMarkup(createElement(PublicationSnapshotSummary, {
      config: { ...base, plugins: ["state_machine"], plugin_config: { state_machine: policy } },
      resourceRevision: 0, resources: [],
    }));
    expect(html).toContain('aria-label="State machine"');
    expect(html).toContain("read-before-write");
    expect(html).toContain("Read {file_path} before writing it.");
    expect(html).toContain("Compare full values");
  });

  it("does not present inactive residue as a published policy", () => {
    // R2 plugin section retained but not activated -> no policy claim. The
    // actual publication compiler excludes inactive config, so this frontend
    // summary must not manufacture a second executable-policy authority.
    const html = renderToStaticMarkup(createElement(PublicationSnapshotSummary, {
      config: { ...base, plugin_config: { state_machine: policy } }, resourceRevision: 0, resources: [],
    }));
    expect(html).not.toContain('aria-label="State machine"');
  });

  it("shows the exact bound Skill before publication without inventing another binding", () => {
    // S1 normalized Skill binding -> E1 final review contains the stable id
    // and an exact-value disclosure; S2 no binding -> E2 no Skill claim.
    // The same identity projector is used by the authoring selector.
    const html = renderToStaticMarkup(createElement(PublicationSnapshotSummary, {
      config: { ...base, skills: [{ type: "custom", skill_id: "skill-release-review", version: "latest" }] },
      resourceRevision: 0, resources: [],
    }));
    expect(html).toContain('aria-label="Skill bindings"');
    expect(html).toContain("skill-release-review@latest");
    expect(html).toContain("Compare full values");
    const empty = renderToStaticMarkup(createElement(PublicationSnapshotSummary, {
      config: base, resourceRevision: 0, resources: [],
    }));
    expect(empty).not.toContain('aria-label="Skill bindings"');
  });
});
