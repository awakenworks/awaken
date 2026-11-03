import { text as uiText, useTranslationUpdates } from "../../i18n";
// Renders the leaf-level changes between two config objects (the publish-preview). The
// diff is computed by the pure `diffConfig`; this only presents it, translating each path
// to its domain label (raw path shown alongside as a hint, so nothing is hidden).

import { diffConfig, labelForPath, type Change, type ChangeKind } from "../../lib/config-diff";
import type { ReactNode } from "react";
import { Pill } from "../ui";
import { JsonInspector } from "@awaken/ui";

const short = (v: unknown): string => {
  if (v === undefined) return "∅";
  const s = typeof v === "string" ? v : JSON.stringify(v);
  return s.length > 90 ? `${s.slice(0, 90)}…` : s;
};

const TONE: Record<ChangeKind, "ok" | "warn" | "danger"> = {
  added: "ok",
  removed: "danger",
  changed: "warn",
};

export default function ConfigDiff({ before, after, changes: suppliedChanges, renderActions }: {
  before: unknown; after: unknown; changes?: readonly Change[]; renderActions?: (change: Change) => ReactNode;
}) {
  useTranslationUpdates();
  const changes = suppliedChanges ?? diffConfig(before, after);
  if (changes.length === 0) {
    return <span className="mut">{uiText("No differences in this comparison.")}</span>;
  }
  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 8 }}>
      {changes.map((c) => {
        const label = labelForPath(c.path);
        return (
          <div key={c.path} role={renderActions ? "group" : undefined}
            aria-label={renderActions ? uiText("Review field {value0}", { values: { value0: label } }) : undefined}>
            <div className="row" style={{ alignItems: "baseline", gap: 8, flexWrap: "wrap" }}>
              <Pill tone={TONE[c.kind]}>{uiText(c.kind)}</Pill>
              <strong>{label}</strong>
              {label !== c.path && (
                <span className="mut mono" style={{ fontSize: 11 }}>{c.path}</span>
              )}
              <span className="mut mono" style={{ fontSize: 12, minWidth: 0, overflowWrap: "anywhere" }}>
                {short(c.before)} → {short(c.after)}
              </span>
            </div>
            {(JSON.stringify(c.before)?.length ?? 0) > 90 || (JSON.stringify(c.after)?.length ?? 0) > 90
              ? <JsonInspector value={{ path: c.path, kind: c.kind, before: c.before, after: c.after }} collapsed labels={{ summary: uiText("Compare full values"), copy: uiText("Copy"), copied: uiText("Copied") }} /> : null}
            {renderActions?.(c)}
          </div>
        );
      })}
    </div>
  );
}
