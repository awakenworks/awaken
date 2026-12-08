// @formal surface requirement=runtime.executable_snapshots.immutable_snapshot
// @formal reason: Environment authoring selects snapshot inputs; browser state does not prove immutable
// @formal reason: execution.
import { textForLocale } from "../i18n";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import { text as uiText, useTranslationUpdates } from "../i18n";
import { Info, Plus } from "@awaken/ui/icons";
import { InlineNotice, Button, Card, SegmentedControl as Segmented } from "@awaken/ui";
// Workspace · Environments: the reusable execution templates sessions run in
// (Managed Agents `/v1/environments`). A session references one by
// `environment_id`. cloud = platform-managed; self_hosted = your own worker.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useRef, useState } from "react";
import { api, ApiClientError, BUILTIN_LOCAL_ENVIRONMENT_ID, IdempotencyScope, ws } from "../lib/api/client";
import { assertRequestWorkspace } from "../lib/agent-session-preparation";
import { useUnsavedGuard } from "../lib/useUnsavedGuard";
import type {
  Environment,
  EnvironmentConfig,
  EnvironmentPackages,
  Page,
  SandboxExecutionPolicy,
  SandboxPolicyBinding,
  SandboxProvisioning,
  WorkQueueStats,
} from "../lib/api/types";
import { useApp } from "../lib/app-state";
import { Modal, Pill, TechnicalId, TextAreaField, TextField, useConfirm, useToast } from "../components/ui";
import { PageNextStep } from "../components/app/PageIntentHeader";

const PACKAGE_MANAGERS = ["apt", "cargo", "gem", "go", "npm", "pip"] as const;
type PackageManager = typeof PACKAGE_MANAGERS[number];
type PackageDraft = Record<PackageManager, string>;
type EnvironmentUpdateConfig = EnvironmentConfig | (Omit<EnvironmentConfig, "packages"> & { packages: null });

const emptyPackages = (): PackageDraft => ({ apt: "", cargo: "", gem: "", go: "", npm: "", pip: "" });

export function parsePackageList(value: string): string[] {
  return value.split(/[\n,]/).map((item) => item.trim()).filter(Boolean);
}

function packageDraft(packages?: EnvironmentPackages): PackageDraft {
  return Object.fromEntries(PACKAGE_MANAGERS.map((manager) => [manager, packages?.[manager]?.join("\n") ?? ""])) as PackageDraft;
}

function hasPackageRequirements(packages: PackageDraft): boolean {
  return PACKAGE_MANAGERS.some((manager) => parsePackageList(packages[manager]).length > 0);
}

function PackageFields({ value, onChange }: { value: PackageDraft; onChange: (value: PackageDraft) => void }) {
  useTranslationUpdates();
  return (
    <details>
      <summary className="mut" style={{ cursor: "pointer" }}>{uiText("Packages · optional")}</summary>
      <p className="mut">{uiText("One package requirement per line. Versions are allowed; command options are rejected by the server.")}</p>
      <InlineNotice tone="info" icon={<Info />}><span>{uiText("Package lists are requirements for the Environment provider. A local runtime without package provisioning will reject the run instead of ignoring them.")}</span></InlineNotice>
      <div className="grid-2">
        {PACKAGE_MANAGERS.map((manager) => (
          <TextAreaField key={manager} label={manager} mono rows={3} value={value[manager]} onChange={(event) => onChange({ ...value, [manager]: event.target.value })} placeholder={(manager === "npm" ? "typescript@5" : (manager === "pip" ? uiText("httpx==0.28") : ""))} />
        ))}
      </div>
    </details>
  );
}

/** The environment's durable work-queue state (EnvRegistry + WorkQueue). A self-hosted
 * worker polls this queue; `depth` = items queued (backlog waiting to be claimed),
 * `pending` = items a worker has claimed and is processing. Polls alongside the env
 * list so a freshly-seeded healthcheck shows up. */
function EnvQueue({ id }: { id: string }) {
  useTranslationUpdates();
  const path = ws(`/v1/environments/${encodeURIComponent(id)}/work/stats`);
  const stats = useQuery({
    queryKey: ["env-work-stats", path],
    queryFn: () => api.get<WorkQueueStats>(path),
    refetchInterval: 15_000,
    retry: false,
  });
  const s = stats.data;
  if (!s) return <span className="mut">—</span>;
  if (s.depth === 0 && s.pending === 0) return <Pill tone="neutral">{uiText("idle")}</Pill>;
  const title = `${s.depth} queued · ${s.pending} in-flight · ${s.workers_polling} workers polling`;
  return (
    <Pill tone={s.pending > 0 ? "ok" : "info"} title={title}>
      {(s.depth > 0 ? uiText("{value0} queued", { values: { value0: s.depth } }) : uiText("{value0} active", { values: { value0: s.pending } }))}
    </Pill>
  );
}

