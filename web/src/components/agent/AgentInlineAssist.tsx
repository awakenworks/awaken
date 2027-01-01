// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Stateless inline AI assist wrapper over POST /v1/config/assist/suggest; never writes persisted config or bypasses explicit operator review.
import { useCallback, useLayoutEffect, useMemo, useRef, useState, type KeyboardEvent, type ReactNode } from "react";
import { useAwakenObjectPatch, type AiFieldPatch, type AiPatchProposal, type AwakenObjectPatchRequest } from "@awaken/ai-sdk-react";
import { useAiPatchSession, type AiAssistPreset, type AiPatchUndoSnapshot } from "@awaken/ui/headless";
import { AiAssistTrigger, AiPatchPreview, AiUndoStrip, type AiAssistTriggerLabels, type AiAssistTriggerRequest, type AiPatchPreviewLabels, type AiUndoStripLabels } from "@awaken/ui/ai";
import { Button } from "@awaken/ui/core";
import { Sparkles } from "@awaken/ui/icons";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { getToken, ws } from "../../lib/api/client";
import { ASSISTANT_REQUEST_EVENT } from "../../lib/assistant-events";
import type { AgentConfig } from "../../lib/api/types";
import type { SmMachine } from "./state-machine-presets";

export type AssistSuggestKind =
  | "agent_co_optimize"
  | "field_optimize"
  | "trial_task"
  | "state_machine"
  | "schedule_parse"
  | "skill_draft";

/** Wire payload combining Rust `AssistSuggestRequest` and `AwakenObjectPatchRequest`. */
export interface AssistSuggestPayload<TKey extends string = string> extends AwakenObjectPatchRequest<TKey> {
  readonly kind: AssistSuggestKind;
  readonly current: Readonly<Record<string, unknown>>;
  readonly target_field?: string;
  readonly preset_id?: string;
}

export interface ParsedAssistError {
  readonly code?: string;
  readonly status?: number;
  readonly message: string;
  readonly isModelUnavailable: boolean;
}

export interface AssistQuickAction {
  readonly id: string;
  readonly label: string;
  readonly instruction: string;
}

export interface AssistInlinePromptConfig {
  readonly placeholder: string;
  readonly submitLabel: string;
  readonly ariaLabel?: string;
}

export interface AssistCopilotContext<TKey extends string = string> {
  readonly targetAgentId?: string;
  readonly buildMessage: (context: { readonly proposal: AiPatchProposal<TKey> | null; readonly error: string | null }) => string;
}

export interface AgentInlineAssistProps<TKey extends string = string> {
  readonly kind: AssistSuggestKind;
  readonly current: Readonly<Record<string, unknown>>;
  readonly values: Readonly<Partial<Record<TKey, string>>>;
  readonly targetField?: string;
  readonly hasContent?: boolean;
  readonly defaultEmptyInstruction?: string;
  readonly presets?: readonly AiAssistPreset[];
  readonly quickActions?: readonly AssistQuickAction[];
  readonly allowCustomInstruction?: boolean;
  readonly inlinePrompt?: AssistInlinePromptConfig;
  readonly disabled?: boolean;
  readonly triggerLabels?: AiAssistTriggerLabels;
  readonly previewLabels?: AiPatchPreviewLabels;
  readonly undoLabels?: AiUndoStripLabels;
  readonly normalizeProposal?: (proposal: AiPatchProposal<string>) => AiPatchProposal<TKey>;
  readonly renderPreviewExtra?: (proposal: AiPatchProposal<TKey>) => ReactNode;
  readonly onApply: (appliedValues: Readonly<Partial<Record<TKey, string>>>, patches: readonly AiFieldPatch<TKey>[]) => void;
  readonly onUndo: (previousValues: Readonly<Partial<Record<TKey, string>>>, snapshot: AiPatchUndoSnapshot<TKey>) => void;
  readonly onManageModels?: () => void;
  readonly onContinueInCopilot?: (context: { readonly proposal: AiPatchProposal<TKey> | null; readonly error: string | null }) => void;
  readonly copilotContext?: AssistCopilotContext<TKey>;
  readonly api?: string;
  readonly fetch?: typeof globalThis.fetch;
  readonly className?: string;
  readonly leading?: ReactNode;
}

export function assistSuggestApiPath(): string {
  return ws("/v1/config/assist/suggest");
}

export function assistRequestHeaders(): Record<string, string> {
  const token = getToken();
  return token ? { authorization: `Bearer ${token}` } : {};
}

