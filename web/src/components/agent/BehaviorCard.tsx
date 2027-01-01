// @formal surface requirement=runtime.workflow_extension.workflow_state
// @formal reason: Behavior controls author workflow policy fields; browser state is not a checked
// @formal reason: transition proof.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { Sparkles, TriangleAlert } from "@awaken/ui/icons";
import { Button, Card, InlineNotice, Switch } from "@awaken/ui/core";
// One runtime behavior as a named card (agent-editor Behavior section): a title +
// description + enable toggle, and — when enabled — its config as a friendly
// schema-driven form (reusing `SchemaForm`) with an "Advanced (raw JSON)" escape hatch
// so no field is ever unreachable. A plugin with no schema falls back to the JSON box
// directly. Enabling adds the plugin id to the agent's `plugins`; the form writes its
// `plugin_config[id]` section. Friendly names/descriptions come from BEHAVIORS; an
// unknown plugin falls back to its id (its config still renders).

import { Activity, useLayoutEffect, useRef, useState } from "react";
import { Pill, SchemaForm } from "../ui";
import type { JsonSchema } from "../ui";
import StateMachineEditor from "./StateMachineEditor";
import WebSearchBehaviorEditor, { defaultWebSearchConfig } from "./WebSearchBehaviorEditor";
import type { CredentialSource } from "../../lib/api/types";

/** Friendly title + one-line description for a known runtime plugin. */
export const BEHAVIORS: Record<string, { title: string; desc: string }> = {
  compact: {
    get title() { return uiText("Auto-compaction"); },
    get desc() { return uiText("When the conversation gets long, summarize the older turns in the background so the model keeps the essentials without the full history."); },
  },
  memory: {
    get title() { return uiText("Memory extraction & recall tuning"); },
    get desc() { return uiText("Configure this Agent's background extraction prompts and optional recall bounds. Whether recall runs is governed by each bound Memory Store policy."); },
  },
  state_machine: {
    get title() { return uiText("Agent behavior state machine"); },
    get desc() { return uiText("Control tool preconditions, durable run/thread state, lifecycle facts, reminders, and completion constraints as agent configuration."); },
  },
  web_search: {
    get title() { return uiText("Web search"); },
    get desc() { return uiText("Choose a free or paid search provider and bind paid API access to an exact Vault credential revision."); },
  },
  web_fetch: {
    get title() { return uiText("Web fetch"); },
    get desc() { return uiText("Choose Awaken-hosted multi-provider routing or the exact model provider's server fetch tool."); },
  },
  background_task: {
    get title() { return uiText("Background tool execution"); },
    get desc() { return uiText("Allow selected existing tools to continue after the current Run step; their original permission, concurrency, recovery, and resource policies still apply."); },
  },
};