function SandboxTiming({ id }: { id: string }) {
  useTranslationUpdates();
  const path = ws(`/v1/awaken/environments/${encodeURIComponent(id)}/sandbox-execution-policy`);
  const binding = useQuery({
    queryKey: ["environment-sandbox-policy", path],
    queryFn: () => api.get<SandboxPolicyBinding>(path),
    retry: false,
  });
  if (binding.isPending) return <Pill tone="neutral">{uiText("Loading…")}</Pill>;
  if (binding.error) return <span className="stack">
    <Pill tone="warn">{uiText("Unknown")}</Pill>
    <ApiProblemNotice intent="read" error={binding.error} actions={<Button variant="ghost" onClick={() => void binding.refetch()}>{uiText("Retry read")}</Button>} />
  </span>;
  if (!binding.data) return <Pill tone="warn">{uiText("Not reported")}</Pill>;
  const deferred = binding.data.provisioning === "on_tool_use";
  return (
    <Pill tone={deferred ? "info" : "neutral"}>
      {(deferred ? uiText("first Hand tool") : uiText("eager"))}
    </Pill>
  );
}

/** Read recovery never replays an unkeyed command or proves its original result. */
function EnvironmentCurrentRead({ id }: { id: string }) {
  useTranslationUpdates();
  const path = ws(`/v1/environments/${encodeURIComponent(id)}`);
  const current = useQuery({ queryKey: ["environment", path], queryFn: () => api.get<Environment>(path), enabled: false, retry: false });
  return <section className="stack" aria-label={uiText("Current Environment")}>
    <Button disabled={current.isFetching} onClick={() => void current.refetch()}>{uiText("Read current state")}</Button>
    {current.error && <ApiProblemNotice intent="read" error={current.error} />}
    {current.isSuccess && current.isFetchedAfterMount && <><h3>{uiText("Current Environment")}</h3><TechnicalId value={current.data.id} /><strong>{current.data.name}</strong>
      <pre style={{ whiteSpace: "pre-wrap", overflowWrap: "anywhere" }}>{JSON.stringify(current.data, null, 2)}</pre></>}
  </section>;
}

