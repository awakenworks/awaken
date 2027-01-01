// @formal surface requirement=runtime.federated_tools.perception_not_authority
// @formal reason: Tool aliases and exposure overrides shape model perception for catalog and discovered
// @formal reason: tools; the Runtime registry remains execution authority.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { Plus, X } from "@awaken/ui/icons";
import { Button, Switch } from "@awaken/ui/core";
// Per-tool presentation overrides (ADR-0053): a row per override — the target tool id,
// an alias (rename for the model), a description override, and an exposure toggle. `target`
// is an editable canonical id. Static tools are suggested, while runtime-discovered
// MCP tools are entered as `mcp__<server>__<tool>` without pretending they belong to
// the static tool catalog.

import { useId } from "react";
import { TextField } from "../ui";
import type { ToolOverride } from "../../lib/api/types";
// The `mcp__<server>__<tool>` grammar has one owner per side; the editor asks it
// rather than parsing the prefix a second time.
import { hasMcpToolNamespace, isCanonicalMcpToolId } from "../../lib/mcp-tool-id";

export default function ToolOverridesEditor({
  tools,
  value,
  onChange,
  backgroundTools = [],
  onBackgroundToolsChange,
  backgroundUnavailable = false,
  aliasUnavailable = false,
  descriptionUnavailable = false,
  discoveryUnavailable = false,
  lookupAliases = false,
}: {
  tools: string[];
  value: ToolOverride[];
  onChange: (next: ToolOverride[]) => void;
  backgroundTools?: string[];
  onBackgroundToolsChange?: (next: string[]) => void;
  backgroundUnavailable?: boolean;
  aliasUnavailable?: boolean;
  descriptionUnavailable?: boolean;
  discoveryUnavailable?: boolean;
  lookupAliases?: boolean;
}) {
  useTranslationUpdates();
  const suggestionsId = `tool-targets-${useId().replaceAll(":", "")}`;
  const set = (i: number, patch: Partial<ToolOverride>) => {
    const previousTarget = value[i]?.target;
    onChange(value.map((r, j) => (j === i ? { ...r, ...patch } : r)));
    if (previousTarget && patch.target && backgroundTools.includes(previousTarget)) {
      onBackgroundToolsChange?.(retargetBackgroundTool(backgroundTools, previousTarget, patch.target));
    }
  };
  const add = (target = tools[0] ?? "") =>
    onChange([...value, { target }]);
  const setBackground = (target: string, enabled: boolean) => onBackgroundToolsChange?.(
    updateBackgroundEligibility(backgroundTools, target, enabled),
  );
  return (
    <>
      {lookupAliases && <p className="mut">{uiText("Lookup aliases redirect calls to canonical MCP tools. Schemas stay unchanged; configuring aliases disables builtin tools for the session.")}</p>}
      <datalist id={suggestionsId}>
        {tools.map((tool) => <option key={tool} value={tool} />)}
      </datalist>
      {value.map((r, i) => (
        <div key={i}>
          <div className="row" style={{ alignItems: "flex-end", gap: 8 }}>
            <TextField
              label={uiText("Canonical tool id")}
              mono
              list={suggestionsId}
              aria-label={uiText("{value0} {value1}", { values: { value0: uiText("Canonical tool id"), value1: i + 1 } })}
              style={{ minWidth: 160 }}
              value={r.target}
              onChange={(e) => set(i, { target: e.target.value })}
            />
            <TextField label={uiText("Alias")} disabled={aliasUnavailable} mono style={{ width: 130 }} placeholder="rename" value={r.alias ?? ""} onChange={(e) => set(i, { alias: e.target.value || undefined })} />
            <TextField label={uiText("Description")} disabled={descriptionUnavailable} style={{ flex: 1, minWidth: 160 }} placeholder={uiText("override description")} value={r.description ?? ""} onChange={(e) => set(i, { description: e.target.value || undefined })} />
            <div className="ui-field">
              <label>{uiText("Show to model on demand")}</label>
              <div style={{ height: 30, display: "flex", alignItems: "center" }}>
                <Switch
                  aria-label={uiText("Show this tool to the model on demand")}
                  disabled={discoveryUnavailable}
                  checked={r.exposure === "on_demand"}
                  onChange={(e) => set(i, { exposure: e.target.checked ? "on_demand" : undefined })}
                />
              </div>
            </div>
            {onBackgroundToolsChange && (
              <div className="ui-field">
                <label>{uiText("Allow background execution")}</label>
                <div style={{ height: 30, display: "flex", alignItems: "center" }}>
                  <Switch
                    aria-label={uiText("Allow this tool to run in the background")}
                    checked={backgroundTools.includes(r.target)}
                    disabled={backgroundUnavailable && !backgroundTools.includes(r.target)}
                    onChange={(e) => setBackground(r.target, e.target.checked)}
                  />
                </div>
              </div>
            )}
            <Button variant="ghost" aria-label={uiText("Remove override {value0}", { values: { value0: r.target } })} style={{ height: 30 }} onClick={() => {
              setBackground(r.target, false);
              onChange(value.filter((_, j) => j !== i));
            }}>
              <X />
            </Button>
          </div>
          {hasMcpToolNamespace(r.target) && (
            <span className={isCanonicalMcpToolId(r.target) ? "mut" : "err"} style={{ display: "block", marginTop: 4, fontSize: 11 }}>
              {(isCanonicalMcpToolId(r.target) ? uiText("Runtime-discovered MCP tool; resolved when the server connects.") : uiText("Use mcp__server__tool so the runtime can match the discovered tool."))}
            </span>
          )}
        </div>
      ))}
      <div className="row" style={{ gap: 8, flexWrap: "wrap" }}>
        <Button onClick={() => add()}><Plus /> {uiText("override a selected tool")}</Button>
        <Button onClick={() => add("mcp__server__tool")}><Plus /> {uiText("override an MCP tool")}</Button>
      </div>
      {onBackgroundToolsChange && (
        <span className="mut" style={{ display: "block", marginTop: 8, fontSize: 11 }}>
          {uiText("Background execution does not grant a tool. Its ToolSet permission, state-machine guards, concurrency, recovery, and resource policies still apply.")}
        </span>
      )}
    </>
  );
}

export function updateBackgroundEligibility(current: string[], target: string, enabled: boolean): string[] {
  if (!enabled) return current.filter((tool) => tool !== target);
  return target.trim() === "" ? current : Array.from(new Set([...current, target]));
}

export function retargetBackgroundTool(current: string[], previous: string, next: string): string[] {
  return Array.from(new Set(current.map((tool) => tool === previous ? next : tool))).filter(Boolean);
}
