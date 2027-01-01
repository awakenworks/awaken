// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: The context panel only projects existing draft and capability facts into rows; it owns
// @formal reason: no configuration. Classification only, not formal evidence.
import {
  ContextPanel as SharedContextPanel,
  orderContextRows,
  type ContextPanelBlocker,
  type ContextPanelGroup,
} from "@awaken/ui/workbench";
import { text as uiText, useTranslationUpdates } from "../../i18n";

/** Shared with Flow's "本项目使用" panel: same words, same order rules. */
export type ContextRowStatus = "connected" | "attention" | "disconnected";

export interface ContextRow {
  readonly id: string;
  readonly label: string;
  readonly value: string;
  /** Rows without a status (counts, optional resources) show only `detail`. */
  readonly status?: ContextRowStatus;
  readonly detail?: string;
  readonly onOpen: () => void;
}

export function contextStatusLabel(status: ContextRowStatus): string {
  return {
    connected: uiText("Connected"),
    attention: uiText("Needs attention"),
    disconnected: uiText("Not connected"),
  }[status];
}

/** Rows that need attention come first; the rest keep their authored order. */
export function orderedContextRows(rows: readonly ContextRow[]): ContextRow[] {
  return orderContextRows(rows) as ContextRow[];
}

export default function ContextPanel({ title, rows, blockers, groups, collapsedSummary, className }: {
  title: string;
  rows?: readonly ContextRow[];
  blockers?: readonly ContextPanelBlocker[];
  groups?: readonly ContextPanelGroup[];
  /** Narrow viewports may fold the panel to this line when nothing needs attention. */
  collapsedSummary?: string;
  className?: string;
}) {
  useTranslationUpdates();
  return (
    <SharedContextPanel
      title={title}
      rows={rows}
      blockers={blockers}
      groups={groups}
      collapsedSummary={collapsedSummary}
      className={["context-panel", className].filter(Boolean).join(" ")}
      labels={{
        retryAction: uiText("Try again"),
        statuses: {
          connected: uiText("Connected"),
          attention: uiText("Needs attention"),
          disconnected: uiText("Not connected"),
          loading: uiText("Checking…"),
          unknown: uiText("unknown"),
        },
      }}
    />
  );
}