export function buildAssistRequestPayload<TKey extends string = string>({
  kind,
  current,
  values,
  targetField,
  presetId,
  instruction,
}: {
  readonly kind: AssistSuggestKind;
  readonly current: Readonly<Record<string, unknown>>;
  readonly values: Readonly<Partial<Record<TKey, string>>>;
  readonly targetField?: string;
  readonly presetId?: string;
  readonly instruction?: string;
}): AssistSuggestPayload<TKey> {
  const trimmedInstruction = instruction?.trim();
  return {
    kind,
    current,
    ...(targetField ? { target_field: targetField } : {}),
    ...(presetId ? { preset_id: presetId, preset: presetId } : {}),
    ...(trimmedInstruction ? { instruction: trimmedInstruction } : {}),
    surface: kind,
    fields: values,
  };
}

export function parseAssistError(error: Error | undefined): ParsedAssistError | null {
  if (!error) return null;
  const raw = error.message?.trim() ?? "";
  let code: string | undefined;
  let status: number | undefined;
  let detail: string | undefined;
  if (raw.startsWith("{")) {
    try {
      const parsed = JSON.parse(raw) as Record<string, unknown>;
      if (typeof parsed.code === "string") code = parsed.code;
      if (typeof parsed.status === "number") status = parsed.status;
      for (const key of ["detail", "message", "title"] as const) {
        if (!detail && typeof parsed[key] === "string" && parsed[key].trim()) detail = parsed[key].trim();
      }
      if (!code && parsed.error && typeof parsed.error === "object") {
        const inner = parsed.error as Record<string, unknown>;
        if (typeof inner.type === "string") code = inner.type;
        if (!detail && typeof inner.message === "string") detail = inner.message.trim();
      }
    } catch { /* non-JSON error text falls through */ }
  }
  const isModelUnavailable =
    code === "assist_model_unavailable"
    || status === 409
    || /assist_model_unavailable|no runnable model|no active provider model/i.test(raw);
  if (isModelUnavailable) {
    return {
      code: code ?? "assist_model_unavailable",
      status: status ?? 409,
      isModelUnavailable: true,
      message: detail
        ? uiText("No model is ready for inline AI suggestions ({value0}). Configure a model or continue in Copilot.", { values: { value0: detail } })
        : uiText("No model is ready for inline AI suggestions. Configure a runnable model or continue in Copilot."),
    };
  }
  return {
    ...(code ? { code } : {}),
    ...(status !== undefined ? { status } : {}),
    isModelUnavailable: false,
    message: detail || raw || uiText("Inline AI suggestion failed. You can retry or keep editing manually."),
  };
}

export function dispatchContinueInCopilot({ targetAgentId, message }: { readonly targetAgentId?: string; readonly message: string }): void {
  if (typeof window === "undefined") return;
  const requestId = typeof globalThis.crypto?.randomUUID === "function" ? globalThis.crypto.randomUUID() : `assist-${Date.now()}`;
  window.dispatchEvent(new CustomEvent(ASSISTANT_REQUEST_EVENT, {
    detail: { requestId, ...(targetAgentId ? { targetAgentId } : {}), message },
  }));
}

export type AgentCoOptimizeField = "name" | "id" | "description" | "system";

const AGENT_FIELD_ALIASES: Readonly<Record<string, AgentCoOptimizeField>> = {
  name: "name",
  display_name: "name",
  title: "name",
  id: "id",
  agent_id: "id",
  description: "description",
  system: "system",
  system_prompt: "system",
  instructions: "system",
};

const AGENT_FIELD_LABELS: Readonly<Record<AgentCoOptimizeField, string>> = {
  name: "Name",
  id: "Agent ID",
  description: "Description",
  system: "System instructions",
};

export function agentCoOptimizePresets(): readonly AiAssistPreset[] {
  return [
    {
      id: "structure_clarify",
      label: uiText("Structure & clarify"),
      description: uiText("Organize role, workflow steps, and output expectations."),
      instruction: "Structure and clarify the system instructions, description, and name so the Agent's role, steps, and output format are clear.",
    },
    {
      id: "safety_guardrails",
      label: uiText("Add safety guardrails"),
      description: uiText("Add scope limits, confirmation rules, and error handling."),
      instruction: "Add concise safety guardrails, explicit boundaries, and safe failure-handling rules to the system instructions.",
    },
    {
      id: "make_concise",
      label: uiText("Make concise"),
      description: uiText("Tighten wording while keeping essential behavior."),
      instruction: "Make the system instructions and description more concise without losing essential requirements.",
    },
  ];
}

