// @formal surface requirement=control.admin_publication.audited_publication
// @formal reason: Draft review coordinates publication requests and cache state; commit atomicity is not
// @formal reason: proved here.
import { useEffect, useLayoutEffect, useRef, useState, type Dispatch, type SetStateAction } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { agentConfigQuery, agentResourcesQuery, api, ws } from "../../lib/api/client";
import type { AgentConfig, ValidationIssue, ValidationResult } from "../../lib/api/types";
import { diffConfig } from "../../lib/config-diff";
import { assistantDraftReviewChanges, assistantReviewFieldPaths, chooseAssistantDraftValue, configurationPathsOverlap, mergeAssistantDraft } from "./assistantDraftChanges";
import {
  AGENT_DRAFT_CHANGED_EVENT,
  ASSISTANT_REQUEST_EVENT,
  ASSISTANT_SETTLED_EVENT,
  type AgentDraftChangedDetail,
  type AssistantSettledDetail,
} from "../../lib/assistant-events";

export type ReviewStatus = "idle" | "saving" | "validating" | "fixing" | "ready" | "needs_input";

export interface AssistantDraftReviewSnapshot {
  readonly before: Readonly<AgentConfig>;
  readonly saved: Readonly<AgentConfig>;
  readonly workspaceId: string;
  readonly agentId: string;
  readonly sequence: number;
  readonly resources: boolean;
  readonly paths: readonly string[];
}

interface DraftReviewOptions {
  workspaceId: string;
  agentId: string;
  config: AgentConfig;
  dirty: boolean;
  canSave: boolean;
  readyModels: number;
  savedDraftAvailable: boolean;
  blank: AgentConfig;
  setConfig: Dispatch<SetStateAction<AgentConfig>>;
  setDirty: Dispatch<SetStateAction<boolean>>;
  onIssues: (issues: ValidationIssue[]) => void;
  onChecked: (valid: boolean) => void;
  onOpenPublish: () => void;
  saveConfig: () => Promise<void>;
  saveResources: () => Promise<void>;
  onError: (error: unknown) => void;
}

/** Coordinates the reversible Draft workflow. The config plane remains authoritative:
 * local edits are saved before compile, Assistant tool completion triggers a re-read,
 * and only a clean Draft can open the irreversible Publish confirmation. */