function CreateModal({ onClose }: { onClose: () => void }) {
  useTranslationUpdates();
  const app = useApp();
  const workspace = app.workspaceId;
  const qc = useQueryClient();
  const [name, setName] = useState("");
  const [description, setDescription] = useState("");
  const [placement, setPlacement] = useState<"cloud" | "self_hosted">("cloud");
  const [net, setNet] = useState<"unrestricted" | "limited">("unrestricted");
  const [hosts, setHosts] = useState("");
  const [allowMcpServers, setAllowMcpServers] = useState(true);
  const [allowPackageManagers, setAllowPackageManagers] = useState(true);
  const [packages, setPackages] = useState<PackageDraft>(emptyPackages);
  const [provisioning, setProvisioning] = useState<SandboxProvisioning>("eager");
  const confirm = useConfirm();
  const identity = useRef(new IdempotencyScope("console-environment-create"));
  const attempt = useRef<{
    scope: string;
    input: { command_id: string; name: string; description: string; config: EnvironmentConfig; sandbox_policy?: { policy_id: string; version: number } };
    policy: ReturnType<typeof buildDeferredSandboxPolicy>;
    policyReady: boolean;
    uncertain: boolean;
  } | undefined>(undefined);
  const effectiveProvisioning = resolveEnvironmentProvisioning(placement, provisioning);
  const handlePlacementChange = (next: "cloud" | "self_hosted") => {
    setPlacement(next);
    setProvisioning((current) => resolveEnvironmentProvisioning(next, current));
  };
  const create = useMutation({
    mutationFn: async () => {
      if (!attempt.current) {
        const nextProvisioning = resolveEnvironmentProvisioning(placement, provisioning);
        assertSandboxProvisioningPlacement(placement, nextProvisioning);
        const intent = {
          name: normalizeEnvironmentName(name),
          description,
          config: buildEnvironmentConfig(placement, net, hosts, packages, allowMcpServers, allowPackageManagers),
          provisioning: nextProvisioning,
        };
        const commandId = identity.current.headersFor(intent)["idempotency-key"];
        const policy = buildDeferredSandboxPolicy(commandId, placement, nextProvisioning);
        attempt.current = { scope: ws("/v1/"), input: {
          command_id: commandId, name: intent.name, description, config: intent.config,
          ...(policy ? { sandbox_policy: { policy_id: policy.id, version: 1 } } : {}),
        }, policy, policyReady: false, uncertain: false };
      }
      const original = attempt.current;
      assertRequestWorkspace(original.scope);
      if (original.policy && !original.policyReady) {
        const path = `${original.scope}awaken/sandbox-execution-policies`;
        let policy: SandboxExecutionPolicy;
        try { policy = await api.post<SandboxExecutionPolicy>(path, original.policy); }
        catch (error) {
          // This immutable resource has one exact id/version. A repeated create
          // conflicts instead of appending; only its original read can confirm it.
          if (!(error instanceof ApiClientError) || error.status !== 409) throw error;
          policy = await api.get<SandboxExecutionPolicy>(`${path}/${encodeURIComponent(original.policy.id)}/versions/1`);
        }
        assertRequestWorkspace(original.scope);
        if (policy.id !== original.policy.id || policy.version !== 1 || policy.disabled || policy.provisioning !== "on_tool_use"
          || !policy.config || Array.isArray(policy.config) || !Object.entries(policy.config).every(([key, value]) => ["requests", "limits"].includes(key)
            && value != null && typeof value === "object" && !Array.isArray(value) && Object.keys(value).length === 0)) {
          throw new Error(uiText("The Sandbox policy does not match the original Environment request."));
        }
        original.policyReady = true;
      }
      assertRequestWorkspace(original.scope);
      // The existing application atomically owns Environment + exact binding
      // + registration intent. Never create an Environment and bind it later.
      const environment = await api.post<{ id: string }>(`${original.scope}awaken/environments`, original.input);
      assertRequestWorkspace(original.scope);
      if (!environment.id?.trim()) throw new Error(uiText("The Environment creation receipt is not confirmed."));
      return environment;
    },
    onSuccess: () => {
      identity.current.complete();
      attempt.current = undefined;
      void qc.invalidateQueries({ queryKey: ["environments", workspace] });
      onClose();
    },
    onError: (error) => {
      if (!attempt.current) return;
      const refused = error instanceof ApiClientError && [400, 401, 403, 404, 409, 422].includes(error.status);
      if (!attempt.current.uncertain && refused && !(error as ApiClientError).environmentCommit) attempt.current = undefined;
      else attempt.current.uncertain = true;
    },
  });
  const committed = create.error instanceof ApiClientError ? create.error.environmentCommit : undefined;
  const originalUnavailable = Boolean(committed && !committed.revision);
  const unconfirmed = create.isError && Boolean(attempt.current);
  const locked = create.isPending || unconfirmed;
  const dirty = Boolean(name.trim() || description || placement !== "cloud" || net !== "unrestricted" || hosts || !allowMcpServers || !allowPackageManagers || effectiveProvisioning !== "eager" || hasPackageRequirements(packages));
  useUnsavedGuard(locked || dirty, uiText("Your Environment request is not confirmed. Keep it here to continue."));
  const requestClose = () => {
    if (create.isPending || (unconfirmed && !committed)) return false;
    if (committed) {
      void confirm({ title: uiText("Close the saved Environment receipt?"), body: uiText(committed.revision ? "The Environment is saved. Registration is pending; creating another Environment will not recover this request."
        : "Read the current Environment before starting another request. This does not confirm the original result."), confirmLabel: uiText("Close") }).then(yes => {
        if (yes) { void qc.invalidateQueries({ queryKey: ["environments", workspace] }); onClose(); }
      });
      return false;
    }
    if (!dirty) { onClose(); return; }
    void confirm({ title: uiText("Discard this Environment request?"), confirmLabel: uiText("Discard") }).then(yes => { if (yes) onClose(); });
    return false;
  };

  return (
    <Modal title={uiText("New environment")} onClose={requestClose}>
        <fieldset disabled={locked} style={{ border: 0, padding: 0, margin: 0 }}>
        <TextField label={uiText("Name")} value={name} onChange={(e) => setName(e.target.value)} placeholder={uiText("claude-sandbox-github")} />
        <TextField label={uiText("Description")} value={description} onChange={(e) => setDescription(e.target.value)} placeholder={uiText("What this Environment is for")} />

        <div className="ui-field">
          <label>{uiText("Placement")}</label>
          <Segmented
            options={[
              { value: "cloud", label: uiText("cloud") },
              { value: "self_hosted", label: uiText("self-hosted") },
            ]}
            value={placement}
            onChange={handlePlacementChange}
          />
          <span className="mut">
            {(placement === "cloud" ? uiText("Managed by your configured Awaken Agents deployment.") : uiText("Your own worker polls the work queue."))}
          </span>
        </div>

        {placement === "cloud" && (
            <div className="ui-field">
              <label>{uiText("Networking")}</label>
              <Segmented
                options={[
                  { value: "unrestricted", label: uiText("unrestricted") },
                  { value: "limited", label: uiText("limited") },
                ]}
                value={net}
                onChange={setNet}
              />
              {net === "limited" && (
                <>
                  <input className="ui-input mono" placeholder={uiText("api.example.com, *.foo.com")} value={hosts} onChange={(e) => setHosts(e.target.value)} />
                  <label className="row"><input type="checkbox" checked={allowMcpServers} onChange={(event) => setAllowMcpServers(event.target.checked)} />{uiText("Allow configured MCP servers")}</label>
                  <label className="row"><input type="checkbox" checked={allowPackageManagers} onChange={(event) => setAllowPackageManagers(event.target.checked)} />{uiText("Allow public package registries")}</label>
                </>
              )}
            </div>
        )}

        {placement === "cloud" && <PackageFields value={packages} onChange={setPackages} />}

        {placement === "self_hosted" && (
          <div className="ui-field">
            <label>{uiText("Sandbox creation")}</label>
            <Segmented
              options={[
                { value: "eager", label: uiText("before first turn") },
                { value: "on_tool_use", label: uiText("on first Hand tool") },
              ]}
              value={provisioning}
              onChange={setProvisioning}
            />
            <span className="mut">
              {(provisioning === "on_tool_use" ? uiText("Native Awaken can answer with text, MCP, and instruction-only Skills without creating a Sandbox. The first filesystem, process, or sandbox-network tool waits for it to become ready.") : uiText("Create the Sandbox while the Session runtime is prepared."))}
            </span>
          </div>
        )}

        </fieldset>
        {create.error instanceof Error && <ApiProblemNotice error={create.error} />}
        {committed && <EnvironmentCurrentRead id={committed.id} />}
        {unconfirmed && !originalUnavailable && <InlineNotice tone="warning">{uiText("The Environment request is unconfirmed. Retry the same request before changing its settings.")}</InlineNotice>}
        <div className="row" style={{ justifyContent: "flex-end" }}>
          <Button disabled={create.isPending || (unconfirmed && !committed)} onClick={requestClose}>{uiText(committed ? "Close" : "Cancel")}</Button>
          {!originalUnavailable && <Button variant="primary" disabled={create.isPending} onClick={() => create.mutate()}>
            {uiText(unconfirmed ? "Retry the same request" : "Create")}
          </Button>}
        </div>
    </Modal>
  );
}