export function normalizeAgentCoOptimizeProposal(
  proposal: AiPatchProposal<string>,
  isNew: boolean,
): AiPatchProposal<AgentCoOptimizeField> {
  const patches: AiFieldPatch<AgentCoOptimizeField>[] = [];
  const seen = new Set<AgentCoOptimizeField>();
  for (const patch of proposal.patches) {
    const mapped = AGENT_FIELD_ALIASES[patch.field.trim().toLowerCase()];
    if (!mapped || (mapped === "id" && !isNew) || seen.has(mapped)) continue;
    seen.add(mapped);
    patches.push({ ...patch, field: mapped, label: uiText(AGENT_FIELD_LABELS[mapped]) });
  }
  return { ...proposal, patches };
}

export function agentCoOptimizeValues(config: AgentConfig, isNew: boolean): Partial<Record<AgentCoOptimizeField, string>> {
  return {
    name: config.name ?? "",
    ...(isNew ? { id: config.id } : {}),
    description: config.description ?? "",
    system: config.system ?? "",
  };
}

export function agentPatchFromCoOptimizeValues(
  values: Readonly<Partial<Record<AgentCoOptimizeField, string>>>,
  isNew: boolean,
): Partial<AgentConfig> {
  const next: Partial<AgentConfig> = {};
  if (values.name !== undefined) next.name = values.name;
  if (isNew && values.id !== undefined) next.id = values.id;
  if (values.description !== undefined) next.description = values.description;
  if (values.system !== undefined) next.system = values.system;
  return next;
}

export function agentCoOptimizeAssistProps({
  config,
  isNew,
  selectedToolIds,
  onPatch,
  onManageModels,
}: {
  readonly config: AgentConfig;
  readonly isNew: boolean;
  readonly selectedToolIds: readonly string[];
  readonly onPatch: (patch: Partial<AgentConfig>) => void;
  readonly onManageModels: () => void;
}): Omit<AgentInlineAssistProps<AgentCoOptimizeField>, "kind"> {
  const values = agentCoOptimizeValues(config, isNew);
  return {
    current: { ...values, tools: selectedToolIds },
    values,
    hasContent: Boolean(config.system?.trim()),
    defaultEmptyInstruction: "Generate clear system instructions, description, and consistent name/id from the Agent's title and selected tools.",
    presets: agentCoOptimizePresets(),
    allowCustomInstruction: true,
    triggerLabels: { generate: uiText("Generate from title & tools"), optimize: uiText("AI Optimize") },
    normalizeProposal: (proposal) => normalizeAgentCoOptimizeProposal(proposal, isNew),
    onApply: (applied) => onPatch(agentPatchFromCoOptimizeValues(applied, isNew)),
    onUndo: (previous) => onPatch(agentPatchFromCoOptimizeValues(previous, isNew)),
    onManageModels,
    copilotContext: {
      targetAgentId: isNew ? undefined : config.id,
      buildMessage: ({ error }) =>
        `Help refine Agent "${config.name || config.id || "draft"}" identity and system instructions.${error ? ` Inline assist note: ${error}` : ""}`,
    },
  };
}

export function normalizeSingleFieldProposal<TKey extends string>(
  proposal: AiPatchProposal<string>,
  targetField: TKey,
  label: string,
  aliases: readonly string[] = [],
): AiPatchProposal<TKey> {
  const accepted = new Set([targetField.toLowerCase(), ...aliases.map((item) => item.toLowerCase())]);
  const matched = proposal.patches.find((patch) => accepted.has(patch.field.trim().toLowerCase())) ?? proposal.patches[0];
  if (!matched) return { ...proposal, patches: [] };
  return {
    ...proposal,
    patches: [{ ...matched, field: targetField, label: matched.label.trim() ? matched.label : label }],
  };
}

export type ScheduleAssistField = "expression" | "timezone";

export function normalizeScheduleProposal(proposal: AiPatchProposal<string>): AiPatchProposal<ScheduleAssistField> {
  const patches: AiFieldPatch<ScheduleAssistField>[] = [];
  const seen = new Set<ScheduleAssistField>();
  for (const patch of proposal.patches) {
    const key = patch.field.trim().toLowerCase();
    const mapped: ScheduleAssistField | null =
      key === "cron" || key === "expression" ? "expression" : key === "timezone" || key === "tz" ? "timezone" : null;
    if (!mapped || seen.has(mapped)) continue;
    seen.add(mapped);
    patches.push({ ...patch, field: mapped, label: mapped === "expression" ? uiText("Cron expression") : uiText("Timezone") });
  }
  return { ...proposal, patches };
}

