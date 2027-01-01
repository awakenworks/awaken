// @formal surface requirement=control.agent_profiles.immutable_profile
// @formal reason: The Agent editor coordinates profile reads, drafts, routes, and publication mutations.
import { text as uiText, useTranslationUpdates } from "../i18n";
import McpAgentPicker from "../components/mcp/McpAgentPicker";
import { Button, InlineNotice } from "@awaken/ui/core";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useMemo, useRef, useState } from "react";
import { useNavigate, useParams, useSearchParams } from "react-router";
import AgentEditorHeader from "../components/agent/AgentEditorHeader";
import {
  agentPublicationReadiness,
  AttachedAgentContext,
  BLANK_AGENT_CONFIG as BLANK,
  buildAgentDraftBody,
} from "../components/agent/AgentEditorChrome";
import AgentConfigurationEditor from "../components/agent/AgentConfigurationEditor";
import AgentVersionHistory from "../components/agent/AgentVersionHistory";
import PublicationSnapshotSummary from "../components/agent/PublicationSnapshotSummary";
import AgentPublicationModals, { type QuickRunIntent } from "../components/agent/AgentPublicationModals";
import { editorLocationForQuery, editorDestinationForPath, runDialogRequested, useAgentTestPresentation,
  type ConfigurationSection, type EditorLocation } from "../components/agent/agent-editor-navigation";