/** Only an explicit rejection proves an unkeyed write did not commit. */
export function environmentCommandNeedsRead(error: unknown): boolean {
  return !(error instanceof ApiClientError) || Boolean(error.environmentCommit)
    || ![400, 401, 403, 404, 409, 422].includes(error.status);
}

function EditModal({ environment, onClose }: { environment: Environment; onClose: () => void }) {
  useTranslationUpdates();
  const app = useApp();
  const qc = useQueryClient();
  const [name, setName] = useState(environment.name);
  const [description, setDescription] = useState(environment.description ?? "");
  const [placement, setPlacement] = useState<"cloud" | "self_hosted">(environment.config.type);
  const initialNetworking = environment.config.networking;
  const [net, setNet] = useState<"unrestricted" | "limited">(initialNetworking?.type === "limited" ? "limited" : "unrestricted");
  const [hosts, setHosts] = useState(initialNetworking?.type === "limited" ? (initialNetworking.allowed_hosts ?? []).join(", ") : "");
  const [allowMcpServers, setAllowMcpServers] = useState(initialNetworking?.type === "limited" ? initialNetworking.allow_mcp_servers ?? false : true);
  const [allowPackageManagers, setAllowPackageManagers] = useState(initialNetworking?.type === "limited" ? initialNetworking.allow_package_managers ?? false : true);
  const [packages, setPackages] = useState<PackageDraft>(() => packageDraft(environment.config.packages));
  const update = useMutation({
    mutationFn: () => api.post<Environment>(ws(`/v1/environments/${environment.id}`), {
      name: name.trim() || environment.name,
      description,
      config: buildEnvironmentUpdateConfig(placement, net, hosts, packages, allowMcpServers, allowPackageManagers),
    }),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: ["environments", app.workspaceId] });
      void qc.invalidateQueries({
        queryKey: [
          "environment-sandbox-policy",
          ws(`/v1/awaken/environments/${encodeURIComponent(environment.id)}/sandbox-execution-policy`),
        ],
      });
      onClose();
    },
  });
  const unconfirmed = update.isError && environmentCommandNeedsRead(update.error);
  const confirm = useConfirm();
  const dirty = name !== environment.name || description !== (environment.description ?? "")
    || JSON.stringify(buildEnvironmentUpdateConfig(placement, net, hosts, packages, allowMcpServers, allowPackageManagers))
      !== JSON.stringify(buildEnvironmentUpdateConfig(environment.config.type,
        initialNetworking?.type === "limited" ? "limited" : "unrestricted",
        initialNetworking?.type === "limited" ? (initialNetworking.allowed_hosts ?? []).join(", ") : "",
        packageDraft(environment.config.packages), initialNetworking?.type === "limited" ? initialNetworking.allow_mcp_servers ?? false : true,
        initialNetworking?.type === "limited" ? initialNetworking.allow_package_managers ?? false : true));
  useUnsavedGuard(update.isPending || dirty || unconfirmed, uiText("You have unsaved changes. Leave anyway?"));
  const requestClose = () => {
    if (update.isPending) return false;
    if (!dirty && !unconfirmed) { onClose(); return; }
    void confirm({ title: uiText(unconfirmed ? "Leave this unconfirmed Environment request?" : "Discard this Environment request?"),
      body: unconfirmed ? uiText("Read the current Environment before starting another request. This does not confirm the original result.") : undefined,
      confirmLabel: uiText(unconfirmed ? "Leave" : "Discard") }).then(yes => { if (yes) onClose(); });
    return false;
  };
  return (
    <Modal
      title={<>{uiText("Edit environment")} · {environment.name}</>}
      onClose={requestClose}
      width="min(820px, 94vw)"
      footer={<><Button disabled={update.isPending} onClick={requestClose}>{uiText("Close")}</Button>{!unconfirmed && <Button variant="primary" disabled={update.isPending} onClick={() => update.mutate()}>{uiText("Save new revision")}</Button>}</>}
    >
      <div className="stack">
        <fieldset disabled={update.isPending || unconfirmed} style={{ border: 0, padding: 0, margin: 0 }} className="stack">
        <div className="grid-2"><TextField label={uiText("Name")} value={name} onChange={(event) => setName(event.target.value)} /><TextField label={uiText("Description")} value={description} onChange={(event) => setDescription(event.target.value)} /></div>
        <div className="ui-field"><label>{uiText("Placement")}</label><Segmented value={placement} onChange={setPlacement} options={[{ value: "cloud", label: uiText("cloud") }, { value: "self_hosted", label: uiText("self-hosted") }]} /></div>
        <div className="ui-field"><label>{uiText("Sandbox creation")}</label><div><SandboxTiming id={environment.id} /></div></div>
        {placement === "cloud" && <>
          <div className="ui-field"><label>{uiText("Networking")}</label><Segmented value={net} onChange={setNet} options={[{ value: "unrestricted", label: uiText("unrestricted") }, { value: "limited", label: uiText("limited") }]} />
          {net === "limited" && <><TextField label={uiText("Allowed hosts")} mono value={hosts} onChange={(event) => setHosts(event.target.value)} /><label className="row"><input type="checkbox" checked={allowMcpServers} onChange={(event) => setAllowMcpServers(event.target.checked)} />{uiText("Allow configured MCP servers")}</label><label className="row"><input type="checkbox" checked={allowPackageManagers} onChange={(event) => setAllowPackageManagers(event.target.checked)} />{uiText("Allow public package registries")}</label></>}</div>
          <PackageFields value={packages} onChange={setPackages} />
        </>}
        <InlineNotice tone="info" icon={<Info />}><span>{uiText("Saving creates a new immutable Environment revision. Existing Sessions keep their frozen revision.")}</span></InlineNotice>
        </fieldset>
        {unconfirmed && <InlineNotice tone="warning">{uiText("Read the current Environment before starting another request. This does not confirm the original result.")}</InlineNotice>}
        {unconfirmed && <EnvironmentCurrentRead id={environment.id} />}
        {update.error instanceof Error && <ApiProblemNotice error={update.error} />}
      </div>
    </Modal>
  );
}

