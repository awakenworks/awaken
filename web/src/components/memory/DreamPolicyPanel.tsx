// @formal surface requirement=product.dream.dream_job
// @formal reason: Dream scheduling policy authoring is a browser effect boundary, not lifecycle proof.
import { useCapabilities } from "../../lib/useCapabilities";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { Button, Card, InlineNotice, Switch } from "@awaken/ui/core";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useState } from "react";
import type { DreamPolicy, DreamPolicyConfig } from "../../lib/api/types";
import { api, managedModelsQuery, ws } from "../../lib/api/client";
import { readyDreamModels } from "../../lib/dreams";
import { useApp } from "../../lib/app-state";
import { formatDateTime } from "../../lib/format";
import { SelectField, TextAreaField, TextField, useToast } from "../ui";

interface DreamPolicyEditorState {
  storeId: string;
  baseline: DreamPolicyConfig;
  draft: DreamPolicyConfig;
  conflict: boolean;
}

function policyConfig(policy: DreamPolicy): DreamPolicyConfig {
  const { enabled, interval_seconds, min_new_sessions, max_sessions, model, instructions } = policy;
  return { enabled, interval_seconds, min_new_sessions, max_sessions, model, instructions };
}

function samePolicyConfig(left: DreamPolicyConfig, right: DreamPolicyConfig): boolean {
  return left.enabled === right.enabled
    && left.interval_seconds === right.interval_seconds
    && left.min_new_sessions === right.min_new_sessions
    && left.max_sessions === right.max_sessions
    && left.model.id === right.model.id
    && (left.model.speed ?? null) === (right.model.speed ?? null)
    && (left.instructions ?? null) === (right.instructions ?? null);
}

/** One editor owner: background reads advance only the baseline while local
 * edits survive; only a changed server configuration creates a conflict. */
export function receiveDreamPolicy(current: DreamPolicyEditorState | null, storeId: string, policy: DreamPolicy): DreamPolicyEditorState {
  const incoming = policyConfig(policy);
  if (!current || current.storeId !== storeId) {
    return { storeId, baseline: incoming, draft: incoming, conflict: false };
  }
  if (samePolicyConfig(current.baseline, incoming)) return current;
  const dirty = !samePolicyConfig(current.draft, current.baseline);
  return {
    storeId,
    baseline: incoming,
    draft: dirty ? current.draft : incoming,
    conflict: dirty,
  };
}

/** A PUT owns its frozen submitted body; a later keystroke cannot be replaced
 * by its ACK or a late response for a different MemoryStore. */
export function acknowledgeDreamPolicy(current: DreamPolicyEditorState | null, storeId: string, submitted: DreamPolicyConfig, result: DreamPolicy): DreamPolicyEditorState | null {
  if (!current || current.storeId !== storeId) return current;
  const baseline = policyConfig(result);
  return {
    ...current,
    baseline,
    draft: samePolicyConfig(current.draft, submitted) ? baseline : current.draft,
  };
}

