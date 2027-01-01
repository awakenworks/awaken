// @formal surface requirement=control.agent_profiles.immutable_profile
// @formal reason: The Agent editor's context panel projects existing draft, capability and run-choice facts;
// @formal reason: it owns no configuration. Classification only, not formal evidence.
import { Button, InlineNotice, JsonInspector } from "@awaken/ui/core";
import type { ReactNode } from "react";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import type { AgentConfig, Environment, InputBinding, ValidationIssue } from "../../lib/api/types";
import { DEFAULT_ENVIRONMENT_ID } from "../../lib/api/client";
import { modelSelectionLabel } from "../../lib/agent-model-selection";
import { agentToolPolicyLabel } from "../../lib/agent-toolsets";
import type { ContextRow } from "../ui/ContextPanel";
import ContextDrawer from "../ui/ContextDrawer";
import SessionEnvironmentPicker from "../session/SessionEnvironmentPicker";
import VaultPicker from "../session/VaultPicker";
import ConfigDiff from "./ConfigDiff";
import { AgentValidationIssues } from "./AgentEditorChrome";
import type { ConfigurationSection } from "./agent-editor-navigation";
import { TextAreaField } from "../ui";
import { labelForPath } from "../../lib/config-diff";
import { assistantDraftChoice, assistantReviewFieldValue } from "./assistantDraftChanges";
import type { useAgentDraftReview } from "./useAgentDraftReview";
import AgentInlineAssist, { normalizeSingleFieldProposal } from "./AgentInlineAssist";

export type RunDrawer = "environment" | "secrets";

export interface AgentContextFacts {
  config: AgentConfig;
  resources: readonly InputBinding[];
  /** Undefined while the executable-model projection is loading. */
  modelRunnable?: boolean;
  toolsBlocked: boolean;
  mcpValid: boolean;
  resourcesFailed: boolean;
  /** Present only with the managed runtime: the run choices. */
  run?: { environmentId: string; environment?: Environment; environmentAvailable?: boolean; vaultCount: number };
  openSection: (section: ConfigurationSection, focusPath?: string) => void;
  openRunDrawer: (drawer: RunDrawer) => void;
}

const counted = (count: number, one: string, many: string) =>
  count === 0 ? uiText("Not used") : uiText(count === 1 ? one : many, { values: { value0: count } });

/** One row per configured capability. Executable-model readiness is a
 * catalog/credential join; it does not prove a healthy provider connection. */
export function agentContextRows(facts: AgentContextFacts): ContextRow[] {
  const { config, run } = facts;
  return [
    { id: "model", label: uiText("Model"), value: modelSelectionLabel(config.model), onOpen: () => facts.openSection("model"),
      status: facts.modelRunnable === false ? "attention" : undefined,
      detail: facts.modelRunnable === false ? uiText("no verified execution path")
        : facts.modelRunnable === true ? uiText("Execution configured") : undefined },
    { id: "tools", label: uiText("Tools"), value: agentToolPolicyLabel(config.tools),
      detail: config.tools.length === 0 ? uiText("Review inherited tool availability and approval before running.") : undefined,
      onOpen: () => facts.openSection("tools"), status: facts.toolsBlocked ? "attention" : undefined },
    { id: "mcp", label: uiText("MCP servers"), value: config.mcp_servers.length ? config.mcp_servers.map((server) => server.name || "—").join(", ") : uiText("Not used"),
      onOpen: () => facts.openSection("integrations", "mcp_servers"), status: facts.mcpValid ? undefined : "attention",
      detail: facts.mcpValid ? undefined : uiText("finish its setup") },
    { id: "skills", label: uiText("Skills"), value: counted(config.skills.length, "{value0} skill", "{value0} skills"), onOpen: () => facts.openSection("integrations", "skills") },
    { id: "knowledge", label: uiText("Memory & files"), value: counted(facts.resources.length, "{value0} resource", "{value0} resources"),
      onOpen: () => facts.openSection("knowledge"), status: facts.resourcesFailed ? "attention" : undefined },
    ...(run ? [
      { id: "environment", label: uiText("Run Environment"),
        value: run.environmentId === DEFAULT_ENVIRONMENT_ID ? uiText("Local default") : run.environment?.name ?? run.environmentId,
        onOpen: () => facts.openRunDrawer("environment"), status: run.environmentAvailable === false ? "attention" as const : undefined,
        detail: uiText("for trial and first runs") },
      { id: "secrets", label: uiText("Required secrets"),
        value: run.vaultCount ? uiText(run.vaultCount === 1 ? "{value0} secret group" : "{value0} secret groups", { values: { value0: run.vaultCount } }) : uiText("None selected"),
        onOpen: () => facts.openRunDrawer("secrets") },
    ] : []),
  ];
}

