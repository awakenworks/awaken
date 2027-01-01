import { text as uiText, useTranslationUpdates } from "../../i18n";
// Renders the leaf-level changes between two config objects (the publish-preview)
// by delegating presentation to @awaken/ui/workbench's StructuredDiff while
// retaining domain path labels and conflict-review group semantics.

import { diffConfig, labelForPath, type Change } from "../../lib/config-diff";
import type { ReactNode } from "react";
import { StructuredDiff } from "@awaken/ui/workbench";

export default function ConfigDiff({ before, after, changes: suppliedChanges, renderActions }: {
  before: unknown; after: unknown; changes?: readonly Change[]; renderActions?: (change: Change) => ReactNode;
}) {
  useTranslationUpdates();
  const changes = (suppliedChanges ?? diffConfig(before, after)).map((change) => ({
    path: change.path,
    kind: change.kind,
    before: change.before,
    after: change.after,
  }));
  const labels = {
    empty: uiText("No differences in this comparison."),
    noMatches: uiText("No differences in this comparison."),
    filterPlaceholder: uiText("Search…"),
    filterAriaLabel: uiText("Search…"),
    clearFilterLabel: uiText("Clear"),
    kinds: {
      added: uiText("added"),
      removed: uiText("removed"),
      changed: uiText("changed"),
    },
    inspectFullValues: uiText("Compare full values"),
    copy: uiText("Copy"),
    copied: uiText("Copied"),
  };
  if (renderActions && changes.length > 0) {
    return (
      <div style={{ display: "flex", flexDirection: "column", gap: 8 }}>
        {changes.map((change) => (
          <div
            key={change.path}
            role="group"
            aria-label={uiText("Review field {value0}", { values: { value0: labelForPath(change.path) } })}
          >
            <StructuredDiff
              changes={[change]}
              labelForPath={labelForPath}
              renderActions={renderActions}
              labels={labels}
            />
          </div>
        ))}
      </div>
    );
  }
  return (
    <StructuredDiff
      changes={changes}
      labelForPath={labelForPath}
      labels={labels}
    />
  );
}
