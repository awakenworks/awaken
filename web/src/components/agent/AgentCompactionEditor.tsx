// @formal surface requirement=runtime.compaction.suffix_preservation
// @formal reason: The compaction editor authors trigger and exact-suffix retention intent; browser
// @formal reason: controls do not prove folding or semantic preservation.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { Card, Switch } from "@awaken/ui/core";
import type { AgentConfig, CompactionStrategy } from "../../lib/api/types";
import { TextField } from "../ui";

export default function AgentCompactionEditor({
  value,
  onChange,
}: {
  value: AgentConfig["compaction"];
  onChange: (value: CompactionStrategy | null) => void;
}) {
  useTranslationUpdates();
  const enabled = value != null;
  const strategy = value ?? {};
  const patch = (next: Partial<CompactionStrategy>) => onChange({ ...strategy, ...next });
  return (
    <Card>
      <div className="row" style={{ justifyContent: "space-between", alignItems: "flex-start" }}>
        <div>
          <h2 className="section-title">{uiText("Context compaction strategy")}</h2>
          <p className="hint">{uiText("Keep long Sessions within the selected model's usable context budget. Leave values blank to use model-aware safe defaults.")}</p>
        </div>
        <label className="ui-field">
          <span>{uiText("Configure")}</span>
          <Switch checked={enabled} onChange={(event) => onChange(event.target.checked ? {} : null)} />
        </label>
      </div>
      {enabled && (
        <div className="grid-2">
          <TextField
            label={uiText("Trigger window (tokens)")}
            hint={uiText("Clamped to the model's usable input budget.")}
            type="number" min={1} mono
            placeholder={uiText("Derived from model")}
            value={strategy.window ?? ""}
            onChange={(event) => {
              const raw = event.target.value;
              patch({ window: raw === "" ? undefined : Math.max(1, Number(raw) || 1) });
            }}
          />
          <TextField
            label={uiText("Recent messages kept verbatim")}
            hint={uiText("Older context is summarized; these recent messages remain exact.")}
            type="number" min={0} mono
            placeholder={uiText("Runtime default")}
            value={strategy.keep_recent ?? ""}
            onChange={(event) => {
              const raw = event.target.value;
              patch({ keep_recent: raw === "" ? undefined : Math.max(0, Number(raw) || 0) });
            }}
          />
        </div>
      )}
    </Card>
  );
}