/** Parse a state-machine proposal JSON payload into valid `SmMachine` entries for diagram preview and append. */
export function parseStateMachineMachines(rawJson: string): SmMachine[] | null {
  try {
    const parsed = JSON.parse(rawJson) as unknown;
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return null;
    const machines = (parsed as { machines?: unknown }).machines;
    if (!Array.isArray(machines) || machines.length === 0) return null;
    const valid: SmMachine[] = [];
    for (const item of machines) {
      if (!item || typeof item !== "object" || Array.isArray(item)) return null;
      const machine = item as Record<string, unknown>;
      if (typeof machine.name !== "string" || !machine.name.trim()) return null;
      if (typeof machine.initial !== "string" || !machine.initial.trim()) return null;
      if (machine.transitions !== undefined && !Array.isArray(machine.transitions)) return null;
      const checkedTransitions: SmMachine["transitions"] = [];
      for (const rawTransition of (machine.transitions as unknown[] | undefined) ?? []) {
        if (!rawTransition || typeof rawTransition !== "object" || Array.isArray(rawTransition)) return null;
        const t = rawTransition as Record<string, unknown>;
        const onOk = (typeof t.on === "string" && t.on.trim().length > 0)
          || (Boolean(t.on) && typeof t.on === "object" && typeof (t.on as { event?: unknown }).event === "string" && ((t.on as { event: string }).event.trim().length > 0));
        const fromOk = (typeof t.from === "string" && t.from.trim().length > 0)
          || (Array.isArray(t.from) && t.from.length > 0 && t.from.every((s) => typeof s === "string" && s.trim().length > 0));
        if (!onOk || !fromOk || typeof t.to !== "string" || !t.to.trim()) return null;
        checkedTransitions.push(t as unknown as SmMachine["transitions"][number]);
      }
      valid.push({ ...(machine as unknown as SmMachine), transitions: checkedTransitions });
    }
    return valid;
  } catch {
    return null;
  }
}

