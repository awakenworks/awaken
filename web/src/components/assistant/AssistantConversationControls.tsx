// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Shared Console Assistant conversation list and menu state; presentation only.
import { forwardRef, useEffect, type ButtonHTMLAttributes, type ReactElement } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Check, ChevronDown, MessageSquareText } from "@awaken/ui/icons";
import { Button, MenuPopover } from "@awaken/ui/core";
import { useCopilotConversations, type CopilotConversationSummary } from "@awaken/ui/headless";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { api, ws } from "../../lib/api/client";
import type { ListSessionsResponse, Session } from "../../lib/api/types";

export const ASSISTANT_ID = "__admin_assistant";
const MAX_RECENT_CONVERSATIONS = 15;

/** Project workspace Sessions belonging to the built-in Console Assistant into
 * compact conversation summaries for the recent conversations switcher. */
export function assistantSessionsToSummaries(
  sessions: readonly Session[] | undefined,
): CopilotConversationSummary[] {
  if (!sessions?.length) return [];
  return sessions
    .filter((session) => session.agent.id === ASSISTANT_ID && !session.archived_at)
    .sort((a, b) => (b.updated_at ?? b.created_at ?? "").localeCompare(a.updated_at ?? a.created_at ?? ""))
    .slice(0, MAX_RECENT_CONVERSATIONS)
    .map((session) => ({
      id: session.id,
      title: session.title?.trim() || session.id,
      updatedAt: session.updated_at ?? session.created_at,
      isLocalDraft: false,
    }));
}

/** Single shared conversation switcher controller used by both CopilotDock and the full Assistant surface. */
export function useAssistantConversations({
  wsId,
  initialSessionId,
  enabled = true,
  contextLabel,
}: {
  readonly wsId: string;
  readonly initialSessionId: string | null;
  readonly enabled?: boolean;
  readonly contextLabel: string;
}) {
  const qc = useQueryClient();
  const {
    conversations,
    activeId,
    activeConversation,
    selectConversation,
    createConversation,
    upsertConversation,
    removeConversation,
    hydrateConversations,
  } = useCopilotConversations({
    initialConversations: initialSessionId
      ? [{ id: initialSessionId, title: uiText("Assistant conversation"), isLocalDraft: false }]
      : [{ id: "draft-initial", title: uiText("New conversation"), isLocalDraft: true }],
    initialActiveId: initialSessionId ?? "draft-initial",
    defaultTitle: uiText("New conversation"),
  });

  const sessionsQuery = useQuery({
    queryKey: ["assistant-sessions", wsId],
    enabled,
    queryFn: () => api.get<ListSessionsResponse>(ws("/v1/sessions")),
    staleTime: 30_000,
  });

  useEffect(() => {
    if (!sessionsQuery.data?.data) return;
    hydrateConversations(assistantSessionsToSummaries(sessionsQuery.data.data));
  }, [hydrateConversations, sessionsQuery.data]);

  const activeSessionId = activeConversation?.isLocalDraft ? null : activeId;
  const savedConversations = conversations.filter((item) => !item.isLocalDraft);

  const startNewConversation = () => {
    createConversation({
      title: uiText("New conversation"),
      contextLabel,
    });
  };

  const handleSessionCreated = (created: Session) => {
    const previousDraftId = activeConversation?.isLocalDraft ? activeConversation.id : null;
    upsertConversation({
      id: created.id,
      title: created.title?.trim() || uiText("Assistant · {value0}", { values: { value0: contextLabel } }),
      updatedAt: created.updated_at ?? created.created_at ?? new Date().toISOString(),
      isLocalDraft: false,
    });
    selectConversation(created.id);
    if (previousDraftId && previousDraftId !== created.id) {
      removeConversation(previousDraftId);
    }
    void qc.invalidateQueries({ queryKey: ["assistant-sessions", wsId] });
  };

  return {
    conversations,
    savedConversations,
    activeId,
    activeConversation,
    activeSessionId,
    selectConversation,
    upsertConversation,
    startNewConversation,
    handleSessionCreated,
  };
}

/** Shared recent-conversations MenuPopover used by CopilotDock and AssistantSurface. */
export function AssistantConversationsMenu({
  savedConversations,
  activeId,
  onSelect,
  placement,
  trigger,
}: {
  readonly savedConversations: readonly CopilotConversationSummary[];
  readonly activeId: string | null;
  readonly onSelect: (id: string) => void;
  readonly placement: "bottom-start" | "bottom-end";
  readonly trigger: ReactElement;
}) {
  useTranslationUpdates();
  return (
    <MenuPopover
      aria-label={uiText("Recent conversations")}
      placement={placement}
      closeOnContentClick
      content={
        <div className="assistant-conversations-menu">
          <div className="assistant-conversations-menu__head">
            <span>{uiText("Recent conversations")}</span>
          </div>
          {savedConversations.length === 0 ? (
            <div className="assistant-conversations-menu__empty">
              {uiText("No previous conversations in this Workspace yet.")}
            </div>
          ) : (
            savedConversations.map((item) => {
              const isCurrent = item.id === activeId;
              return (
                <button
                  key={item.id}
                  type="button"
                  role="menuitem"
                  className="assistant-conversations-menu__item"
                  data-active={isCurrent || undefined}
                  onClick={() => onSelect(item.id)}
                >
                  <span className="assistant-conversations-menu__title">{item.title}</span>
                  {isCurrent ? <Check size={14} /> : null}
                </button>
              );
            })
          )}
        </div>
      }
    >
      {trigger}
    </MenuPopover>
  );
}

/** Compact trigger button for the CopilotDock header. */
export const CompactAssistantMenuTrigger = forwardRef<
  HTMLButtonElement,
  ButtonHTMLAttributes<HTMLButtonElement> & { readonly count: number }
>(function CompactAssistantMenuTrigger({ count, className, ...props }, ref) {
  useTranslationUpdates();
  return (
    <Button
      ref={ref}
      variant="ghost"
      size="sm"
      {...props}
      className={["assistant-dock-switcher-btn", className].filter(Boolean).join(" ")}
      aria-label={props["aria-label"] ?? uiText("Recent conversations")}
      title={props.title ?? uiText("Recent conversations")}
      icon={<MessageSquareText size={14} />}
    >
      {count > 0 ? <span className="assistant-dock-switcher-count">{count}</span> : null}
      <ChevronDown size={12} />
    </Button>
  );
});