export function useAgentDraftReview(options: DraftReviewOptions) {
  const qc = useQueryClient();
  const [status, setStatus] = useState<ReviewStatus>("idle");
  const [changedPaths, setChangedPaths] = useState<string[]>([]);
  const [conflictPaths, setConflictPaths] = useState<string[]>([]);
  const [assistantReview, setAssistantReview] = useState<AssistantDraftReviewSnapshot>();
  const assistantBaseline = assistantReview?.saved;
  const manualPaths = useRef(new Set<string>());
  const refreshSequence = useRef(0);
  const editSequence = useRef(0);
  const configRef = useRef(options.config);
  const dirtyRef = useRef(options.dirty);
  const prevDirtyProp = useRef(options.dirty);
  const optionsRef = useRef(options);
  const repairInFlight = useRef(false);
  const draftRefreshInFlight = useRef(false);
  const publishPreparationInFlight = useRef(false);
  const repairAttempts = useRef(0);
  const observeSavedDraft = useRef<((detail: AgentDraftChangedDetail, cause: "operation" | "read") => void) | undefined>(undefined);
  const reviewScopeIsCurrent = (evidence: AssistantDraftReviewSnapshot | undefined): evidence is AssistantDraftReviewSnapshot =>
    Boolean(evidence && optionsRef.current.workspaceId === evidence.workspaceId && optionsRef.current.agentId === evidence.agentId);

  // Keep optionsRef/configRef/dirtyRef synchronized in a layout effect rather
  // than during render: layout effects commit synchronously before paint (so an
  // immediate Publish click after `new` -> `<id>` commits still sees the latest
  // `agentId`/`workspaceId`/`config` before passive `useEffect` hooks run),
  // while uncommitted concurrent `startTransition` renders (such as React
  // Router route transitions whose transient render computes `canSave: false`)
  // never mutate refs read by event handlers on the still-committed DOM.
  useLayoutEffect(() => {
    optionsRef.current = options;
    configRef.current = options.config;
    if (prevDirtyProp.current !== options.dirty) {
      prevDirtyProp.current = options.dirty;
      dirtyRef.current = options.dirty;
    }
  });

  const reset = () => {
    refreshSequence.current += 1;
    manualPaths.current.clear();
    setConflictPaths([]);
    setAssistantReview(undefined);
    dirtyRef.current = false;
    repairInFlight.current = false;
    draftRefreshInFlight.current = false;
    publishPreparationInFlight.current = false;
    repairAttempts.current = 0;
    setChangedPaths([]);
    setStatus("idle");
  };

  const onManualEdit = (paths: string[]) => {
    editSequence.current += 1;
    paths.forEach((path) => manualPaths.current.add(path));
    dirtyRef.current = true;
    setStatus("idle");
    setChangedPaths((current) => current.filter((path) =>
      !paths.some((authored) => path === authored || path.startsWith(`${authored}.`))));
  };

  const markSaved = () => {
    manualPaths.current.clear();
    setConflictPaths([]);
    setAssistantReview(undefined);
    dirtyRef.current = false;
  };

  const setValidationResult = (valid: boolean) => setStatus(valid ? "ready" : "needs_input");
  const markReady = () => setStatus("ready");

  const chooseAssistantValue = (field: string, source: "before" | "saved", apply: (value: Partial<AgentConfig>) => void) => {
    const evidence = assistantReview;
    if (!reviewScopeIsCurrent(evidence)
      || refreshSequence.current !== evidence.sequence || draftRefreshInFlight.current) return;
    const next = chooseAssistantDraftValue(configRef.current, evidence.before, evidence.saved, field, source, evidence.paths);
    if (next === configRef.current) return;
    const paths = assistantReviewFieldPaths(field);
    // The editor's original patch callback owns ordinary human edits, dirty
    // state, permission-preset invalidation and this hook's edit counter.
    apply(Object.fromEntries(paths.map(path => [path, (next as unknown as Record<string, unknown>)[path]])));
    setConflictPaths(conflicts => conflicts.filter(path => !paths.some(field => configurationPathsOverlap(path, field))));
    configRef.current = next;
  };

  const rereadSavedDraft = () => {
    const current = optionsRef.current;
    if (!current.savedDraftAvailable || current.workspaceId !== options.workspaceId
      || current.agentId !== options.agentId || draftRefreshInFlight.current) return;
    // A read after a concurrent writer is not a new Assistant operation and
    // carries no invented field provenance. It uses this same scoped reader.
    observeSavedDraft.current?.({ workspaceId: current.workspaceId, id: current.agentId, paths: [] }, "read");
  };

  const validation = useMutation({
    mutationFn: async () => {
      const current = optionsRef.current;
      const editVersion = editSequence.current;
      const context = refreshSequence.current;
      const result = await api.post<ValidationResult>(ws(`/v1/config/agents/${current.agentId}/validate`), current.config);
      return { result, editVersion, agentId: current.agentId, workspaceId: current.workspaceId, context };
    },
    onSuccess: ({ result, editVersion, agentId, workspaceId, context }) => {
      const current = optionsRef.current;
      if (current.workspaceId !== workspaceId || current.agentId !== agentId || refreshSequence.current !== context || editSequence.current !== editVersion) return;
      current.onIssues(result.issues ?? []);
      setValidationResult(result.valid);
      current.onChecked(result.valid);
    },
    onError: (error) => optionsRef.current.onError(error),
  });

  const askAgentToRepair = (found: ValidationIssue[]) => {
    const current = optionsRef.current;
    repairInFlight.current = true;
    repairAttempts.current += 1;
    setStatus("fixing");
    const summary = found.map((issue) => `${issue.path || "config"}: ${issue.message}`).join("\n");
    window.dispatchEvent(new CustomEvent(ASSISTANT_REQUEST_EVENT, {
      detail: {
        targetAgentId: current.agentId,
        requestId: `repair-${current.agentId}-${Date.now()}-${repairAttempts.current}`,
        message: [
          "Fix this saved agent Draft automatically. Keep the operator's intent, change only what is needed,",
          "call admin_patch_agent, then admin_validate_agent, and finish only when it validates. Do not publish.",
          "Validation issues:",
          summary,
        ].join("\n"),
      },
    }));
  };

  // Explicit Save and publish preparation share the same ordered persistence
  // seam. Config and resource writers remain their existing product ports.
  const saveDraft = async (dirtyOnly = false) => {
    const current = optionsRef.current;
    const editVersion = editSequence.current;
    const context = refreshSequence.current;
    const stillCurrent = () => optionsRef.current.workspaceId === current.workspaceId
      && optionsRef.current.agentId === current.agentId && refreshSequence.current === context;
    if (!dirtyOnly || dirtyRef.current) await current.saveConfig();
    if (stillCurrent()) await current.saveResources();
    return { editVersion, agentId: current.agentId, workspaceId: current.workspaceId, superseded: !stillCurrent() };
  };

  const preparePublish = async (publishPending: boolean, repairInvalid = false) => {
    const current = optionsRef.current;
    if (!current.canSave || publishPending || publishPreparationInFlight.current) return;
    publishPreparationInFlight.current = true;
    const body = { ...configRef.current, id: current.agentId };
    const reviewedEdit = editSequence.current;
    const context = refreshSequence.current;
    const stillCurrent = () => optionsRef.current.workspaceId === current.workspaceId && optionsRef.current.agentId === current.agentId
      && refreshSequence.current === context
      && editSequence.current === reviewedEdit;
    try {
      setStatus("saving");
      await saveDraft(true);
      if (!stillCurrent()) return;
      current.setDirty(false);
      dirtyRef.current = false;
      void qc.invalidateQueries({ queryKey: ["config-agents"] });
      markSaved();
      setStatus("validating");
      const result = await api.post<ValidationResult>(ws(`/v1/config/agents/${current.agentId}/validate`), body);
      if (!stillCurrent()) return;
      current.onIssues(result.issues ?? []);
      if (result.valid) {
        setStatus("ready");
        if (repairInvalid) current.onChecked(true);
        else current.onOpenPublish();
      } else if (repairInvalid && current.readyModels > 0) {
        askAgentToRepair(result.issues ?? []);
      } else {
        setStatus("needs_input");
        current.onChecked(false);
      }
    } catch (error) {
      setStatus("needs_input");
      current.onError(error);
    } finally {
      publishPreparationInFlight.current = false;
    }
  };

  useEffect(() => {
    const observeDraft = (detail: AgentDraftChangedDetail, cause: "operation" | "read") => {
      const current = optionsRef.current;
      if (!detail?.id || detail.id !== current.agentId || detail.workspaceId !== current.workspaceId) return;
      const agentId = detail.id;
      const validationPath = ws(`/v1/config/agents/${encodeURIComponent(agentId)}/validate`);
      const stillCurrent = (sequence: number) => sequence === refreshSequence.current
        && optionsRef.current.agentId === agentId && optionsRef.current.workspaceId === current.workspaceId;
      const sequence = ++refreshSequence.current;
      draftRefreshInFlight.current = true;
      setStatus("validating");
      void (async () => {
        try {
          const item = await qc.fetchQuery({ ...agentConfigQuery(current.workspaceId, agentId), staleTime: 0 });
          if (!stillCurrent(sequence)) return;
          const { published: _published, ...rest } = item;
          const saved = { ...current.blank, ...rest };
          const hintedPaths = detail.paths ?? [];
          const before = structuredClone(configRef.current);
          const merged = mergeAssistantDraft(before, saved, hintedPaths, manualPaths.current);
          const next = merged.config;
          if (hintedPaths.includes("resources") && manualPaths.current.has("resources")) merged.conflicts.push("resources");
          setConflictPaths(merged.conflicts);
          setAssistantReview({ before, saved: structuredClone(saved), workspaceId: current.workspaceId,
            agentId, sequence, resources: hintedPaths.includes("resources"), paths: [...hintedPaths] });
          const paths = hintedPaths.length > 0
            ? [...merged.applied]
            : diffConfig(configRef.current, next).map((change) => change.path);
          const pluginIds = new Set([...configRef.current.plugins, ...next.plugins]);
          for (const pluginId of pluginIds) {
            if (configRef.current.plugins.includes(pluginId) !== next.plugins.includes(pluginId)) {
              paths.push(`plugin_config.${pluginId}`);
            }
          }
          setChangedPaths(Array.from(new Set(paths)));
          current.setConfig(next);
          configRef.current = next;
          current.setDirty(dirtyRef.current);
          const checkedEdit = editSequence.current;
          if (hintedPaths.includes("resources")) {
            void qc.invalidateQueries({ queryKey: agentResourcesQuery(current.workspaceId, agentId).queryKey });
          }
          if (cause === "read") {
            // An explicit reread is only observation. It cannot continue an
            // in-flight automatic repair or certify the new local draft.
            draftRefreshInFlight.current = false;
            setStatus("idle");
            return;
          }
          const result = await api.post<ValidationResult>(validationPath, next);
          if (!stillCurrent(sequence)) return;
          // The existing edit revision, together with the refresh/context
          // sequence above, owns invalidation. A passive effect from an earlier
          // render can temporarily restore the preceding config ref after this
          // setConfig; object equality then discards a valid result forever.
          if (editSequence.current !== checkedEdit) {
            draftRefreshInFlight.current = false;
            repairInFlight.current = false;
            setStatus("idle");
            return;
          }
          current.onIssues(result.issues ?? []);
          if (result.valid) {
            const repairing = repairInFlight.current;
            repairInFlight.current = false;
            draftRefreshInFlight.current = false;
            setStatus(merged.conflicts.length ? "needs_input" : "ready");
            // Repair is an explicitly requested Draft operation, not consent
            // to publish. Return its evidence to Review; the publication
            // confirmation requires another explicit user action.
            if (repairing) current.onChecked(result.valid && !merged.conflicts.length);
          } else if (repairInFlight.current && repairAttempts.current < 3) {
            draftRefreshInFlight.current = false;
            askAgentToRepair(result.issues ?? []);
          } else {
            repairInFlight.current = false;
            draftRefreshInFlight.current = false;
            setStatus("needs_input");
          }
        } catch (error) {
          if (!stillCurrent(sequence)) return;
          repairInFlight.current = false;
          draftRefreshInFlight.current = false;
          setStatus("needs_input");
          current.onError(error);
        }
      })();
    };
    observeSavedDraft.current = observeDraft;
    const onDraftChanged = (event: Event) => observeDraft((event as CustomEvent<AgentDraftChangedDetail>).detail, "operation");
    const onAssistantSettled = (event: Event) => {
      const detail = (event as CustomEvent<AssistantSettledDetail>).detail;
      if (detail?.id !== optionsRef.current.agentId || detail.workspaceId !== optionsRef.current.workspaceId || !repairInFlight.current) return;
      const context = refreshSequence.current, attempt = repairAttempts.current;
      window.setTimeout(() => {
        if (detail.id !== optionsRef.current.agentId || detail.workspaceId !== optionsRef.current.workspaceId
          || refreshSequence.current !== context || repairAttempts.current !== attempt) return;
        if (!repairInFlight.current || draftRefreshInFlight.current) return;
        repairInFlight.current = false;
        setStatus("needs_input");
      }, 800);
    };
    window.addEventListener(AGENT_DRAFT_CHANGED_EVENT, onDraftChanged);
    window.addEventListener(ASSISTANT_SETTLED_EVENT, onAssistantSettled);
    return () => {
      if (observeSavedDraft.current === observeDraft) observeSavedDraft.current = undefined;
      window.removeEventListener(AGENT_DRAFT_CHANGED_EVENT, onDraftChanged);
      window.removeEventListener(ASSISTANT_SETTLED_EVENT, onAssistantSettled);
    };
  }, [qc]);

  const assistantChanges = assistantReview ? assistantDraftReviewChanges(assistantReview.before, assistantReview.saved, options.config, assistantReview.paths) : [];
  const canRereadSavedDraft = options.savedDraftAvailable && !draftRefreshInFlight.current;
  const assistantChoicesReady = Boolean(canRereadSavedDraft && reviewScopeIsCurrent(assistantReview)
    && assistantReview.workspaceId === options.workspaceId && assistantReview.agentId === options.agentId
    && assistantReview.sequence === refreshSequence.current);
  return { status, changedPaths, conflictPaths, assistantBaseline, assistantReview, assistantChanges, assistantChoicesReady, canRereadSavedDraft, rereadSavedDraft, chooseAssistantValue, validation, refreshingDraft: () => draftRefreshInFlight.current, preparingPublish: () => publishPreparationInFlight.current, editVersion: () => editSequence.current, saveDraft, reset, onManualEdit, markSaved, setValidationResult, markReady, preparePublish };
}
