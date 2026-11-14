// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Assistant visibility uses route and local storage presentation state only;
// @formal reason: classification is not proof.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { Sparkles, X } from "@awaken/ui/icons";
import { Button } from "@awaken/ui";
// The single Console Assistant entry in the top chrome opens the authoring copilot
// as a NON-MODAL panel (the console stays usable behind it; Escape closes; open state
// persists across navigation). On an Agent editor it targets that Agent and
// receives the editor's repair requests; there is no second embedded conversation.
// Reuses <AssistantPanel>, so every surface keeps the same Session and authoring engine.

import { Activity, Suspense, useEffect, useLayoutEffect, useState } from "react";
import { lazySurface } from "../../lib/surface-load";
import { useLocation } from "react-router";
import { assistantContextForLocation } from "../../lib/assistant-guidance";
import { hasSurface } from "../../lib/navigation/paths";
import { useConfigCapabilities } from "../../lib/useConfigCapabilities";
import {
  AGENT_DRAFT_CHANGED_EVENT,
  ASSISTANT_REQUEST_EVENT,
  ASSISTANT_SETTLED_EVENT,
  MANAGE_MODELS_EVENT,
  type AssistantRequestDetail,
  type AgentDraftChangedDetail,
  type AssistantSettledDetail,
} from "../../lib/assistant-events";

const OPEN_KEY = "awaken.console.assistantOpen";
const AssistantPanel = lazySurface(() => import("../../surfaces/assistant").then((module) => ({
  default: module.AssistantPanel,
})));

/** Parse the active workspace and (if on an agent editor) the agent being edited. */
export function routeContext(pathname: string): { wsId: string; targetAgentId?: string } {
  // Router params are decoded identities; the existing route owner must emit
  // those same identities, rather than compare an encoded URL to useParams.
  const decode = (value: string) => { try { return decodeURIComponent(value); } catch { return value; } };
  const wsId = decode(pathname.match(/^\/w\/([^/]+)/)?.[1] ?? "default");
  const captured = pathname.match(/^\/w\/[^/]+\/agents\/([^/]+)$/)?.[1];
  const agent = captured === undefined ? undefined : decode(captured);
  // "new" is an unsaved draft (no id yet) — nothing to patch.
  return { wsId, targetAgentId: agent && agent !== "new" ? agent : undefined };
}

export default function AssistantFab() {
  const locale = useTranslationUpdates();
  const capabilities = useConfigCapabilities();
  const location = useLocation();
  const available = location.pathname.startsWith("/w/") && !location.pathname.endsWith("/assistant")
    && hasSurface(capabilities.data, "managed_runtime");
  const [open, setOpen] = useState(() => {
    try {
      return localStorage.getItem(OPEN_KEY) === "1";
    } catch {
      return false;
    }
  });
  const [repair, setRepair] = useState<AssistantRequestDetail | null>(null);
  // Once opened, the conversation stays mounted while hidden so closing the
  // panel (for example to edit the Agent behind it) keeps unsent text.
  const [mounted, setMounted] = useState(open);
  useEffect(() => { if (open) setMounted(true); }, [open]);
  const close = () => {
    setOpen(false);
    setRepair(null);
  };
  useEffect(() => {
    try {
      localStorage.setItem(OPEN_KEY, open ? "1" : "0");
    } catch {
      /* best effort */
    }
  }, [open]);
  useEffect(() => {
    const onRepair = (event: Event) => {
      const detail = (event as CustomEvent<AssistantRequestDetail>).detail;
      if (!detail?.requestId || (detail.message !== undefined && typeof detail.message !== "string")) return;
      setRepair(detail);
      setOpen(true);
    };
    window.addEventListener(ASSISTANT_REQUEST_EVENT, onRepair);
    return () => window.removeEventListener(ASSISTANT_REQUEST_EVENT, onRepair);
  }, []);
  // "Open draft" from an authoring conversation lands on the Agent with its
  // Session id; open the same conversation beside the editor.
  const authoringSession = new URLSearchParams(location.search).get("assistant_session");
  // One layout rule keeps this retained conversation beside every task surface;
  // the dedicated full-page Assistant and embedded/unsupported views reserve no space.
  const onAgentEditor = /^\/w\/[^/]+\/agents\/[^/]+$/.test(location.pathname);
  useLayoutEffect(() => {
    const root = document.documentElement;
    if (open && available) root.dataset.assistantDocked = "true";
    else delete root.dataset.assistantDocked;
    return () => { delete root.dataset.assistantDocked; };
  }, [open, available]);
  useEffect(() => { if (authoringSession) setOpen(true); }, [authoringSession]);
  // Escape closes (non-modal: focus is never trapped, so the console stays usable).
  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" && !e.defaultPrevented && document.activeElement?.closest(".assistant-fab-panel")) close();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open]);

  // The assistant is a workspace tool; hide the FAB on the workspace picker / root.
  if (!available) return null;
  const { wsId, targetAgentId: routeTargetAgentId } = routeContext(location.pathname);
  const targetAgentId = repair?.targetAgentId ?? routeTargetAgentId;
  const surfaceContext = assistantContextForLocation(location.pathname, location.search, locale);

  return (
    <>
      {mounted && <Activity mode={open ? "visible" : "hidden"}>
        <section className="assistant-fab-panel" aria-label={uiText("Console Assistant")}>
          <div className="assistant-fab-head">
            <span className="row" style={{ gap: 8 }}>
              <Sparkles className="assistant-fab-mark" />
              <strong>{uiText("Console Assistant")}</strong>
              {targetAgentId && <span className="mut" style={{ fontSize: 12 }}>· {targetAgentId}</span>}
            </span>
            <button className="assistant-fab-x" onClick={close} aria-label={uiText("Close")}>
              <X />
            </button>
          </div>
          <div className="assistant-fab-body">
            {/* Keep one conversation while navigating. Every message receives the
                latest route/Agent context, so follow-up questions retain continuity. */}
            <Suspense fallback={<div className="loading" role="status">{uiText("Loading Assistant…")}</div>}>
              <AssistantPanel
                key={wsId}
                wsId={wsId}
                targetAgentId={targetAgentId}
                compactGuide
                onManageModels={onAgentEditor ? () => window.dispatchEvent(new CustomEvent(MANAGE_MODELS_EVENT)) : undefined}
                surfaceContext={surfaceContext}
                autoMessage={repair?.message ? { id: repair.requestId, text: repair.message } : undefined}
                onAgentChanged={(changedId, paths) => {
                  window.dispatchEvent(new CustomEvent<AgentDraftChangedDetail>(AGENT_DRAFT_CHANGED_EVENT, { detail: { workspaceId: wsId, id: changedId, paths } }));
                }}
                onRunSettled={() => {
                  window.dispatchEvent(new CustomEvent<AssistantSettledDetail>(ASSISTANT_SETTLED_EVENT, { detail: { workspaceId: wsId, id: targetAgentId } }));
                }}
              />
            </Suspense>
          </div>
        </section>
      </Activity>}
      <Button
        className="chrome-btn assistant-fab"
        variant="ghost"
        type="button"
        data-open={open}
        aria-expanded={open}
        onClick={() => {
          if (open) close();
          else setOpen(true);
        }}
        title={uiText("Ask a question or complete a Console task")}
        aria-label={uiText("Console Assistant")}
      >
        {(open ? <X /> : <Sparkles />)}
      </Button>
    </>
  );
}