export default function BehaviorCard({
  id,
  schema,
  enabled,
  config,
  onToggle,
  onConfig,
  onClearConfig,
  hasConfiguredValue = false,
  changed = false,
  credentials = [],
  availability,
  onValidityChange,
}: {
  id: string;
  schema?: JsonSchema;
  enabled: boolean;
  config: unknown;
  onToggle: (on: boolean) => void;
  onConfig: (next: unknown) => void;
  onClearConfig: () => void;
  hasConfiguredValue?: boolean;
  /** The assistant changed this behavior since the operator last authored it. */
  changed?: boolean;
  credentials?: CredentialSource[];
  availability?: { supported: boolean; detail: string };
  onValidityChange?: (valid: boolean) => void;
}) {
  useTranslationUpdates();
  const meta = BEHAVIORS[id];
  const title = meta ? meta.title : id;
  const desc = meta ? meta.desc : uiText("Runtime plugin.");
  const objectConfig = config && typeof config === "object" && !Array.isArray(config) ? config as Record<string, unknown> : {};
  const specialized = ["state_machine", "web_search", "web_fetch"].includes(id);
  const sourceOnly = specialized && (config === null || typeof config !== "object" || Array.isArray(config));
  const [sourceValid, setSourceValid] = useState(true);
  const [schemaValid, setSchemaValid] = useState(true);
  const [visualValid, setVisualValid] = useState(true);
  const [formEpoch, setFormEpoch] = useState(0);
  const [visualEpoch, setVisualEpoch] = useState(0);
  const [rawMode, setRawMode] = useState(false);
  const showingSource = rawMode || sourceOnly;
  const valid = sourceValid && schemaValid && visualValid;
  const reportedValidity = useRef<boolean | undefined>(undefined);
  useLayoutEffect(() => {
    if (reportedValidity.current === valid) return;
    reportedValidity.current = valid; onValidityChange?.(valid);
  }, [onValidityChange, valid]);
  const sourceSchema = { ...schema, title: uiText("JSON for {value0}", { values: { value0: title } }) } as JsonSchema;
  const source = <SchemaForm key={`source-${formEpoch}`} presentation="source" schema={sourceSchema} value={config}
    onValidityChange={setSourceValid} onChange={(next) => {
      setVisualEpoch((epoch) => epoch + 1); setVisualValid(true); onConfig(next);
    }} />;
  return (
    <Card className={`behavior-card${changed ? " agent-change-highlight" : ""}`}>
      <label className="behavior-head">
        <span>
          <div className="behavior-title">
            {title}
            {changed && <span className="agent-change-label"><Sparkles /> {uiText("Agent updated")}</span>}
            {availability && !availability.supported && (
              <Pill tone="neutral">{uiText("Unavailable for this runtime")}</Pill>
            )}
          </div>
          <div className="behavior-desc">{desc}</div>
        </span>
        <Switch aria-label={title} checked={enabled} disabled={availability?.supported === false && !enabled} onChange={(e) => {
          const next = e.target.checked;
          if (next && (id === "web_search" || id === "web_fetch") && schema && !hasConfiguredValue && Object.keys(objectConfig).length === 0) {
            onConfig(defaultWebSearchConfig(schema));
          }
          onToggle(next);
        }} />
      </label>
      {(hasConfiguredValue || !valid) && <div className="row" style={{ marginTop: 10, flexWrap: "wrap" }}>
        {!enabled && <span className="hint">{uiText("Settings are retained while this behavior is disabled. They do not become executable until it is enabled and published.")}</span>}
        <Button variant="ghost" aria-label={uiText("Clear custom settings for {value0}", { values: { value0: title } })} onClick={() => {
          setSourceValid(true); setSchemaValid(true); setVisualValid(true); setFormEpoch((value) => value + 1); onClearConfig();
        }}>{uiText("Clear custom settings")}</Button>
      </div>}
      {availability && !availability.supported && (
        <InlineNotice tone={enabled ? "warning" : "info"} icon={<TriangleAlert />} style={{ marginTop: 10 }}>
          <span>{availability.detail}{enabled && uiText(" Turn it off before publishing.")}</span>
        </InlineNotice>
      )}
      <Activity mode={enabled ? "visible" : "hidden"}>
        <div style={{ marginTop: 10 }}>
          {id === "state_machine" ? <>
            <Activity mode={showingSource ? "hidden" : "visible"}>
              <StateMachineEditor key={`${formEpoch}-${visualEpoch}`} value={config} onChange={onConfig}
                onOpenSource={() => setRawMode(true)} onValidityChange={setVisualValid} />
            </Activity>
            <Activity mode={showingSource ? "visible" : "hidden"}>{source}</Activity>
            {showingSource && <Button variant="ghost" disabled={!sourceValid} onClick={() => setRawMode(false)}>{uiText("Visual editor")}</Button>}
          </> : (id === "web_search" || id === "web_fetch") && schema ? <>
            <Activity mode={showingSource ? "hidden" : "visible"}>
              <WebSearchBehaviorEditor key={`${formEpoch}-${visualEpoch}`} toolId={id} schema={schema} value={objectConfig} credentials={credentials} onChange={onConfig} onValidityChange={setVisualValid} />
            </Activity>
            <Activity mode={showingSource ? "visible" : "hidden"}>{source}</Activity>
            <Button variant="ghost" disabled={!sourceValid || !visualValid} onClick={() => setRawMode((current) => !current)}>{rawMode ? uiText("Visual editor") : uiText("Advanced (raw JSON)")}</Button>
          </> : schema ? <>
            <SchemaForm key={formEpoch} presentation={rawMode ? "source" : "form"} schema={sourceSchema} value={config}
              onChange={onConfig} onValidityChange={setSchemaValid} />
            <Button variant="ghost" disabled={!schemaValid} onClick={() => setRawMode((current) => !current)}>{rawMode ? uiText("Visual editor") : uiText("Advanced (raw JSON)")}</Button>
          </> : source}

        </div>
      </Activity>
    </Card>
  );
}
