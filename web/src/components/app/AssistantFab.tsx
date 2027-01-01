// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Assistant visibility uses route and local storage presentation state only;
// @formal reason: classification is not proof.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { Maximize2, Plus, Sparkles, X } from "@awaken/ui/icons";
import { Button, ErrorBoundary, Tooltip } from "@awaken/ui/core";
import { CopilotDock } from "@awaken/ui/ai";
// The single Console Assistant entry in the top chrome opens the authoring copilot
// as a NON-MODAL CopilotDock (the console stays usable behind it; Focus Mode
// expands on demand; Escape exits Focus Mode first, then closes while respecting
// higher-priority overlays; open state persists across navigation). On an Agent
// editor it targets that Agent and receives the editor's repair requests; there
// is no second embedded conversation. Reuses <AssistantPanel>, so every surface
// keeps the same Session and authoring engine.

import { Suspense, useEffect, useLayoutEffect, useRef, useState, type RefObject } from "react";
import { useLocation, useNavigate } from "react-router";
import { lazySurface } from "../../lib/surface-load";
import { assistantContextForLocation, type AssistantSurfaceContext } from "../../lib/assistant-guidance";
import { hasHigherPriorityOverlay } from "../../lib/escape-stack";
import { hasSurface } from "../../lib/navigation/paths";
import { useConfigCapabilities } from "../../lib/useConfigCapabilities";
import {
  AssistantConversationsMenu,
  CompactAssistantMenuTrigger,
  assistantSessionsToSummaries,
  useAssistantConversations,
} from "../assistant/AssistantConversationControls";
import {
  AGENT_DRAFT_CHANGED_EVENT,
  ASSISTANT_REQUEST_EVENT,
  ASSISTANT_SETTLED_EVENT,
  DEPLOYMENT_PROPOSAL_EVENT,
  MANAGE_MODELS_EVENT,
  type AssistantRequestDetail,
  type AgentDraftChangedDetail,
  type AssistantSettledDetail,
  type DeploymentProposalDetail,
} from "../../lib/assistant-events";

export { assistantSessionsToSummaries };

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