export default function DreamPolicyPanel({ storeId }: { storeId: string }) {
  useTranslationUpdates();
  const app = useApp();
  const toast = useToast();
  const qc = useQueryClient();
  const base = ws(`/v1/awaken/memory-stores/${encodeURIComponent(storeId)}/dream-policy`);
  const policy = useQuery({ queryKey: ["dream-policy", base], queryFn: () => api.get<DreamPolicy>(base) });
  const capabilities = useCapabilities();
  const executableModels = useQuery(managedModelsQuery());
  const models = readyDreamModels(capabilities.data?.dreams?.supported_models ?? [], executableModels.data?.data);
  const [editor, setEditor] = useState<DreamPolicyEditorState | null>(null);
  useEffect(() => {
    if (policy.data) setEditor((current) => receiveDreamPolicy(current, storeId, policy.data));
  }, [policy.data, storeId]);
  const save = useMutation({
    mutationFn: (submitted: DreamPolicyConfig) => api.put<DreamPolicy>(base, submitted),
    onSuccess: (result, submitted) => {
      setEditor((current) => acknowledgeDreamPolicy(current, storeId, submitted, result));
      qc.setQueryData(["dream-policy", base], result);
      toast.ok(uiText("Dream automation saved."));
    },
    onError: (error) => toast.err(error),
  });
  const failure = policy.error instanceof Error
    ? <ApiProblemNotice error={policy.error} actions={<Button onClick={() => void policy.refetch()}>{uiText("Try again")}</Button>} />
    : null;
  const visibleEditor = editor?.storeId === storeId ? editor : null;
  if (failure && !visibleEditor) return <Card>{failure}</Card>;
  if (policy.isLoading || !visibleEditor) return <Card><span className="mut">{uiText("Loading automation…")}</span></Card>;
  const draft = visibleEditor.draft;
  const patchDraft = (patch: Partial<DreamPolicyConfig>) => setEditor((current) =>
    current?.storeId === storeId ? { ...current, draft: { ...current.draft, ...patch } } : current);
  return <div className="stack">
    {failure}
    {visibleEditor.conflict && <InlineNotice tone="warning" title={uiText("Automation changed on the server")}
      actions={<><Button variant="secondary" onClick={() => setEditor((current) =>
        current?.storeId === storeId ? { ...current, draft: current.baseline, conflict: false } : current)}>{uiText("Use server settings")}</Button>
        <Button variant="secondary" onClick={() => setEditor((current) =>
          current?.storeId === storeId ? { ...current, conflict: false } : current)}>{uiText("Keep my edits and allow save")}</Button></>}>
      {uiText("Your unsaved edits are preserved. Saving them may replace newer server settings; review before choosing.")}
    </InlineNotice>}
    <Card>
      <div className="row" style={{ justifyContent: "space-between" }}>
        <div><strong>{uiText("Automatic Dream")}</strong><div className="mut">{uiText("Periodically synthesize new completed Sessions into a new reviewable store.")}</div></div>
        <Switch checked={draft.enabled} onChange={(event) => patchDraft({ enabled: event.target.checked })} aria-label={uiText("Enable automatic Dream")} />
      </div>
    </Card>
    <div className="form-grid-2">
      <TextField label={uiText("Run every (hours)")} type="number" min={1} value={Math.max(1, Math.round(draft.interval_seconds / 3600))} onChange={(event) => patchDraft({ interval_seconds: Math.max(3600, Number(event.target.value) * 3600) })} />
      <SelectField label={uiText("Model")} value={draft.model.id} onChange={(event) => patchDraft({ model: { id: event.target.value, speed: "standard" } })}>
        {models.map((model) => <option key={model} value={model}>{model}</option>)}
      </SelectField>
      <TextField label={uiText("Minimum new Sessions")} type="number" min={1} max={draft.max_sessions} value={draft.min_new_sessions} onChange={(event) => patchDraft({ min_new_sessions: Number(event.target.value) })} />
      <TextField label={uiText("Maximum Sessions per Dream")} type="number" min={draft.min_new_sessions} max={capabilities.data?.dreams?.max_sessions ?? 100} value={draft.max_sessions} onChange={(event) => patchDraft({ max_sessions: Number(event.target.value) })} />
    </div>
    <TextAreaField label={uiText("Recurring guidance")} rows={7} value={draft.instructions ?? ""} onChange={(event) => patchDraft({ instructions: event.target.value || null })} />
    <Card>
      <div className="dream-review-grid">
        <span className="mut">{uiText("Next check")}</span><span>{(policy.data?.next_due_at ? formatDateTime(policy.data.next_due_at, app.locale) : uiText("After enabling"))}</span>
        <span className="mut">{uiText("Last successful cutoff")}</span><span>{(policy.data?.last_completed_cutoff_at ? formatDateTime(policy.data.last_completed_cutoff_at, app.locale) : uiText("Never"))}</span>
      </div>
      <p className="mut">{uiText("Only a successful Dream advances the cutoff. Failed or canceled evidence is retried on a later cycle.")}</p>
    </Card>
    <div className="row" style={{ justifyContent: "flex-end" }}>
      <Button disabled={policy.isFetching} onClick={() => void policy.refetch()}>{uiText("Check for server updates")}</Button>
      <Button variant="primary" disabled={save.isPending || visibleEditor.conflict || Boolean(policy.error) || !draft.model.id || draft.min_new_sessions < 1 || draft.min_new_sessions > draft.max_sessions} onClick={() => save.mutate(draft)}>{uiText("Save automation")}</Button>
    </div>
  </div>;
}
