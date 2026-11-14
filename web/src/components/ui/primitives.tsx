// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Shared UI primitives carry action and permission presentation props but do not enforce
// @formal reason: policy.
import { text as uiText, useTranslationUpdates, RichText as UiText } from "../../i18n";
import { CopyButton, Skeleton, EmptyState as SharedEmptyState, JsonInspector as SharedJsonInspector } from "@awaken/ui";
// Small stateless display primitives used across Awaken surfaces.

import { type ReactNode } from "react";
import type { SessionUsage } from "../../lib/api/types";

// ---- usage badges (tokens / cache / client-measured latency) ----
function cacheCreationTotal(usage: SessionUsage | undefined): number {
  return (usage?.cache_creation?.ephemeral_1h_input_tokens ?? 0)
    + (usage?.cache_creation?.ephemeral_5m_input_tokens ?? 0);
}

/** Sum of billable tokens in a usage record (input + output + both cache legs). */
export function usageTotal(u: SessionUsage | undefined): number {
  if (!u) return 0;
  return (
    (u.input_tokens ?? 0) +
    (u.output_tokens ?? 0) +
    (u.cache_read_input_tokens ?? 0) +
    cacheCreationTotal(u)
  );
}

export function UsageBadges({
  usage,
  latencyMs,
}: {
  usage?: SessionUsage;
  latencyMs?: number;
}) {
  useTranslationUpdates();
  const hasTokens = usageTotal(usage) > 0;
  const cache = (usage?.cache_read_input_tokens ?? 0) + cacheCreationTotal(usage);
  if (!hasTokens && latencyMs == null) return null;
  return (
    <span className="row" style={{ gap: 6, flexWrap: "wrap" }}>
      {hasTokens && (
        <span className="ui-status-pill ui-status-pill--neutral" title={uiText("input → output tokens")}>
          {usage!.input_tokens ?? "—"}↑ {usage!.output_tokens ?? "—"}↓
        </span>
      )}
      {cache > 0 && (
        <span className="ui-status-pill ui-status-pill--neutral" title={uiText("cache read + creation tokens")}><UiText message="⚡ {value0} cache" values={{ value0: cache }} /></span>
      )}
      {latencyMs != null && (
        <span className="ui-status-pill ui-status-pill--neutral" title={uiText("round-trip latency")}>
          {(latencyMs < 1000 ? uiText("{value0}ms", { values: { value0: latencyMs } }) : uiText("{value0}s", { values: { value0: (latencyMs / 1000).toFixed(1) } }))}
        </span>
      )}
    </span>
  );
}

// ---- JSON inspector (pretty, collapsible, copyable) ----
export function JsonInspector({ value, collapsed = false }: { value: unknown; collapsed?: boolean }) {
  useTranslationUpdates();
  return (
    <SharedJsonInspector
      collapsed={collapsed}
      labels={{
        copy: uiText("Copy"),
        copied: uiText("Copied"),
      }}
      value={value}
    />
  );
}

// ---- empty state ----
export function EmptyState({ title, hint, action }: { title: string; hint?: string; action?: ReactNode }) {
  useTranslationUpdates();
  return (
    <SharedEmptyState
      title={title}
      body={hint ? <span className="mut">{hint}</span> : undefined}
      actions={action}
    />
  );
}

export function TechnicalId({ value }: { value: string }) {
  useTranslationUpdates();
  return (
    <span className="technical-id" onClick={(event) => event.stopPropagation()}>
      <code>{value}</code>
      <CopyButton value={value} label={uiText("Copy ID")} copiedLabel={uiText("Copied")} />
    </span>
  );
}

// ---- skeletons ----
export function SkeletonRows({ rows = 4, cols = 4 }: { rows?: number; cols?: number }) {
  useTranslationUpdates();
  return (
    <tbody>
      {Array.from({ length: rows }).map((_, r) => (
        <tr key={r}>
          {Array.from({ length: cols }).map((_, c) => (
            <td key={c}>
              <Skeleton width={c === 0 ? "60%" : "80%"} />
            </td>
          ))}
        </tr>
      ))}
    </tbody>
  );
}