export default function AgentInlineAssist<TKey extends string = string>({
  kind,
  current,
  values,
  targetField,
  hasContent = false,
  defaultEmptyInstruction,
  presets,
  quickActions,
  allowCustomInstruction = false,
  inlinePrompt,
  disabled = false,
  triggerLabels,
  previewLabels,
  undoLabels,
  normalizeProposal,
  renderPreviewExtra,
  onApply,
  onUndo,
  onManageModels,
  onContinueInCopilot,
  copilotContext,
  api,
  fetch: customFetch,
  className,
  leading,
}: AgentInlineAssistProps<TKey>) {
  useTranslationUpdates();
  const [promptText, setPromptText] = useState("");
  const currentRef = useRef(current);
  const valuesRef = useRef(values);
  useLayoutEffect(() => {
    currentRef.current = current;
    valuesRef.current = values;
  });

  const patchHook = useAwakenObjectPatch<string>({
    api: api ?? assistSuggestApiPath(),
    headers: assistRequestHeaders,
    credentials: "same-origin",
    sourceLabel: uiText("AI Proposal"),
    ...(customFetch ? { fetch: customFetch } : {}),
  });

  const normalizedProposal = useMemo<AiPatchProposal<TKey> | null>(() => {
    if (!patchHook.proposal) return null;
    return normalizeProposal ? normalizeProposal(patchHook.proposal) : (patchHook.proposal as AiPatchProposal<TKey>);
  }, [normalizeProposal, patchHook.proposal]);

  const parsedError = useMemo(() => parseAssistError(patchHook.error), [patchHook.error]);

  const handleRefine = useCallback((instruction: string) => {
    patchHook.refine(instruction, {
      kind,
      current: currentRef.current,
      fields: valuesRef.current,
      ...(targetField ? { target_field: targetField } : {}),
    } as Partial<AwakenObjectPatchRequest<string>>);
  }, [kind, patchHook, targetField]);

  const session = useAiPatchSession<TKey>({
    proposal: normalizedProposal,
    streaming: patchHook.isLoading,
    error: parsedError?.message ?? null,
    getCurrentValues: () => valuesRef.current,
    onApply,
    onUndo,
    onRefine: handleRefine,
  });

  const triggerRequest = useCallback((request: AiAssistTriggerRequest) => {
    if (disabled || patchHook.isLoading) return;
    session.clearUndo();
    const instruction = request.instruction ?? (!hasContent ? defaultEmptyInstruction : undefined);
    patchHook.submit(buildAssistRequestPayload({
      kind,
      current: currentRef.current,
      values: valuesRef.current,
      targetField,
      presetId: request.presetId,
      instruction,
    }));
  }, [defaultEmptyInstruction, disabled, hasContent, kind, patchHook, session, targetField]);

  const submitInlinePrompt = useCallback(() => {
    const trimmed = promptText.trim();
    if (!trimmed || disabled || patchHook.isLoading) return;
    triggerRequest({ instruction: trimmed });
  }, [disabled, patchHook.isLoading, promptText, triggerRequest]);

  const handleInlineKeyDown = (event: KeyboardEvent<HTMLInputElement>) => {
    if (event.key === "Enter") { event.preventDefault(); submitInlinePrompt(); }
  };

  const handleDismiss = useCallback(() => { session.dismiss(); patchHook.clear(); }, [patchHook, session]);
  const handleCancel = useCallback(() => { patchHook.stop(); patchHook.clear(); }, [patchHook]);

  const handleContinue = useMemo(() => {
    if (onContinueInCopilot) return () => onContinueInCopilot({ proposal: session.proposal, error: session.error });
    if (copilotContext) {
      return () => dispatchContinueInCopilot({
        targetAgentId: copilotContext.targetAgentId,
        message: copilotContext.buildMessage({ proposal: session.proposal, error: session.error }),
      });
    }
    return undefined;
  }, [copilotContext, onContinueInCopilot, session.error, session.proposal]);

  return (
    <div className={className ? `ui-stack ${className}` : "ui-stack"} data-assist-kind={kind}>
      {inlinePrompt ? (
        <div className="row" style={{ gap: 6, flexWrap: "wrap", alignItems: "center" }}>
          {leading}
          <input
            type="text"
            className="ui-input"
            style={{ flex: 1, minWidth: 200 }}
            aria-label={inlinePrompt.ariaLabel ?? inlinePrompt.placeholder}
            placeholder={inlinePrompt.placeholder}
            disabled={disabled || patchHook.isLoading}
            value={promptText}
            onChange={(event) => setPromptText(event.target.value)}
            onKeyDown={handleInlineKeyDown}
          />
          <Button
            type="button"
            size="sm"
            variant="secondary"
            icon={<Sparkles size={14} />}
            loading={patchHook.isLoading}
            disabled={disabled || promptText.trim().length === 0}
            onClick={submitInlinePrompt}
          >
            {inlinePrompt.submitLabel}
          </Button>
        </div>
      ) : (
        <div className="row" style={{ gap: 6, flexWrap: "wrap", alignItems: "center", justifyContent: leading ? "space-between" : "flex-end" }}>
          {leading}
          <div className="row" style={{ gap: 6, flexWrap: "wrap", alignItems: "center" }}>
            <AiAssistTrigger
              hasContent={hasContent}
              presets={presets}
              allowCustomInstruction={allowCustomInstruction}
              loading={patchHook.isLoading}
              disabled={disabled}
              labels={triggerLabels}
              onTrigger={triggerRequest}
            />
            {!hasContent && quickActions?.map((action) => (
              <Button
                key={action.id}
                type="button"
                size="sm"
                variant="ghost"
                disabled={disabled || patchHook.isLoading}
                onClick={() => triggerRequest({ presetId: action.id, instruction: action.instruction })}
              >
                {action.label}
              </Button>
            ))}
          </div>
        </div>
      )}

      <AiPatchPreview
        status={session.status}
        proposal={session.proposal}
        selectedFields={session.selectedFields}
        onToggleField={session.toggleField}
        onSelectAll={session.selectAll}
        onClearAll={session.clearAll}
        onApply={() => { session.applySelected(); }}
        onRetry={patchHook.retry}
        onDismiss={handleDismiss}
        onCancel={handleCancel}
        onRefine={session.submitRefinement}
        onContinueInCopilot={handleContinue}
        error={session.error}
        labels={previewLabels}
      />

      {session.status === "reviewing" && session.proposal && renderPreviewExtra ? renderPreviewExtra(session.proposal) : null}

      {session.status === "error" && parsedError?.isModelUnavailable && onManageModels ? (
        <div className="row" style={{ gap: 6 }}>
          <Button type="button" size="sm" variant="secondary" onClick={onManageModels}>
            {uiText("Manage models")}
          </Button>
        </div>
      ) : null}

      {session.status === "applied" && session.undoSnapshot ? (
        <AiUndoStrip
          appliedCount={session.undoSnapshot.appliedCount}
          onUndo={() => { session.undoLastApply(); }}
          onDismiss={session.clearUndo}
          labels={undoLabels}
        />
      ) : null}
    </div>
  );
}
