// @formal surface requirement=control.admin_publication.audited_publication
// @formal reason: The run dialog selects Draft trial, exact-version test or publication before a Session.
import { Button, InlineNotice, SelectField } from "@awaken/ui/core";
import { useEffect, useState } from "react";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import type { AgentConfig, AgentConfigItem, InputBinding } from "../../lib/api/types";
import { isAbsent } from "../../lib/api/client";
import { agentVersionFromQuery, agentVersionLifecycle, safeAgentVersion, useAgentVersions } from "../../lib/agent-versions";
import type { ApplicationProtocol } from "../../lib/api/application-protocol";
import { modelSelectionLabel } from "../../lib/agent-model-selection";
import { sessionEnvironmentAvailable, useSessionEnvironments } from "../../lib/session-environments";
import SessionEnvironmentPicker from "../session/SessionEnvironmentPicker";
import SandboxPane from "../session/SandboxPane";
import PublishedAgentTest from "../session/PublishedAgentTest";
import AgentComparisonPane from "./AgentComparisonPane";
import AgentFirstRunPanel, { type AgentFirstRunProps } from "./AgentFirstRunPanel";

/** The one run dialog's targets: try the draft, test or compare a published
 * version, or publish the reviewed draft and start a real Session. */
export type AgentTestTarget = "draft" | "published" | "compare" | "run";

export default function AgentTestsWorkbench({ draft, resources, canPreview, saved, agentId, target, onTargetChange, onConfigure, firstRun, environmentId, onEnvironmentChange, initialMessage, requestedVersion, initialProtocol }: {
  draft: AgentConfig;
  resources: InputBinding[];
  canPreview: boolean;
  saved?: AgentConfigItem;
  agentId?: string;
  target: AgentTestTarget;
  onTargetChange: (target: AgentTestTarget) => void;
  onConfigure?: (path?: string) => void;
  firstRun?: AgentFirstRunProps;
  environmentId: string;
  onEnvironmentChange: (id: string) => void;
  initialMessage?: string;
  requestedVersion?: string;
  initialProtocol?: ApplicationProtocol;
}) {
  useTranslationUpdates();
  const versions = useAgentVersions(agentId);
  const environments = useSessionEnvironments();
  const [version, setVersion] = useState(requestedVersion);
  useEffect(() => { setVersion(requestedVersion); }, [agentId, requestedVersion]);
  const publishedRows = versions.rows.filter((row) => safeAgentVersion(row.version) && agentVersionLifecycle(row) === "published");
  const currentPublished = versions.current.data && agentVersionLifecycle(versions.current.data) === "published" ? versions.current.data : undefined;
  const selected = publishedRows.find((row) => row.version === (version === undefined ? currentPublished?.version : agentVersionFromQuery(version)));
  const lifecycleBlocked = Boolean(saved?.archived_at || saved?.disabled_at || versions.current.data?.archived_at || versions.current.data?.disabled_at);
  const environmentAvailable = sessionEnvironmentAvailable(environmentId, environments.data?.data);
  const publishedEnabled = !lifecycleBlocked && Boolean(selected) && environmentAvailable;
  const error = [versions.current.error, versions.history.error].find((cause) => cause && !isAbsent(cause));
  const refresh = () => { void versions.current.refetch(); void versions.history.refetch(); };
  const labels = { draft: uiText("Try the draft"), published: uiText("Published version"), compare: uiText("Compare versions"), run: uiText("Publish and run") };
  const targets = (["draft", "published", "compare", "run"] as const).filter((value) => value !== "run" || firstRun);
  return <div className="agent-tests-workspace ui-stack">
    <div role="group" aria-label={uiText("Agent test targets")} className="row">
      {targets.map((value) => <Button key={value} aria-pressed={target === value}
        variant={target === value ? "primary" : "secondary"} onClick={() => onTargetChange(value)}>{labels[value]}</Button>)}
    </div>
    <SessionEnvironmentPicker value={environmentId} onChange={onEnvironmentChange} label={uiText("Test Environment")}
      environments={environments.data?.data} error={environments.error} onRetry={() => void environments.refetch()} />
    {firstRun && <div role="region" aria-label={labels.run} hidden={target !== "run"} className="agent-first-run">
      <AgentFirstRunPanel {...firstRun} environmentId={environmentId} environmentAvailable={environmentAvailable} />
    </div>}
    <div hidden={target !== "published" && target !== "compare"} className="ui-stack">
      <SelectField label={uiText("Published version")} value={version ?? selected?.version ?? ""} onChange={(event) => setVersion(event.target.value)}>
        {!selected ? <option value="">{uiText("Select a published Agent…")}</option> : null}
        {version && !selected ? <option value={version}>{version}</option> : null}
        {publishedRows.map((row) => <option key={row.version} value={row.version}>{uiText("v{value0}", { values: { value0: row.version } })} · {modelSelectionLabel(row.model)}</option>)}
      </SelectField>
      <div className="row"><Button onClick={refresh} disabled={!agentId}>{uiText("Refresh versions")}</Button>
        {versions.history.hasNextPage ? <Button disabled={versions.history.isFetchingNextPage} onClick={() => void versions.history.fetchNextPage()}>{uiText("Load more versions")}</Button> : null}</div>
      {!publishedRows.length && !versions.current.isLoading ? <InlineNotice tone="info">{uiText("No published versions yet. Review the draft diff, then publish the first immutable version.")}</InlineNotice> : null}
      {lifecycleBlocked ? <InlineNotice tone="warning">{uiText("This Agent is disabled or archived. Published tests cannot start new Sessions.")}</InlineNotice> : null}
      {version !== undefined && !selected && !versions.history.isLoading ? <InlineNotice tone="warning">{uiText("Choose a valid published version. The selected version is never replaced silently.")}</InlineNotice> : null}
      {versions.rows.some((row) => !safeAgentVersion(row.version)) ? <InlineNotice tone="warning">{uiText("Some version coordinates cannot be represented safely in this browser and cannot be executed here.")}</InlineNotice> : null}
      {error ? <ApiProblemNotice error={error} tone="warning" actions={<Button onClick={refresh}>{uiText("Retry")}</Button>} /> : null}
    </div>
    {/* Targets remain mounted: presentation changes never recreate Sessions. */}
    <div role="region" aria-label={labels.draft} hidden={target !== "draft"}><SandboxPane draft={draft} resources={resources} canPreview={canPreview} environmentAvailable={environmentAvailable} environmentId={environmentId} onConfigure={onConfigure} initialMessage={initialMessage} /></div>
    <div role="region" aria-label={labels.published} hidden={target !== "published"}><PublishedAgentTest selected={selected} environmentId={environmentId} enabled={publishedEnabled} initialProtocol={initialProtocol} /></div>
    <div role="region" aria-label={labels.compare} hidden={target !== "compare"}><AgentComparisonPane draft={draft} resources={resources} published={selected} environmentId={environmentId} enabled={canPreview && publishedEnabled} /></div>
  </div>;
}