/** Run choices opened from the context panel; the run dialog uses the same state. */
export function AgentRunDrawers({ open, onClose, environmentId, onEnvironmentChange, environments, vaultIds, onVaultIdsChange }: {
  open?: RunDrawer;
  onClose: () => void;
  environmentId: string;
  onEnvironmentChange: (id: string) => void;
  environments: { data?: { data: Environment[] }; error: Error | null; refetch: () => unknown };
  vaultIds: string[];
  onVaultIdsChange: (ids: string[]) => void;
}) {
  useTranslationUpdates();
  return <>
    <ContextDrawer open={open === "environment"} title={uiText("Run Environment")} onClose={onClose}
      description={uiText("Used for trial runs and the first published run. Later Sessions choose their own Environment.")}>
      <SessionEnvironmentPicker value={environmentId} onChange={onEnvironmentChange} label={uiText("Environment")}
        environments={environments.data?.data} error={environments.error} onRetry={() => void environments.refetch()} />
    </ContextDrawer>
    <ContextDrawer open={open === "secrets"} title={uiText("Required secrets")} onClose={onClose}
      description={uiText("Runtime secret groups added to the first published run. MCP accounts pinned in Skills & MCP take precedence.")}>
      <VaultPicker selected={vaultIds} onChange={onVaultIdsChange} />
    </ContextDrawer>
  </>;
}

/** Advanced → Publish comparison: check, snapshot, history, issues and diff. */
export function AgentPublishComparison({ canCheck, checking, onCheck, snapshot, history, issues, onOpenIssue, onRepair, before, after,
  draftReview, current, onPatch }: {
  canCheck: boolean;
  checking: boolean;
  onCheck: () => void;
  snapshot: ReactNode;
  history: ReactNode;
  issues: ValidationIssue[];
  onOpenIssue: (path: string) => void;
  onRepair?: () => void;
  before: unknown;
  after: unknown;
  draftReview?: Pick<ReturnType<typeof useAgentDraftReview>, "assistantReview" | "assistantChanges" | "assistantChoicesReady" | "canRereadSavedDraft" | "rereadSavedDraft" | "chooseAssistantValue">;
  current?: AgentConfig;
  onPatch?: (value: Partial<AgentConfig>) => void;
}) {
  useTranslationUpdates();
  const assistantReview = draftReview?.assistantReview, assistantChanges = draftReview?.assistantChanges ?? [];
  return <div className="agent-design-review">
    <div className="row" style={{ justifyContent: "space-between" }}>
      <p className="mut">{uiText("Validation and the exact configuration diff stay visible before publish.")}</p>
      <Button variant="secondary" disabled={!canCheck || checking} onClick={onCheck}>{uiText("Check draft")}</Button>
    </div>
    {snapshot}
    {history}
    <AgentValidationIssues issues={issues} onOpen={onOpenIssue} />
    {onRepair ? <Button variant="secondary" onClick={onRepair}>{uiText("Ask Agent to repair")}</Button> : null}
    <h3>{uiText("Agent configuration changes")}</h3>
    {draftReview ? <Button variant="ghost" disabled={!draftReview.canRereadSavedDraft} onClick={draftReview.rereadSavedDraft}>{uiText("Read saved draft again")}</Button> : null}
    {assistantReview && current && onPatch ? <section className="ui-stack" aria-label={uiText("Saved draft choices")}>
      <InlineNotice tone="info">
        <p>{uiText(assistantReview.paths.length ? "Saved draft comparison. Publication still requires your confirmation."
          : "Saved draft comparison. Individual change attribution is unavailable.")}</p>
        <p>{uiText("Your choices change only this local draft. Save the complete draft before publishing.")}</p>
      </InlineNotice>
      <details><summary>{uiText("Technical details")}</summary>
        {uiText("Saved draft revision {value0}", { values: { value0: assistantReview.saved.generation ?? "—" } })}
      </details>
      <ConfigDiff before={before} after={after} changes={assistantChanges} renderActions={change => {
        const origin = assistantChanges.find(item => item.path === change.path)?.origin;
        if (origin === "local") return <small className="mut">{uiText("Using a local edit")}</small>;
        const choice = assistantDraftChoice(current, assistantReview.before, assistantReview.saved, change.path);
        return <div className="ui-stack">
          <small className="mut">{uiText(choice === "before" ? "Using earlier local value" : choice === "saved"
            ? "Using the saved draft value" : "Using a local edit")}</small>
          <div className="row" style={{ flexWrap: "wrap" }}>
            <Button variant="secondary" disabled={!draftReview.assistantChoicesReady} onClick={() => draftReview.chooseAssistantValue(change.path, "before", onPatch)}>{uiText("Use earlier local value")}</Button>
            <Button variant="ghost" disabled={!draftReview.assistantChoicesReady} onClick={() => draftReview.chooseAssistantValue(change.path, "saved", onPatch)}>{uiText("Use the saved draft value")}</Button>
          </div>
          {choice === "local" ? <JsonInspector value={assistantReviewFieldValue(current, change.path)} collapsed labels={{ summary: uiText("Current local value"), copy: uiText("Copy"), copied: uiText("Copied") }} /> : null}
        </div>;
      }} />
      {assistantReview.resources ? <InlineNotice tone="info" actions={<Button onClick={() => onOpenIssue("resources")}>{uiText("Review Memory & files")}</Button>}>
        {uiText("Review resource bindings in Memory & files; they keep their existing save and revision checks.")}
      </InlineNotice> : null}
    </section> : <ConfigDiff before={before} after={after} />}
  </div>;
}