export default function EnvironmentsSurface() {
  return <EnvironmentsWorkspace key={ws("/v1/environments")} />;
}

function EnvironmentsWorkspace() {
  useTranslationUpdates();
  const app = useApp();
  const workspace = app.workspaceId;
  const qc = useQueryClient();
  const confirm = useConfirm();
  const toast = useToast();
  const [creating, setCreating] = useState(false);
  const [editing, setEditing] = useState<Environment | null>(null);
  const envs = useQuery({
    queryKey: ["environments", workspace],
    queryFn: () => api.get<Page<Environment>>(ws("/v1/environments")),
    refetchInterval: 30_000,
  });
  const archive = useMutation({
    mutationFn: (id: string) => api.post(ws(`/v1/environments/${id}/archive`)),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: ["environments", workspace] });
      toast.ok(uiText("Environment archived."));
    },
    onError: () => { void qc.invalidateQueries({ queryKey: ["environments", workspace] }); },
  });
  const archiveEnvironment = async (id: string) => {
    const approved = await confirm({
      title: uiText("Archive this environment?"),
      body: uiText("New sessions can no longer select it. Existing sessions are not deleted."),
      confirmLabel: uiText("Archive"),
    });
    if (approved) archive.mutate(id);
  };
  const rows = envs.data?.data ?? [];

  return (
    <>
      <div className="row" style={{ justifyContent: "space-between" }}>
        <span />
        <Button variant="primary" onClick={() => setCreating(true)}>
          <Plus /> {uiText("New environment")}
        </Button>
      </div>
      {archive.error && <ApiProblemNotice error={archive.error} actions={<Button onClick={() => {
        // An unkeyed archive is never replayed by read recovery. A successful
        // fresh list lets the user inspect current facts before a new decision.
        void envs.refetch().then(result => { if (result.isSuccess) archive.reset(); });
      }}>{uiText("Read current state")}</Button>} />}
      {envs.error instanceof Error && <ApiProblemNotice intent="read" error={envs.error} actions={<Button onClick={() => void envs.refetch()}>{uiText("Try again")}</Button>} />}
      <Card className="responsive-table-card" style={{ padding: 0 }}>
        <table className="ui-data-grid__table">
          <thead>
            <tr>
              <th>{uiText("Environment")}</th>
              <th>{uiText("Placement")}</th>
              <th>{uiText("Networking")}</th>
              <th>{uiText("Sandbox creation")}</th>
              <th>{uiText("Queue")}</th>
              <th />
            </tr>
          </thead>
          <tbody>
            {rows.map((e) => (
              <tr key={e.id}>
                <td data-label={uiText("Environment")}>
                  <strong>{e.name}</strong>
                  <TechnicalId value={e.id} />
                </td>
                <td data-label={uiText("Placement")}>
                  <Pill tone={e.config.type === "self_hosted" ? "agent" : "neutral"}>
                    {(e.config.type === "self_hosted" ? uiText("self-hosted") : uiText("cloud"))}
                  </Pill>
                </td>
                <td className="mut" data-label={uiText("Networking")}>{networkingLabel(e.config, app.locale)}</td>
                <td data-label={uiText("Sandbox creation")}><SandboxTiming id={e.id} /></td>
                <td data-label={uiText("Queue")}>{(e.archived_at ? <span className="mut">—</span> : <EnvQueue id={e.id} />)}</td>
                <td className="responsive-table-actions" style={{ textAlign: "right" }}>
                  {e.id === BUILTIN_LOCAL_ENVIRONMENT_ID ? (
                    <Pill tone="neutral">{uiText("Local · built-in")}</Pill>
                  ) : e.archived_at ? (
                    <Pill tone="neutral">{uiText("archived")}</Pill>
                  ) : (
                    <>
                      <Button variant="ghost" onClick={() => setEditing(e)}>{uiText("Edit")}</Button>
                      <Button
                        variant="ghost"
                        disabled={archive.variables === e.id && (archive.isPending || (archive.isError && environmentCommandNeedsRead(archive.error)))}
                        onClick={() => void archiveEnvironment(e.id)}
                      >
                        {(archive.isPending && archive.variables === e.id ? uiText("Archiving…") : uiText("Archive"))}
                      </Button>
                    </>
                  )}
                </td>
              </tr>
            ))}
            {!envs.error && rows.length === 0 && (
              <tr>
                <td colSpan={6} className="mut">
                  {(envs.isLoading ? "…" : uiText("No Environments yet. Create one when placement, packages, network, or Sandbox policy differs from the local default."))}
                  {!envs.isLoading && <PageNextStep />}
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </Card>
      {creating && <CreateModal onClose={() => setCreating(false)} />}
      {editing && <EditModal environment={editing} onClose={() => setEditing(null)} />}
    </>
  );
}

export function resolveEnvironmentProvisioning(
  placement: "cloud" | "self_hosted",
  provisioning: SandboxProvisioning,
): SandboxProvisioning {
  return placement === "self_hosted" ? provisioning : "eager";
}

export function normalizeEnvironmentName(name: string, fallback = "environment"): string {
  return name.trim() || fallback;
}

export function canMutateEnvironment(
  environment: Pick<Environment, "id" | "archived_at">,
): boolean {
  return environment.id !== BUILTIN_LOCAL_ENVIRONMENT_ID && !environment.archived_at;
}

export function buildDeferredSandboxPolicy(
  environmentId: string,
  placement: "cloud" | "self_hosted",
  provisioning: SandboxProvisioning,
): Pick<SandboxExecutionPolicy, "id" | "config" | "provisioning" | "disabled"> | null {
  if (provisioning !== "on_tool_use") return null;
  assertSandboxProvisioningPlacement(placement, provisioning);
  return {
    id: `environment-${environmentId}-sandbox`,
    config: {},
    provisioning: "on_tool_use",
    disabled: false,
  };
}

function assertSandboxProvisioningPlacement(
  placement: "cloud" | "self_hosted",
  provisioning: SandboxProvisioning,
): void {
  if (provisioning === "on_tool_use" && placement !== "self_hosted") {
    throw new Error("on_tool_use Sandbox provisioning requires a self-hosted native Awaken Environment");
  }
}

export function isolationLabel(config: EnvironmentConfig): string {
  return config.networking?.type ?? "provider default";
}

export function networkingLabel(config: EnvironmentConfig, locale: import("../i18n").AgentsLocale = "en"): string {
  const value = isolationLabel(config);
  return textForLocale(locale, value === "provider default" ? "Provider default" : value === "unrestricted" ? "Unrestricted" : "Allowlist");
}

export function buildEnvironmentConfig(
  placement: "cloud" | "self_hosted",
  networking: "unrestricted" | "limited",
  hosts: string,
  packages: PackageDraft = emptyPackages(),
  allowMcpServers = true,
  allowPackageManagers = true,
): EnvironmentConfig {
  if (placement === "self_hosted") return { type: "self_hosted" };
  const config: EnvironmentConfig = {
    type: "cloud",
    networking: networking === "limited"
      ? {
          type: "limited",
          allowed_hosts: hosts.split(",").map((host) => host.trim()).filter(Boolean),
          allow_mcp_servers: allowMcpServers,
          allow_package_managers: allowPackageManagers,
        }
      : { type: "unrestricted" },
  };
  if (hasPackageRequirements(packages)) {
    config.packages = {
      type: "packages",
      ...Object.fromEntries(PACKAGE_MANAGERS.map((manager) => [manager, parsePackageList(packages[manager])])),
    };
  }
  return config;
}

/** Updates must send an explicit null when the user clears every package field.
 * Omitting the field means "preserve the previous package requirements" in the
 * Managed Agents PATCH contract. */
export function buildEnvironmentUpdateConfig(
  placement: "cloud" | "self_hosted",
  networking: "unrestricted" | "limited",
  hosts: string,
  packages: PackageDraft = emptyPackages(),
  allowMcpServers = true,
  allowPackageManagers = true,
): EnvironmentUpdateConfig {
  const config = buildEnvironmentConfig(placement, networking, hosts, packages, allowMcpServers, allowPackageManagers);
  if (placement === "cloud" && !hasPackageRequirements(packages)) return { ...config, packages: null };
  return config;
}
