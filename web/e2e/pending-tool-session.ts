import type { Page } from "@playwright/test";
import { logicalApiPath } from "./workspace";
import { resourceManifestPath, type SessionResourceObservation } from "../src/lib/session-resources";
import type { ToolApprovalReview } from "../src/lib/session-execution-evidence";

/** One browser fixture for a committed, approval-pending Session Event log. */
export async function installPendingToolSession(page: Page, {
  sessionId,
  toolName,
  input,
  initialAggregateStatus = "idle",
  settleAfterInterruptReads = 0,
  review,
  toolType = "agent.tool_use",
}: {
  sessionId: string;
  toolName: string;
  input: Record<string, unknown>;
  initialAggregateStatus?: "idle" | "rescheduling";
  settleAfterInterruptReads?: number;
  review?: ToolApprovalReview | null;
  toolType?: "agent.tool_use" | "agent.custom_tool_use";
}) {
  let interrupted = false;
  let statusReadsAfterInterrupt = 0;
  let idempotencyKey = "";
  let postedBody: unknown;
  let resourceReads = 0;
  const current = { cursor: "7002", version: 17, failed: false,
    reason: toolType === "agent.custom_tool_use" ? "ExternalEvent" as const : "ToolPermission" as const,
    baseReads: 0, reviewReads: 0,
    replacement: undefined as { eventId: string; sourceMessageId: string; input: Record<string, unknown> } | undefined,
    review: review === undefined ? { kind: "arguments", arguments_json: JSON.stringify(input, null, 2) } as ToolApprovalReview : review };
  await page.route(
    new RegExp(`/v1/(?:workspaces/[^/]+/)?(?:awaken/)?sessions/${sessionId}(?:/.*)?$`, "u"),
    async (route) => {
      const request = route.request();
      const pathname = new URL(request.url()).pathname;
      if (pathname.endsWith("/execution-evidence")) {
        const selected = new URL(request.url()).searchParams.get("include_tool_review") === "true";
        if (selected) current.reviewReads++; else current.baseReads++;
        if (selected && current.failed) return route.fulfill({ status: 403, json: { error: { type: "permission_error", message: "Current request review is not permitted." } } });
        // Controlled read projection only: the actual source/descriptor capture
        // is tested by Native. The same fixture provides base viewer progress
        // and explicit privileged review without fabricating an execution ACK.
        const eventId = current.replacement?.eventId ?? "tool_1";
        const captured = current.replacement ? { kind: "arguments", arguments_json: JSON.stringify(current.replacement.input, null, 2) } : current.review;
        return route.fulfill({ json: { session_id: sessionId, session_revision: 1, agent_id: "assistant", model: "fixture", execution_model_ref: "fixture", backend_ref: "native",
          runs: [{run_id:"pending-run",state:"Awaiting",tool_use_ids:[eventId],model_requests:[]}],
          ...(selected && !interrupted ? { current_requests: [{ tool_use_id: eventId, request: {
            thread_id: sessionId, run_id: "pending-run", thread_version: current.version, awaiting_cursor: current.cursor,
            reason: current.reason, call_id: "call", correlation_id: "request", tool_id: toolName, deadline_ms: null,
            source_message_id: current.replacement?.sourceMessageId ?? "original-message", review: captured,
          } }] } : {}) } });
      }
      // DT-PENDING-READ: both UIs receive the same static pending log. The
      // current input owner also reads its original manifest; absent fixture
      // bindings mean an explicit empty/read-only observation, not a backend
      // 404 for this controlled Session. SSE carries no invented live facts.
      if (logicalApiPath(request.url()) === resourceManifestPath(`/v1/sessions/${sessionId}`)) {
        resourceReads += 1;
        const manifest: SessionResourceObservation = { etag: '"1"', revision: 1, desired_revision: 1, applied_revision: 1,
          phase: "active", resources: [], inputs: [], skills: [],
          mutations: { files: false, replace_manifest: false, repository_credentials: false } };
        return route.fulfill({ json: manifest });
      }
      if (pathname.endsWith("/events/stream")) return route.fulfill({ status: 200, contentType: "text/event-stream", body: ": static pending fixture\n\n" });
      if (pathname.endsWith("/threads")) return route.fulfill({ json: { data: [], next_page: null } });
      if (pathname.endsWith("/events") && request.method() === "POST") {
        idempotencyKey = request.headers()["idempotency-key"] ?? "";
        postedBody = request.postDataJSON();
        interrupted = true;
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify({ data: [{ id: "evt_interrupt", type: "user.interrupt" }] }),
        });
        return;
      }
      if (pathname.endsWith("/events")) {
        const data = [
          { id: "tool_1", type: toolType, name: toolName, evaluated_permission: "ask", input },
          { id: "idle_1", type: "session.status_idle", stop_reason: { type: "requires_action", event_ids: ["tool_1"] } },
          ...(current.replacement ? [
            { id: "known-result-A", type: "agent.tool_result", tool_use_id: "tool_1", content: [{ type: "text", text: "Known result for A" }], is_error: false },
            { id: current.replacement.eventId, type: toolType, name: toolName, evaluated_permission: "ask", input: current.replacement.input },
            { id: "idle_B", type: "session.status_idle", stop_reason: { type: "requires_action", event_ids: [current.replacement.eventId] } },
          ] : []),
          ...(interrupted ? [
            { id: "evt_interrupt", type: "user.interrupt", processed_at: "2026-08-27T00:00:01Z" },
            { id: "idle_2", type: "session.status_idle", stop_reason: { type: "end_turn" }, processed_at: "2026-08-27T00:00:02Z" },
          ] : []),
        ];
        await route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify({ data, has_more: false, next_page: null }) });
        return;
      }
      if (pathname.endsWith(sessionId)) {
        let status = initialAggregateStatus;
        if (interrupted) {
          statusReadsAfterInterrupt += 1;
          status = statusReadsAfterInterrupt > settleAfterInterruptReads ? "idle" : "rescheduling";
        }
        await route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify({
          id: sessionId, type: "session",
          agent: { id: "assistant", type: "agent", tools: [], skills: [], mcp_servers: [] },
          created_at: "2026-08-27T00:00:00Z", updated_at: "2026-08-27T00:00:00Z",
          archived_at: null, metadata: {}, resources: [], outcome_evaluations: [], status,
        }) });
        return;
      }
      await route.fallback();
    },
  );
  return {
    postedBody: () => postedBody,
    resourceReads: () => resourceReads,
    idempotencyKey: () => idempotencyKey,
    statusReadsAfterInterrupt: () => statusReadsAfterInterrupt,
    current,
  };
}