import { useAgentDraftReview } from "../components/agent/useAgentDraftReview";
import { buildPublishPayload } from "../components/agent/publishRevisionSync";
import { useAgentResourceDraft } from "../components/agent/useAgentResourceDraft";
import { useSpecialistHandoff } from "../components/agent/useSpecialistHandoff";
import { quickRunSessionRequest } from "../lib/quickstart-run";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import Drawer from "../components/ui/Drawer";
import { useToast } from "../components/ui/Toast";
import {
  api,
  agentConfigQuery,
  createManagedSession,
  IdempotencyScope,
  isAbsent,
  workspaceQuery,
  ws,
} from "../lib/api/client";
import type { AgentConfig, AgentConfigItem, CredentialSource, PublishResult, ValidationIssue, ValidationResult } from "../lib/api/types";
import { reconcileMemoryBinding, shouldEnableMemoryExtraction } from "../lib/agent-memory-binding";
import { useApp } from "../lib/app-state";
import { useCapabilities } from "../lib/useCapabilities";
import { useConfigCapabilities } from "../lib/useConfigCapabilities";
import { agentEditorPath, hasSurface, quickstartSessionPath } from "../lib/navigation/paths";
import { useModels } from "../lib/useModels";
import { useUnsavedGuard } from "../lib/useUnsavedGuard";
import ModelsSurface from "./models";
import { executableModelKey, executableModelSelection } from "../lib/agent-model-selection";
import AgentTestsWorkbench from "../components/agent/AgentTestsWorkbench";
import { useSkillTestHandoff } from "../components/agent/useSkillTestHandoff";
import AgentStarterPicker from "../components/agent/AgentStarterPicker";
import AgentPromptDraftBar from "../components/agent/AgentPromptDraftBar";
import { useAgentStarterDraft } from "../components/agent/useAgentStarterDraft";
import ContextPanel from "../components/ui/ContextPanel";
import ContextDrawer from "../components/ui/ContextDrawer";
import { AgentEditorNotices, AgentPublishComparison, AgentRunDrawers, AgentTrialTask, agentContextRows, type RunDrawer } from "../components/agent/AgentEditorContext";
import { sessionEnvironmentAvailable, useSessionEnvironments } from "../lib/session-environments";
import { refreshAgentVersions, usePublishedAgentVersion } from "../lib/agent-versions";
import { MANAGE_MODELS_EVENT } from "../lib/assistant-events";
import { diffConfig } from "../lib/config-diff";
import { mcpIntegrationStatus } from "../lib/agent-toolsets";
import { collaborationIssues } from "../lib/agent-collaboration";
export default function AgentEditorSurface() {
  useTranslationUpdates();
  const app = useApp();
  const nav = useNavigate();
  const qc = useQueryClient();
  const toast = useToast();
  const quickRunCreateIdentity = useRef(new IdempotencyScope("quick-run-session-create"));
  const deploymentCapabilities = useConfigCapabilities();
  const managedRuntime = hasSurface(deploymentCapabilities.data, "managed_runtime");
  const { ws: wsId = "default", id = "new" } = useParams();
  const [searchParams] = useSearchParams();
  const requestedSource = searchParams.get("model_source");
  const appliedModelSource = useRef("");
  const parentAgentId = searchParams.get("parent")?.trim() ?? "";
  const attachAuxiliaryId = searchParams.get("attach")?.trim() ?? "";
  // `template` selects the Dream system Agent; the onboarding entry passes a Starter separately.
  const starterId = searchParams.get("starter")?.trim() || undefined;
  const isNew = id === "new";
  const [editorLocation, setEditorLocation] = useState<EditorLocation>(() => editorLocationForQuery(searchParams));
  const focusDestination = useRef<HTMLElement | null>(null);
  const [runOpen, setRunOpen] = useState(() => runDialogRequested(searchParams));
  const [runDrawer, setRunDrawer] = useState<RunDrawer>();
  const [showPublish, setShowPublish] = useState(false);
  const [firstRunVaultIds, setFirstRunVaultIds] = useState<string[]>([]);
  const [quickRunIntent, setQuickRunIntent] = useState<QuickRunIntent>();
  const [rawValid, setRawValid] = useState(true);
  const [editorInstance, setEditorInstance] = useState(0);
  const { runEnvironmentId, setRunEnvironmentId, testTarget, setTestTarget, publishedTestIntent, skillIntent } = useAgentTestPresentation(searchParams, JSON.stringify([wsId, editorInstance]), isNew);
  const [inputEpoch, setInputEpoch] = useState(0);
  const [configurationIssue, setConfigurationIssue] = useState<string>();
  const [pluginValidity, setPluginValidity] = useState<Record<string, boolean>>({});
  const [cfg, setCfg] = useState<AgentConfig>(BLANK);
  const topologyIssue = collaborationIssues(cfg)[0];
  const topologyValid = !topologyIssue;
  const mcpValid = mcpIntegrationStatus(cfg).valid;
  const integrationsValid = !configurationIssue && mcpValid;
  const [permissionPreset, setPermissionPreset] = useState<"controlled_modifications" | null>(null);
  const [dirty, setDirty] = useState(false);
  const [issues, setIssues] = useState<ValidationIssue[]>([]);
  const [manageModels, setManageModels] = useState(false);
  const [modelAccessPending, setModelAccessPending] = useState(false);
  const [savedId, setSavedId] = useState<string | null>(null);
  const [quickRunSessionId, setQuickRunSessionId] = useState<string | null>(null);
  const importedMemory = useRef("");
  const previousRoute = useRef({ workspace: wsId, id, editorInstance: 0 });
  const createdEditor = useRef<{ workspace: string; id: string } | undefined>(undefined);
  const targetId = () => (isNew ? cfg.id.trim() : id);
  const agentScope = ws("/v1/");
  const agentPath = `${agentScope}config/agents/${encodeURIComponent(targetId())}`;
  const editorContext = { ...previousRoute.current, scope: agentScope };
  const sameEditor = (context: typeof editorContext) => previousRoute.current.workspace === context.workspace
    && previousRoute.current.editorInstance === context.editorInstance && ws("/v1/") === context.scope;
  const resources = useAgentResourceDraft({ workspaceId: wsId, agentId: targetId(), isNew, path: agentPath, isCurrent: () => sameEditor(editorContext), onEdit: () => review.onManualEdit(["resources"]) });
  const { query: existingResources, inputs: resourceInputs, revision: resourceRevision, dirty: resourcesDirty, editSequence: resourceEditSequence, save: saveResources } = resources;
  const backToAgents = () => nav(parentAgentId ? agentEditorPath(wsId, parentAgentId, "orchestration") : `/w/${wsId}/agents`);
  const hasUnsavedChanges = dirty || resourcesDirty;
  useUnsavedGuard(
    hasUnsavedChanges || modelAccessPending,
    uiText("You have unsaved changes. Leave anyway?"),
    (nextPathname) => Boolean(createdEditor.current && nextPathname === `/w/${encodeURIComponent(createdEditor.current.workspace)}/agents/${encodeURIComponent(createdEditor.current.id)}`),
  );

  const existing = useQuery({
    ...agentConfigQuery(wsId, id),
    enabled: !isNew,
  });
  const caps = useCapabilities();
  const credentials = useQuery({
    queryKey: ["credentials", wsId],
    queryFn: () => api.get<CredentialSource[]>(
      ws(workspaceQuery("/v1/config/credentials", wsId)),
    ),
  });
  const { ready: models, all: allModels, options: modelOptions, error: modelError, retry: retryModels, loading: modelsLoading } = useModels();
  const canSave = (isNew || existing.data?.id === id) && rawValid && !skillIntent.error
    && topologyValid
    && integrationsValid
    && Object.values(pluginValidity).every(Boolean)
    && targetId().length > 0
    && (cfg.system ?? "").trim().length > 0;
  const body = () => buildAgentDraftBody(cfg, targetId(), permissionPreset);
  const { modelIsRunnable: projectedModelRunnable, providerApprovalConflict } = agentPublicationReadiness(
    cfg,
    models,
    caps.data,
    modelOptions,
  );
  const sourceIntent = JSON.stringify([wsId, editorInstance, requestedSource]);
  const sourceUnresolved = Boolean(isNew && requestedSource && appliedModelSource.current !== sourceIntent
    && !modelOptions.some((option) => option.readiness === "ready" && executableModelKey(option) === requestedSource));
  const modelIsRunnable = projectedModelRunnable && !sourceUnresolved;
  const canPublish = canSave && modelIsRunnable && !providerApprovalConflict;
  const publishBlockedReason = !canSave ? undefined : !modelIsRunnable
    ? uiText("The selected model or Runtime does not have a verified execution path.")
    : providerApprovalConflict
      ? uiText("A provider-executed Web tool cannot use per-call Awaken approval.")
      : undefined;

  const saveConfig = async (): Promise<number | undefined> => {
    const context = editorContext, agentId = targetId(), draft = body();
    const result = await api.put<{ id: string; generation?: number }>(agentPath, draft);
    const saved: AgentConfigItem = { ...draft, id: agentId, ...(result.generation !== undefined ? { generation: result.generation } : {}) };
    if (result.generation !== undefined && sameEditor(context)) {
      setCfg((current) => current.id.trim() === agentId ? { ...current, generation: result.generation } : current);
    }
    if (isNew && sameEditor(context)) qc.setQueryData<AgentConfigItem>(agentConfigQuery(wsId, agentId).queryKey, (current) => current ?? saved);
    if (sameEditor(context)) setPermissionPreset(null);
    return result.generation;
  };
  const review = useAgentDraftReview({
    workspaceId: wsId, agentId: targetId(), isNew, config: body(), dirty, canSave, readyModels: models.length,
    savedDraftAvailable: !isNew && existing.data?.id === id, blank: BLANK, setConfig: setCfg, setDirty, onIssues: setIssues,
    onChecked: (valid) => {
      setEditorLocation({ section: "instructions", utility: "review" });
      if (valid) toast.ok(uiText("Config is valid.")); else toast.err(uiText("Config has issues — see below."));
    },
    onOpenPublish: () => setShowPublish(true),
    onAdoptedNewDraft: (adoptedId) => {
      createdEditor.current = { workspace: wsId, id: adoptedId };
      void qc.invalidateQueries({ queryKey: ["config-agents"] });
      toast.ok(uiText("Agent draft generated and loaded into the form. Review before publishing."));
      nav(`/w/${encodeURIComponent(wsId)}/agents/${encodeURIComponent(adoptedId)}${parentAgentId ? `?parent=${encodeURIComponent(parentAgentId)}` : ""}`, { replace: true });
    },
    saveConfig: () => saveConfig(), saveResources: async () => { await saveResources(); },
    onError: (error) => toast.err(error instanceof Error ? error : "error"),
  });

  useEffect(() => {
    const previous = previousRoute.current;
    if (previous.id === id && previous.workspace === wsId) return;
    const savedCreation = previous.workspace === wsId && previous.id === "new" && createdEditor.current?.workspace === wsId && createdEditor.current.id === id;
    createdEditor.current = undefined;
    const instance = savedCreation ? previous.editorInstance : previous.editorInstance + 1;
    if (!savedCreation) { setEditorInstance(instance); setFirstRunVaultIds([]); }
    previousRoute.current = { workspace: wsId, id, editorInstance: instance };
    if (!savedCreation) {
      setRunOpen(runDialogRequested(searchParams, managedRuntime)); setRunDrawer(undefined);
      setPluginValidity({}); setInputEpoch(0);
    }
    setIssues([]);
    setRawValid(true);
    setConfigurationIssue(undefined);
    setPermissionPreset(null);
    importedMemory.current = "";
    if (!savedCreation || !review.preparingPublish()) review.reset();
    if (!savedCreation) {
      resources.reset();
      setCfg(BLANK);
      setDirty(false);
      setQuickRunIntent(undefined); setShowPublish(false);
    }
  }, [id, wsId, review, searchParams]);

  useEffect(() => {
    if (deploymentCapabilities.data && !managedRuntime) setRunOpen(false);
  }, [deploymentCapabilities.data, managedRuntime]);
  useEffect(() => { const open = () => setManageModels(true); window.addEventListener(MANAGE_MODELS_EVENT, open); return () => window.removeEventListener(MANAGE_MODELS_EVENT, open); }, []);
  const requestedLocation = editorLocationForQuery(searchParams);
  const requestedSection = requestedLocation.section;
  const requestedUtility = requestedLocation.utility;
  const previousPresentation = useRef({ workspace: wsId, id, instance: 0, section: requestedSection, utility: requestedUtility });
  useEffect(() => {
    const previous = previousPresentation.current;
    const instance = previousRoute.current.editorInstance;
    const creationAcknowledged = previous.workspace === wsId && previous.id === "new" && id !== "new" && previous.instance === instance;
    const targetChanged = previous.workspace !== wsId || previous.instance !== instance;
    const queryChanged = previous.section !== requestedSection || previous.utility !== requestedUtility;
    previousPresentation.current = { workspace: wsId, id, instance, section: requestedSection, utility: requestedUtility };
    if (!creationAcknowledged && (targetChanged || queryChanged)) setEditorLocation({ section: requestedSection, utility: requestedUtility });
  }, [id, wsId, requestedSection, requestedUtility]);
  const requestedView = searchParams.get("view");
  useEffect(() => {
    if (runDialogRequested(searchParams, !deploymentCapabilities.data || managedRuntime)) setRunOpen(true);
  // Only an explicit `view` change reopens the run dialog.
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [requestedView, managedRuntime, deploymentCapabilities.data]);

  useEffect(() => {
    if (!existing.data || (sameEditor(editorContext) && (dirty || review.refreshingDraft() || review.preparingPublish() || review.assistantBaseline))) return;
    setPermissionPreset(null);
    const { published: _published, ...rest } = existing.data;
    setCfg({
      ...BLANK,
      ...rest,
      // Creation defaults are not migration rules. A saved null/absent roster
      // is author intent; a GET must never create a dirty collaboration draft.
      multiagent: rest.multiagent,
      delegation_limits: rest.delegation_limits,
    });
    setDirty(false);
    review.reset();
    setConfigurationIssue(undefined);
  // Only incoming server data triggers hydration, never a dirty-state change.
  // Background refetches cannot replace unsaved fields or reset their review.
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [existing.data]);
  useEffect(() => {
    if (!isNew || !requestedSource) return;
    const intent = JSON.stringify([wsId, editorInstance, requestedSource]);
    if (appliedModelSource.current === intent) return;
    const option = modelOptions.find((candidate) => candidate.readiness === "ready" && executableModelKey(candidate) === requestedSource);
    if (!option) return;
    appliedModelSource.current = intent;
    setCfg((current) => typeof current.model === "object" && "mode" in current.model && current.model.mode === "auto"
      ? { ...current, model: executableModelSelection(option) } : current);
    setDirty(true);
  }, [isNew, requestedSource, modelOptions, wsId, editorInstance]);
  useSpecialistHandoff({
    workspaceId: wsId, agentId: id, parentId: parentAgentId, targetId: attachAuxiliaryId,
    saved: existing.data, hasUnsavedChanges, setConfig: setCfg, setDirty,
    setLocation: setEditorLocation,
  });
  useEffect(() => {
    if (!isNew || searchParams.get("template") !== "dream") return;
    setCfg((current) => current.id ? current : {
      ...current,
      id: "awaken_builtin_dream_agent",
      name: "Dream Agent",
      get description() { return uiText("System Agent used to curate durable memories from frozen Session evidence."); },
      system: "Curate durable, evidence-backed memory. Preserve newer facts, merge duplicates, and never infer secrets.",
      metadata: { ...current.metadata, "awaken.system_agent": "dream" },
    });
    setDirty(true);
  }, [isNew, searchParams]);
  useEffect(() => {
    resources.hydrate();
  }, [existingResources.data, resourcesDirty]);
  useEffect(() => {
    const memoryStoreId = searchParams.get("memory_store") ?? "";
    if (!memoryStoreId || importedMemory.current === memoryStoreId) return;
    if (!sameEditor(editorContext) || (!isNew && (cfg.id !== id || existing.isLoading || existingResources.isLoading))) return;
    if (resourceInputs.some((binding) => binding.target.kind === "memory_store" && binding.target.id === memoryStoreId)) {
      importedMemory.current = memoryStoreId;
      return;
    }
    const safeId = memoryStoreId.replace(/[^a-zA-Z0-9_-]/g, "-");
    resources.change([...resourceInputs, {
      binding_id: `dream-output-${safeId}`,
      target: { kind: "memory_store", id: memoryStoreId },
      mount_path: `/mnt/memory/${safeId}`,
      access: "read_write",
      instructions: "Review and use this Dream output as curated durable memory.",
    }]);
    patch({ plugins: Array.from(new Set([...cfg.plugins, "memory"])) });
    setEditorLocation({ section: "knowledge" });
    importedMemory.current = memoryStoreId;
    toast.ok(uiText("Dream output added to the Agent resource draft."));
  }, [app, cfg.id, cfg.plugins, editorInstance, existing.isLoading, existingResources.isLoading, id, isNew, resourceInputs, searchParams, toast]);
  useEffect(() => {
    if (savedId && !dirty) {
      nav(`/w/${wsId}/agents/${savedId}${parentAgentId ? `?parent=${encodeURIComponent(parentAgentId)}` : ""}`, { replace: true });
      setSavedId(null);
    }
  }, [savedId, dirty, wsId, nav, parentAgentId]);
  useEffect(() => {
    if (quickRunSessionId && !dirty && !resourcesDirty) {
      nav(quickstartSessionPath(wsId, quickRunSessionId));
      setQuickRunSessionId(null);
    }
  }, [quickRunSessionId, dirty, resourcesDirty, wsId, nav]);

  const baseline = useMemo<Partial<AgentConfig>>(() => {
    if (!existing.data) return {};
    const { published: _published, ...rest } = existing.data;
    return rest;
  }, [existing.data]);
  const patch = (value: Partial<AgentConfig>) => {
    if ("model" in value) appliedModelSource.current = sourceIntent;
    setCfg((current) => ({ ...current, ...value }));
    if (["tools", "plugins", "plugin_config"].some((key) => key in value)) {
      setPermissionPreset(null);
    }
    setDirty(true);
    review.onManualEdit(Object.keys(value));
    if (issues.length) setIssues([]);
  };
  useSkillTestHandoff(JSON.stringify([wsId, editorInstance]), skillIntent.binding, cfg, patch);
  const replaceRaw = (value: AgentConfig) => {
    setCfg({ ...BLANK, ...value });
    setPermissionPreset(null);
    setDirty(true);
    review.onManualEdit(Object.keys(value));
    setConfigurationIssue(undefined);
    if (issues.length) setIssues([]);
  };
  const routeIssue = (path: string) => {
    const destination = editorDestinationForPath(path, caps.data?.plugins.map((plugin) => plugin.id));
    setRunOpen(false); setRunDrawer(undefined);
    setEditorLocation((current) => ({ ...destination, focus: { path, sequence: (current.focus?.sequence ?? 0) + 1 } }));
  };

  const validate = review.validation;
  const save = useMutation({
    mutationFn: async () => {
      const snapshotResources = resourceEditSequence.current;
      return { ...await review.saveDraft(), snapshotResources };
    },
    onSuccess: (saved) => {
      if (saved.superseded) { void qc.invalidateQueries({ queryKey: ["config-agent", saved.workspaceId, saved.agentId] }); return; }
      // Mutation callbacks may retain an earlier render. Compare the canonical
      // edit epoch rather than that callback's captured configuration object.
      const changed = saved.editVersion !== review.editVersion();
      setDirty(changed);
      if (!changed && saved.snapshotResources === resourceEditSequence.current) review.markSaved();
      toast.ok(uiText("Saved."));
      void qc.invalidateQueries({ queryKey: ["config-agents"] }); void qc.invalidateQueries({ queryKey: ["managed-agents"] });
      void qc.invalidateQueries({ queryKey: ["config-agent", wsId, saved.agentId] });
      if (isNew && !changed) { createdEditor.current = { workspace: wsId, id: saved.agentId }; setSavedId(saved.agentId); }
    },
    onError: (error) => toast.err(error instanceof Error ? error : "error"),
  });
  const publish = useMutation({
    mutationFn: () => {
      const ticket = review.publishTicket();
      if (!ticket) {
        return Promise.reject(new Error(uiText("The draft changed before publish confirmation. Review and publish again.")));
      }
      return api.post<PublishResult>(
        `${agentPath}/publish`,
        buildPublishPayload(ticket, resourceRevision),
      ).then((result) => ({ result, context: editorContext }));
    },
    onSuccess: ({ result, context }) => {
      if (!sameEditor(context)) return;
      toast.ok(uiText("Published · {value0}", { values: { value0: result.fingerprint.slice(0, 12) } }));
      void qc.invalidateQueries({ queryKey: ["config-agents"] }); void qc.invalidateQueries({ queryKey: ["managed-agents"] });
      void qc.invalidateQueries({ queryKey: ["config-agent", wsId, id] });
      void refreshAgentVersions(qc, wsId, targetId());
      review.markReady();
      if (parentAgentId) {
        nav(agentEditorPath(wsId, parentAgentId, "orchestration", { attach: targetId() }), { replace: true });
      } else if (isNew) nav(`/w/${wsId}/agents/${targetId()}`, { replace: true });
    },
    onError: (error) => toast.err(error instanceof Error ? error : "error"),
  });
  const quickRun = useMutation({
    mutationFn: async (intent: QuickRunIntent) => {
      const context = editorContext; const editVersion = review.editVersion(); const draft = body();
      const assertContext = () => { if (!sameEditor(context)) throw new Error(uiText("The authoring target changed. Return to the original Agent to continue.")); };
      assertContext();
      const sourceRevision = await saveConfig();
      assertContext();
      const reviewedResourceRevision = await saveResources();
      assertContext();
      const validation = await api.post<ValidationResult>(
        `${agentPath}/validate`, draft,
      );
      assertContext();
      setIssues(validation.issues ?? []);
      if (!validation.valid) {
        throw new Error(uiText("The draft needs attention before its first run."));
      }
      const publication = await api.post<PublishResult>(
        `${agentPath}/publish`,
        {
          source_revision: sourceRevision,
          resource_revision: reviewedResourceRevision,
        },
      );
      assertContext();
      const session = await createManagedSession(
        quickRunSessionRequest({
          agentId: targetId(),
          sourceRevision: publication.source_revision,
          environmentId: intent.environmentId,
          vaultIds: intent.vaultIds,
          task: intent.task,
          outcome: intent.outcome,
          title: uiText("Quickstart first run"),
        }),
        quickRunCreateIdentity.current,
      );
      return { session, context, editVersion };
    },
    onSuccess: ({ session, context, editVersion }) => {
      quickRunCreateIdentity.current.complete();
      if (!sameEditor(context)) return;
      if (review.editVersion() !== editVersion) { setQuickRunIntent(undefined); return; }
      setDirty(false);
      setQuickRunIntent(undefined);
      setQuickRunSessionId(session.id);
      review.markReady();
      void qc.invalidateQueries({ queryKey: ["config-agents"] }); void qc.invalidateQueries({ queryKey: ["managed-agents"] });
      void qc.invalidateQueries({ queryKey: ["sessions", wsId] });
      void refreshAgentVersions(qc, wsId, targetId());
      toast.ok(uiText("Published and started a real Session."));
    },
    onError: (error) => {
      const message = error instanceof Error ? error.message : String(error);
      toast.err(message);
    },
  });

  const changed = (path: string) => review.changedPaths.some((candidate) =>
    candidate === path
      || candidate.startsWith(`${path}.`)
      || path.startsWith(`${candidate}.`));
  const resourcesError = existingResources.error instanceof Error
    && !isAbsent(existingResources.error)
    ? existingResources.error
    : undefined;
  const { generation: _reviewGeneration, ...reviewedConfig } = body();
  const { generation: _baselineGeneration, ...reviewedBaseline } = review.assistantBaseline ?? baseline;
  const firstInvalidPlugin = Object.keys(pluginValidity).find((key) => !pluginValidity[key]);
  const blockedPath = !rawValid ? "source" : topologyIssue?.path ?? (!mcpValid ? "mcp_servers" : configurationIssue
    ?? (firstInvalidPlugin ? `plugin_config.${firstInvalidPlugin}` : !cfg.system?.trim() ? "system" : !modelIsRunnable ? "model" : undefined));
  const toolsetCap = caps.data?.toolsets?.find((item) => item.type === "agent_toolset_20260401");
  const starter = useAgentStarterDraft({ config: cfg, toolset: toolsetCap,
    availableTools: (caps.data?.tools ?? []).map((tool) => tool.id), availablePlugins: (caps.data?.plugins ?? []).map((plugin) => plugin.id),
    initialTemplateId: starterId, resetKey: `${wsId}:${editorInstance}`, ready: Boolean(caps.data) && previousRoute.current.workspace === wsId && previousRoute.current.id === id && (isNew || cfg.id === id), onPatch: patch });
  const environments = useSessionEnvironments();
  const runEnvironment = environments.data?.data.find((environment) => environment.id === runEnvironmentId);
  const runEnvironmentAvailable = sessionEnvironmentAvailable(runEnvironmentId, environments.data?.data);
  const openSection = (section: ConfigurationSection, focusPath?: string) => {
    setRunDrawer(undefined);
    setEditorLocation((current) => ({ section, ...(focusPath ? { focus: { path: focusPath, sequence: (current.focus?.sequence ?? 0) + 1 } } : {}) }));
  };
  const openRunDrawer = (drawer: RunDrawer) => { setEditorLocation({ section: "instructions" }); setRunDrawer(drawer); };
  const panelRows = agentContextRows({ config: cfg, resources: resourceInputs,
    modelRunnable: modelsLoading || modelError ? undefined : modelIsRunnable, toolsBlocked: configurationIssue === "tools", mcpValid,
    resourcesFailed: Boolean(resourcesError), openSection, openRunDrawer,
    run: managedRuntime ? { environmentId: runEnvironmentId, environment: runEnvironment,
      environmentAvailable: environments.isLoading ? undefined : runEnvironmentAvailable, vaultCount: firstRunVaultIds.length } : undefined });
  const blockers = panelRows.filter((row) => row.status === "attention").map((row) => row.label);
  const panel = <ContextPanel title={uiText("This Agent uses")} rows={panelRows} className="agent-context-panel" />;
  const mainTop = <>
    {isNew && managedRuntime ? <AgentPromptDraftBar workspaceId={wsId} config={cfg} disabled={save.isPending || publish.isPending} /> : null}
    <AgentStarterPicker draft={starter} ready={Boolean(caps.data)} />
    <AgentEditorNotices intentError={skillIntent.error} blocked={Boolean(blockedPath)} onReview={() => blockedPath && routeIssue(blockedPath)}
      onDiscard={!rawValid || firstInvalidPlugin ? () => {
        setInputEpoch((epoch) => epoch + 1); setRawValid(true); setPluginValidity({});
        setDirty(isNew || diffConfig(buildAgentDraftBody({ ...BLANK, ...baseline, generation: cfg.generation }, targetId(), null), body()).length > 0);
      } : undefined} conflicts={review.conflictPaths} onOpenPath={routeIssue}
      onReviewAssistant={review.assistantReview && (review.assistantChanges.length || review.assistantReview.resources)
        ? () => setEditorLocation({ section: "instructions", utility: "review" }) : undefined} />
  </>;
  const trialTask = managedRuntime ? <AgentTrialTask value={starter.task} onChange={starter.setTask} agentContext={{ name: cfg.name ?? undefined, system: cfg.system ?? undefined, tools: cfg.tools }} /> : null;
  const runDrawers = managedRuntime ? <AgentRunDrawers open={runDrawer} onClose={() => setRunDrawer(undefined)}
    environmentId={runEnvironmentId} onEnvironmentChange={setRunEnvironmentId} environments={environments}
    vaultIds={firstRunVaultIds} onVaultIdsChange={setFirstRunVaultIds} /> : null;
  const publishComparison = <AgentPublishComparison canCheck={canSave} checking={validate.isPending} onCheck={() => validate.mutate()}
    snapshot={<PublicationSnapshotSummary sourceRevision={cfg.generation} resourceRevision={resourceRevision} resources={resourceInputs} config={body()} />}
    history={<AgentVersionHistory agentId={targetId()} enabled={!isNew} />}
    issues={issues} onOpenIssue={routeIssue} before={reviewedBaseline} after={reviewedConfig}
    draftReview={review} current={body()} onPatch={patch}
    onRepair={review.status === "needs_input" && issues.length > 0 && canSave && models.length > 0
      ? () => void review.preparePublish(publish.isPending, true) : undefined} />;
  const editor = (
      <AgentConfigurationEditor key={`${wsId}:${editorInstance}:${inputEpoch}`} location={editorLocation} focusDestination={focusDestination} onLocationChange={setEditorLocation}
        onOpenPath={routeIssue} config={cfg} isNew={isNew} readyModels={models} allModels={allModels} modelOptions={modelOptions} modelStatus={modelsLoading ? "loading" : modelError ? "error" : "ready"}
        runtimes={caps.data?.runtimes ?? []} tools={caps.data?.tools ?? []} toolsets={caps.data?.toolsets ?? []}
        agentToolset={caps.data?.toolsets?.find((item) => item.type === "agent_toolset_20260401")}
        plugins={caps.data?.plugins ?? []} credentials={credentials.data ?? []} resources={resourceInputs}
        resourceInputDefaults={caps.data?.resource_inputs?.default_mounts} resourcesError={resourcesError}
        changed={changed} onPatch={patch}
        onApplyControlledModifications={() => { setPermissionPreset("controlled_modifications"); setDirty(true); }}
        onManageModels={() => setManageModels(true)} onRefreshRuntimes={() => void caps.refetch()} runtimeUpdatedAt={caps.dataUpdatedAt}
        onRawChange={replaceRaw} onRawValidityChange={(valid) => {
          setRawValid(valid); if (!valid) { setDirty(true); review.onManualEdit(Object.keys(cfg)); }
        }}
        onValidityChange={(valid, path) => setConfigurationIssue(valid ? undefined : path ?? "tools")}
        onPluginValidityChange={(pluginId, valid) => {
          setPluginValidity((current) => current[pluginId] === valid ? current : { ...current, [pluginId]: valid });
          if (!valid) { setDirty(true); review.onManualEdit([`plugin_config.${pluginId}`]); }
        }}
        onResourcesChange={(inputs) => {
          if (!resources.change(inputs)) return;
          const memoryPatch = reconcileMemoryBinding(resourceInputs, inputs, cfg);
          if (Object.keys(memoryPatch).length > 0) patch(memoryPatch);
          if (shouldEnableMemoryExtraction(resourceInputs, inputs, cfg.plugins)) toast.info(uiText("Memory settings enabled for the newly bound store."));
        }} onResourceFileUploaded={resources.attachFile} onRetryResources={() => void existingResources.refetch()}
        catalog={<details open={Boolean(searchParams.get("mcp"))}><summary>{uiText("MCP server catalog")}</summary>
          <McpAgentPicker config={cfg} toolsets={caps.data?.toolsets} initialKey={isNew ? searchParams.get("mcp") ?? undefined : undefined}
            onPatch={patch} onVault={(vaultId) => setFirstRunVaultIds((ids) => [...new Set([...ids, vaultId])])} />
        </details>}
        mainTop={mainTop} mainBottom={trialTask} panel={panel} drawers={runDrawers} review={publishComparison} />
  );

  const publishedVersion = usePublishedAgentVersion(isNew ? (savedId ?? undefined) : id, !isNew || Boolean(savedId));
  return (
    <>
      <AgentEditorHeader integration={managedRuntime ? { environmentId: sessionEnvironmentAvailable(runEnvironmentId, environments.data?.data) ? runEnvironmentId : undefined, config: cfg, resources: resourceInputs, samplePrompt: starter.task || undefined } : undefined} assistantAvailable={managedRuntime} id={id} name={cfg.name} isNew={isNew} dirty={hasUnsavedChanges} status={review.status} blockers={blockers} publishedVersion={publishedVersion}
        createdSession={quickRun.data && sameEditor(quickRun.data.context) && review.editVersion() !== quickRun.data.editVersion ? quickstartSessionPath(wsId, quickRun.data.session.id) : undefined}
        canSave={canSave} canPublish={canPublish} publishBlockedReason={publishBlockedReason}
        validatePending={validate.isPending} savePending={save.isPending} publishPending={publish.isPending}
        onBack={backToAgents} onSave={() => save.mutate()} onPublish={() => void review.preparePublish(publish.isPending)}
        onTest={managedRuntime ? () => { setRunDrawer(undefined); setEditorLocation({ section: "instructions" }); setRunOpen(true); } : undefined} />
      <AttachedAgentContext
        parentId={parentAgentId}
        onBack={backToAgents}
      />
      {modelError && <ApiProblemNotice error={modelError} actions={<Button onClick={retryModels}>{uiText("Try again")}</Button>} />}
      {sourceUnresolved && !modelsLoading && !modelError && <InlineNotice tone="warning" actions={<Button onClick={() => setManageModels(true)}>{uiText("Manage models")}</Button>}>
        {uiText("The selected model or Runtime does not have a verified execution path.")}
      </InlineNotice>}
      <div key={`${wsId}:${editorInstance}`} className="agent-editor-page">
        {editor}
        {managedRuntime ? <ContextDrawer wide open={runOpen} restoreFocusTo={editorLocation.focus ? focusDestination : undefined} title={uiText("Try run")} onClose={() => setRunOpen(false)}
          description={uiText("Try the draft, test or compare a published version, or publish and start a real Session.")}>
          <AgentTestsWorkbench key={`${wsId}:${editorInstance}`} draft={body()} resources={resourceInputs}
            onConfigure={(path) => routeIssue(blockedPath ?? path ?? (cfg.system?.trim() ? "model" : "system"))}
            firstRun={{ config: cfg, draft: starter, canRun: canPublish, pending: quickRun.isPending, vaultIds: firstRunVaultIds,
              onVaultIdsChange: setFirstRunVaultIds, onReviewRun: (intent) => { quickRun.reset(); setQuickRunIntent(intent); },
              onConfigure: () => routeIssue(blockedPath ?? "system") }}
            environmentId={runEnvironmentId} onEnvironmentChange={setRunEnvironmentId} initialMessage={starter.task || undefined}
            requestedVersion={publishedTestIntent?.version} initialProtocol={publishedTestIntent?.protocol}
            canPreview={canSave && modelIsRunnable} saved={existing.data} agentId={targetId()} target={testTarget} onTargetChange={setTestTarget} />
        </ContextDrawer> : null}
      </div>

      {manageModels && (
        <Drawer title={uiText("Models")} onClose={() => modelAccessPending ? false : setManageModels(false)}>
          <ModelsSurface onCommandLocked={setModelAccessPending} onSelect={(model) => { patch({ model }); setManageModels(false); }} />
        </Drawer>
      )}
      <AgentPublicationModals
        config={body()} baseline={baseline} resources={resourceInputs} resourceRevision={resourceRevision}
        quickRunIntent={quickRunIntent} quickRunPending={quickRun.isPending}
        quickRunError={quickRun.error instanceof Error ? quickRun.error : undefined}
        showPublish={showPublish} publishPending={publish.isPending}
        runtimes={caps.data?.runtimes ?? []} plugins={caps.data?.plugins ?? []}
        toolMembers={caps.data?.toolsets?.find((toolset) => toolset.type === "agent_toolset_20260401")?.members ?? []}
        onCloseQuickRun={() => setQuickRunIntent(undefined)} onConfirmQuickRun={(intent) => quickRun.mutate(intent)}
        onClosePublish={() => setShowPublish(false)}
        onConfirmPublish={() => { publish.mutate(); setShowPublish(false); }} />
    </>
  );
}