/** Main-column notices: blocked inputs and Assistant/human edit conflicts. */
export function AgentEditorNotices({ blocked, onReview, onDiscard, conflicts, onOpenPath, intentError, onReviewAssistant }: {
  blocked: boolean;
  onReview: () => void;
  onDiscard?: () => void;
  conflicts: readonly string[];
  onOpenPath: (path: string) => void;
  intentError?: string;
  onReviewAssistant?: () => void;
}) {
  useTranslationUpdates();
  return <>
    {intentError ? <InlineNotice tone="warning">{uiText(intentError)}</InlineNotice> : null}
    {blocked && <InlineNotice tone="warning" actions={<>
      <Button variant="secondary" onClick={onReview}>{uiText("Review configuration")}</Button>
      {onDiscard && <Button variant="ghost" onClick={onDiscard}>{uiText("Discard unapplied inputs")}</Button>}
    </>}>{uiText("Some inputs or runtime choices need attention before saving or running.")}</InlineNotice>}
    {onReviewAssistant || conflicts.length ? <InlineNotice tone={conflicts.length ? "warning" : "info"}
      actions={onReviewAssistant ? <Button onClick={onReviewAssistant}>{uiText("Review saved draft")}</Button> : undefined}>
      {onReviewAssistant ? <p>{uiText("Saved draft comparison. Publication still requires your confirmation.")}</p> : null}
      {conflicts.length ? <p>{uiText("Your unsaved edits were kept where the Assistant proposed different values. Compare them before saving.")}</p> : null}
      {conflicts.map((path) => <Button variant="ghost" key={path} onClick={() => onOpenPath(path)}>{labelForPath(path)}</Button>)}
    </InlineNotice> : null}
  </>;
}

/** The trial-run task: prefills the draft trial and the first published run. */
export function AgentTrialTask({
  value,
  onChange,
  agentContext,
}: {
  value: string;
  onChange: (value: string) => void;
  agentContext?: { name?: string; system?: string; tools?: unknown };
}) {
  useTranslationUpdates();
  const context = agentContext ?? {};
  return <section className="agent-trial-task ui-card">
    <AgentInlineAssist<"trial_task">
      kind="trial_task"
      targetField="trial_task"
      current={{ trial_task: value, ...context }}
      values={{ trial_task: value }}
      hasContent={Boolean(value.trim())}
      defaultEmptyInstruction="Draft a concise, realistic normal trial task that exercises this Agent's main instructions and tools."
      quickActions={[{
        id: "boundary_case",
        label: uiText("Boundary task"),
        instruction: "Draft a concise edge-case or boundary-condition trial task to verify constraints and error handling.",
      }]}
      presets={[
        {
          id: "normal_case",
          label: uiText("Normal test task"),
          description: uiText("Realistic happy-path scenario exercising the Agent's core role."),
          instruction: "Draft a concise, realistic normal trial task that exercises this Agent's main instructions and tools.",
        },
        {
          id: "boundary_case",
          label: uiText("Boundary test task"),
          description: uiText("Edge case or guardrail check to test safe refusal and error handling."),
          instruction: "Draft a concise edge-case or boundary-condition trial task to verify constraints and error handling.",
        },
      ]}
      allowCustomInstruction
      triggerLabels={{ generate: uiText("Generate trial task"), optimize: uiText("AI Trial Task") }}
      normalizeProposal={(proposal) => normalizeSingleFieldProposal(proposal, "trial_task", uiText("Trial task"), ["task", "prompt"])}
      onApply={(applied) => { if (applied.trial_task !== undefined) onChange(applied.trial_task); }}
      onUndo={(previous) => { if (previous.trial_task !== undefined) onChange(previous.trial_task); }}
      copilotContext={{
        buildMessage: ({ error }) =>
          `Help write a realistic trial task for Agent "${context.name || "this Agent"}".${error ? ` Inline assist note: ${error}` : ""}`,
      }}
    />
    <TextAreaField label={uiText("Trial task")} rows={3} value={value}
      placeholder={uiText("Describe the result you need and include a small sample or the information to check.")}
      hint={uiText("Try run creates a draft Session. Find it under Sessions with the Draft trial runs filter.")}
      onChange={(event) => onChange(event.target.value)} />
  </section>;
}
