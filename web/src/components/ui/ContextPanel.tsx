// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: The context panel only projects existing draft and capability facts into rows; it owns
// @formal reason: no configuration. Classification only, not formal evidence.
import { ChevronRight } from "@awaken/ui/icons";
import { Panel } from "@awaken/ui";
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
  return [...rows.filter((row) => row.status === "attention"), ...rows.filter((row) => row.status !== "attention")];
}

export default function ContextPanel({ title, rows, collapsedSummary, className }: {
  title: string;
  rows: readonly ContextRow[];
  /** Narrow viewports may fold the panel to this line when nothing needs attention. */
  collapsedSummary?: string;
  className?: string;
}) {
  useTranslationUpdates();
  const ordered = orderedContextRows(rows);
  const blocked = ordered.some((row) => row.status === "attention");
  const list = <ul className="context-panel__rows">
    {ordered.map((row) => {
      const trailing = row.status ? [contextStatusLabel(row.status), row.detail].filter(Boolean).join(" · ") : row.detail;
      return <li key={row.id}>
        <button type="button" className="context-panel__row" data-status={row.status} onClick={row.onOpen}>
          <span className="context-panel__text">
            <span className="context-panel__label">{row.label}</span>
            <span className="context-panel__value">{row.value}</span>
            {trailing ? <span className="context-panel__status">{trailing}</span> : null}
          </span>
          <ChevronRight aria-hidden="true" />
        </button>
      </li>;
    })}
  </ul>;
  return <Panel className={["context-panel", className].filter(Boolean).join(" ")} aria-label={title}>
    {collapsedSummary
      ? <details className="context-panel__fold" open={blocked || undefined}>
        <summary><h2>{title}</h2><span className="mut">{collapsedSummary}</span></summary>
        {list}
      </details>
      : <><h2>{title}</h2>{list}</>}
  </Panel>;
}
