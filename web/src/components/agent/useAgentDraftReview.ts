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
  DraftRevisionCoordinator,
  mintValidatedPublishTicket,
  reconcileDraftBeforePublish,
  type ValidatedPublishTicket,
} from "./publishRevisionSync";
import {
  AGENT_DRAFT_CHANGED_EVENT,
  ASSISTANT_REQUEST_EVENT,
  ASSISTANT_SETTLED_EVENT,
  wrapConsoleContextMessage,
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
  isNew?: boolean;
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
  onAdoptedNewDraft?: (agentId: string, sessionId?: string) => void;
  saveConfig: () => Promise<number | undefined>;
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
  const draftRefreshPromise = useRef<Promise<void> | null>(null);
  const revisionCoordinator = useRef(new DraftRevisionCoordinator());
  const publishTicketRef = useRef<ValidatedPublishTicket | undefined>(undefined);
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
    revisionCoordinator.current.observeRevision(options.config.generation);
  });

  const reset = () => {
    refreshSequence.current += 1;
    revisionCoordinator.current.reset();
    manualPaths.current.clear();
    setConflictPaths([]);
    setAssistantReview(undefined);
    dirtyRef.current = false;
    repairInFlight.current = false;
    draftRefreshInFlight.current = false;
    publishPreparationInFlight.current = false;
    draftRefreshPromise.current = null;
    publishTicketRef.current = undefined;
    repairAttempts.current = 0;
    setChangedPaths([]);
    setStatus("idle");
  };

  const onManualEdit = (paths: string[]) => {
    editSequence.current += 1;
    publishTicketRef.current = undefined;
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
    const visibleText = found.length === 1
      ? `Fix the validation issue in ${current.agentId} (${found[0]?.path || "config"}: ${found[0]?.message ?? ""}).`
      : `Fix ${found.length} validation issues in ${current.agentId}.`;
    const machineContext = [
      "Fix this saved agent Draft automatically. Keep the operator's intent, change only what is needed,",
      "call admin_patch_agent, then admin_validate_agent, and finish only when it validates. Do not publish.",
      "Validation issues:",
      summary,
    ].join("\n");
    window.dispatchEvent(new CustomEvent(ASSISTANT_REQUEST_EVENT, {
      detail: {
        targetAgentId: current.agentId,
        requestId: `repair-${current.agentId}-${Date.now()}-${repairAttempts.current}`,
        message: wrapConsoleContextMessage(visibleText, machineContext),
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
    let savedGeneration: number | undefined;
    if (!dirtyOnly || dirtyRef.current) savedGeneration = await current.saveConfig();
    if (stillCurrent()) await current.saveResources();
    return { editVersion, agentId: current.agentId, workspaceId: current.workspaceId, savedGeneration, superseded: !stillCurrent() };
  };

  const preparePublish = async (publishPending: boolean, repairInvalid = false) => {
    const current = optionsRef.current;
    if (!current.canSave || publishPending || publishPreparationInFlight.current) return;
    publishPreparationInFlight.current = true;
    publishTicketRef.current = undefined;
    try {
      await revisionCoordinator.current.enqueue(async () => {
        const latestOpts = optionsRef.current;
        if (latestOpts.workspaceId !== current.workspaceId || latestOpts.agentId !== current.agentId) return;
        const reviewedEdit = editSequence.current;
        const sameTarget = () => optionsRef.current.workspaceId === current.workspaceId
          && optionsRef.current.agentId === current.agentId
          && editSequence.current === reviewedEdit;
        try {
          setStatus("saving");
          const reconciled = await reconcileDraftBeforePublish({
            agentId: current.agentId,
            dirty: dirtyRef.current,
            savedDraftAvailable: latestOpts.savedDraftAvailable,
            config: configRef.current,
            awaitInFlightRefresh: async () => {
              const pending = draftRefreshPromise.current;
              if (pending) await pending;
            },
            getLatestConfig: () => configRef.current,
            isCurrent: sameTarget,
            saveDirty: async () => {
              const saved = await saveDraft(true);
              revisionCoordinator.current.observeRevision(saved.savedGeneration);
              return saved.savedGeneration;
            },
            fetchSaved: async () => {
              const item = await qc.fetchQuery({ ...agentConfigQuery(current.workspaceId, current.agentId), staleTime: 0 });
              const { published: _published, ...rest } = item;
              revisionCoordinator.current.observeRevision(rest.generation);
              return { ...latestOpts.blank, ...rest };
            },
            applySyncedConfig: (synced) => {
              revisionCoordinator.current.observeRevision(synced.generation);
              configRef.current = synced;
              latestOpts.setConfig(synced);
            },
          });
          if (reconciled.status !== "ready" || !sameTarget()) return;
          const context = refreshSequence.current;
          const stillCurrent = () => sameTarget() && refreshSequence.current === context;
          if (!dirtyRef.current) {
            await latestOpts.saveResources();
            if (!stillCurrent()) return;
          }
          revisionCoordinator.current.observeRevision(reconciled.sourceRevision);
          configRef.current = reconciled.body;
          latestOpts.setDirty(false);
          dirtyRef.current = false;
          void qc.invalidateQueries({ queryKey: ["config-agents"] });
          markSaved();
          setStatus("validating");
          const result = await api.post<ValidationResult>(ws(`/v1/config/agents/${current.agentId}/validate`), reconciled.body);
          if (!stillCurrent()) return;
          latestOpts.onIssues(result.issues ?? []);
          if (result.valid) {
            publishTicketRef.current = mintValidatedPublishTicket({
              workspaceId: current.workspaceId,
              agentId: current.agentId,
              body: reconciled.body,
              sourceRevision: reconciled.sourceRevision,
              refreshedFromServer: reconciled.refreshedFromServer,
              editEpoch: reviewedEdit,
              refreshEpoch: context,
            });
            setStatus("ready");
            if (repairInvalid) latestOpts.onChecked(true);
            else latestOpts.onOpenPublish();
          } else if (repairInvalid && latestOpts.readyModels > 0) {
            publishTicketRef.current = undefined;
            askAgentToRepair(result.issues ?? []);
          } else {
            publishTicketRef.current = undefined;
            setStatus("needs_input");
            latestOpts.onChecked(false);
          }
        } catch (error) {
          publishTicketRef.current = undefined;
          setStatus("needs_input");
          latestOpts.onError(error);
        }
      });
    } finally {
      publishPreparationInFlight.current = false;
    }
  };

  useEffect(() => {
    const observeDraft = (detail: AgentDraftChangedDetail, cause: "operation" | "read") => {
      const current = optionsRef.current;
      const matchesExisting = Boolean(detail?.id && detail.id === current.agentId);
      const adoptsNewDraft = Boolean(current.isNew && cause === "operation" && detail?.tool === "admin_draft_agent" && detail.id);
      if (!detail?.id || detail.workspaceId !== current.workspaceId || (!matchesExisting && !adoptsNewDraft)) return;
      const agentId = detail.id;
      const validationPath = ws(`/v1/config/agents/${encodeURIComponent(agentId)}/validate`);
      const stillCurrent = (sequence: number) => sequence === refreshSequence.current
        && (optionsRef.current.agentId === agentId || Boolean(optionsRef.current.isNew))
        && optionsRef.current.workspaceId === current.workspaceId;
      const sequence = ++refreshSequence.current;
      publishTicketRef.current = undefined;
      draftRefreshInFlight.current = true;
      setStatus("validating");
      let refreshTask: Promise<void> | undefined;
      refreshTask = revisionCoordinator.current.enqueue(async () => {
        try {
          const item = await qc.fetchQuery({ ...agentConfigQuery(current.workspaceId, agentId), staleTime: 0 });
          if (!stillCurrent(sequence)) return;
          const { published: _published, ...rest } = item;
          if (revisionCoordinator.current.isStaleRevision(rest.generation)) return;
          revisionCoordinator.current.observeRevision(rest.generation);
          const saved = { ...current.blank, ...rest };
          const hintedPaths = detail.paths ?? [];
          const before = structuredClone(configRef.current);
          const merged = mergeAssistantDraft(before, saved, hintedPaths, manualPaths.current);
          const next = adoptsNewDraft ? { ...merged.config, id: saved.id } : merged.config;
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
          if (adoptsNewDraft) {
            const hasManualRemaining = merged.conflicts.length > 0;
            dirtyRef.current = hasManualRemaining;
            current.setDirty(hasManualRemaining);
            current.onAdoptedNewDraft?.(agentId, detail.sessionId);
          } else {
            current.setDirty(dirtyRef.current);
          }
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
        } finally {
          if (draftRefreshPromise.current === refreshTask) draftRefreshPromise.current = null;
        }
      });
      draftRefreshPromise.current = refreshTask;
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
  const currentPublishTicket = (): ValidatedPublishTicket | undefined => {
    const ticket = publishTicketRef.current;
    if (!ticket) return undefined;
    if (
      ticket.workspaceId !== optionsRef.current.workspaceId
      || ticket.agentId !== optionsRef.current.agentId
      || ticket.editEpoch !== editSequence.current
      || ticket.refreshEpoch !== refreshSequence.current
    ) {
      return undefined;
    }
    return ticket;
  };
  return { status, changedPaths, conflictPaths, assistantBaseline, assistantReview, assistantChanges, assistantChoicesReady, canRereadSavedDraft, rereadSavedDraft, chooseAssistantValue, validation, refreshingDraft: () => draftRefreshInFlight.current, preparingPublish: () => publishPreparationInFlight.current, publishTicket: currentPublishTicket, editVersion: () => editSequence.current, saveDraft, reset, onManualEdit, markSaved, setValidationResult, markReady, preparePublish };
}
