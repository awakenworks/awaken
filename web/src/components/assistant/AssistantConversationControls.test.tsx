import { createElement, createRef } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import type { Session } from "../../lib/api/types";
import {
  ASSISTANT_ID,
  CompactAssistantMenuTrigger,
  assistantSessionsToSummaries,
} from "./AssistantConversationControls";

describe("CompactAssistantMenuTrigger", () => {
  it("forwards ref, aria/data attributes, and custom className onto the rendered button", () => {
    const ref = createRef<HTMLButtonElement>();
    const props = {
      ref,
      count: 3,
      className: "custom-trigger",
      "aria-expanded": true,
      "aria-controls": "recent-popover",
      "data-popup-open": "true",
    };
    const html = renderToStaticMarkup(createElement(CompactAssistantMenuTrigger, props));

    expect(html).toContain("<button");
    expect(html).toContain('aria-expanded="true"');
    expect(html).toContain('aria-controls="recent-popover"');
    expect(html).toContain('data-popup-open="true"');
    expect(html).toContain("assistant-dock-switcher-btn");
    expect(html).toContain("custom-trigger");
    expect(html).toContain(">3<");
  });

  it("hides the count badge when count is zero", () => {
    const html = renderToStaticMarkup(
      createElement(CompactAssistantMenuTrigger, { count: 0 }),
    );
    expect(html).not.toContain("assistant-dock-switcher-count");
  });
});

describe("assistantSessionsToSummaries", () => {
  it("filters to non-archived built-in assistant sessions sorted by recency", () => {
    const sessions = [
      {
        id: "sesn_old",
        title: "Older",
        agent: { id: ASSISTANT_ID, version: 1 },
        environment_id: "env_1",
        status: "idle",
        created_at: "2026-01-01T00:00:00Z",
        updated_at: "2026-01-01T00:00:00Z",
      },
      {
        id: "sesn_archived",
        title: "Archived",
        agent: { id: ASSISTANT_ID, version: 1 },
        environment_id: "env_1",
        status: "idle",
        created_at: "2026-01-03T00:00:00Z",
        archived_at: "2026-01-04T00:00:00Z",
      },
      {
        id: "sesn_other_agent",
        title: "Other Agent",
        agent: { id: "agent_custom", version: 1 },
        environment_id: "env_1",
        status: "idle",
        created_at: "2026-01-05T00:00:00Z",
      },
      {
        id: "sesn_new",
        title: "  Newest  ",
        agent: { id: ASSISTANT_ID, version: 1 },
        environment_id: "env_1",
        status: "idle",
        created_at: "2026-01-02T00:00:00Z",
        updated_at: "2026-01-06T00:00:00Z",
      },
    ] as unknown as Session[];

    const summaries = assistantSessionsToSummaries(sessions);
    expect(summaries.map((s) => s.id)).toEqual(["sesn_new", "sesn_old"]);
    expect(summaries[0].title).toBe("Newest");
  });
});