function WorkspaceAssistantDock({
  wsId,
  open,
  onOpenChange,
  targetAgentId,
  authoringSession,
  onAgentEditor,
  surfaceContext,
  repair,
  triggerRef,
  onOpenFullPage,
}: {
  wsId: string;
  open: boolean;
  onOpenChange: (nextOpen: boolean) => void;
  targetAgentId?: string;
  authoringSession: string | null;
  onAgentEditor: boolean;
  surfaceContext: AssistantSurfaceContext;
  repair: AssistantRequestDetail | null;
  triggerRef: RefObject<HTMLButtonElement | null>;
  onOpenFullPage: () => void;
}) {
  useTranslationUpdates();
  const activeContextLabel = targetAgentId || surfaceContext.label;
  const {
    savedConversations,
    activeId,
    activeSessionId,
    selectConversation,
    upsertConversation,
    startNewConversation,
    handleSessionCreated,
  } = useAssistantConversations({
    wsId,
    initialSessionId: authoringSession,
    enabled: open,
    contextLabel: activeContextLabel,
  });

  // "Open draft" from an authoring conversation lands on the Agent with its
  // Session id; select that exact conversation so continuity is preserved.
  useEffect(() => {
    if (!authoringSession) return;
    upsertConversation({
      id: authoringSession,
      title: uiText("Assistant conversation"),
      isLocalDraft: false,
    });
    selectConversation(authoringSession);
  }, [authoringSession, selectConversation, upsertConversation]);

  const openFullPageLabel = uiText("Open full page");
  const headerActions = (
    <div className="assistant-dock-header-actions">
      <AssistantConversationsMenu
        savedConversations={savedConversations}
        activeId={activeId}
        onSelect={selectConversation}
        placement="bottom-end"
        trigger={<CompactAssistantMenuTrigger count={savedConversations.length} />}
      />
      <Button
        variant="ghost"
        size="sm"
        className="assistant-dock-new-btn"
        icon={<Plus size={14} />}
        onClick={startNewConversation}
        aria-label={uiText("New conversation")}
        title={uiText("New conversation")}
      >
        {uiText("New")}
      </Button>
      <Tooltip content={openFullPageLabel} side="bottom">
        <button
          type="button"
          className="assistant-fab-action"
          onClick={onOpenFullPage}
          aria-label={openFullPageLabel}
        >
          <Maximize2 aria-hidden="true" />
        </button>
      </Tooltip>
    </div>
  );

  return (
    <CopilotDock
      open={open}
      onOpenChange={onOpenChange}
      allowFocusMode
      keepMounted
      forcePresentation="inline"
      restoreFocusTo={triggerRef}
      activeContextLabel={activeContextLabel}
      title={
        <span className="row" style={{ gap: 8 }}>
          <Sparkles className="assistant-fab-mark" />
          <strong>{uiText("Console Assistant")}</strong>
          {targetAgentId && <span className="mut" style={{ fontSize: 12 }}>· {targetAgentId}</span>}
        </span>
      }
      headerActions={headerActions}
      classes={{
        panel: "assistant-fab-panel",
        header: "assistant-fab-head",
        body: "assistant-fab-body",
        closeButton: "assistant-fab-x",
      }}
      labels={{
        closeLabel: uiText("Close"),
        enterFocusModeLabel: uiText("Focus mode"),
        exitFocusModeLabel: uiText("Exit focus mode"),
        dismissContextSwitchLabel: uiText("Dismiss"),
      }}
    >
      {/* Keep one conversation while navigating. Every message receives the
          latest route/Agent context, so follow-up questions retain continuity. */}
      <ErrorBoundary
        resetKeys={[wsId, activeId]}
        title={uiText("Console Assistant could not load")}
        retryLabel={uiText("Try again")}
      >
        <Suspense fallback={<div className="loading" role="status">{uiText("Loading Assistant…")}</div>}>
          <AssistantPanel
            key={wsId}
            wsId={wsId}
            targetAgentId={targetAgentId}
            compactGuide
            sessionId={activeSessionId}
            onSessionCreated={handleSessionCreated}
            onManageModels={onAgentEditor ? () => window.dispatchEvent(new CustomEvent(MANAGE_MODELS_EVENT)) : undefined}
            surfaceContext={surfaceContext}
            autoMessage={repair?.message ? { id: repair.requestId, text: repair.message } : undefined}
            onAgentChanged={(changedId, paths, tool, sessionId) => {
              window.dispatchEvent(new CustomEvent<AgentDraftChangedDetail>(AGENT_DRAFT_CHANGED_EVENT, { detail: { workspaceId: wsId, id: changedId, paths, tool, sessionId } }));
            }}
            onDeploymentProposed={(callId, proposal, sessionId) => {
              window.dispatchEvent(new CustomEvent<DeploymentProposalDetail>(DEPLOYMENT_PROPOSAL_EVENT, { detail: { workspaceId: wsId, sessionId, callId, proposal } }));
            }}
            onRunSettled={() => {
              window.dispatchEvent(new CustomEvent<AssistantSettledDetail>(ASSISTANT_SETTLED_EVENT, { detail: { workspaceId: wsId, id: targetAgentId } }));
            }}
          />
        </Suspense>
      </ErrorBoundary>
    </CopilotDock>
  );
}

export default function AssistantFab() {
  const locale = useTranslationUpdates();
  const capabilities = useConfigCapabilities();
  const location = useLocation();
  const nav = useNavigate();
  const triggerRef = useRef<HTMLButtonElement | null>(null);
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
  // Escape closes when focus is inside the non-modal dock and no higher-priority
  // overlay is active (CopilotDock's window capture listener exits Focus Mode
  // first and calls preventDefault/stopPropagation; listening on document capture
  // runs after window capture and before Base UI's bubble-phase Escape handler).
  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || e.defaultPrevented) return;
      if (hasHigherPriorityOverlay(document)) return;
      if (document.activeElement?.closest(".assistant-fab-panel")) close();
    };
    document.addEventListener("keydown", onKey, true);
    return () => document.removeEventListener("keydown", onKey, true);
  }, [open]);

  // The assistant is a workspace tool; hide the FAB on the workspace picker / root.
  if (!available) return null;
  const { wsId, targetAgentId: routeTargetAgentId } = routeContext(location.pathname);
  const targetAgentId = repair?.targetAgentId ?? routeTargetAgentId;
  const surfaceContext = assistantContextForLocation(location.pathname, location.search, locale);

  return (
    <>
      {mounted && (
        <WorkspaceAssistantDock
          key={wsId}
          wsId={wsId}
          open={open}
          onOpenChange={(nextOpen) => {
            if (nextOpen) setOpen(true);
            else close();
          }}
          targetAgentId={targetAgentId}
          authoringSession={authoringSession}
          onAgentEditor={onAgentEditor}
          surfaceContext={surfaceContext}
          repair={repair}
          triggerRef={triggerRef}
          onOpenFullPage={() => {
            close();
            void nav(`/w/${encodeURIComponent(wsId)}/assistant`);
          }}
        />
      )}
      <Button
        ref={triggerRef}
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
