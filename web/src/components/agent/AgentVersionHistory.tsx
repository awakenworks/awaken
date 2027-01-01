// @formal surface requirement=control.agent_profiles.immutable_profile
// @formal reason: Version history queries and renders published Agent revisions; the browser list cannot
// @formal reason: prove persistence or profile immutability.
import { text as uiText, useTranslationUpdates, RichText as UiText } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { Button, InlineNotice } from "@awaken/ui/core";
import { isAbsent } from "../../lib/api/client";
import { agentVersionLifecycle, safeAgentVersion, useAgentVersions } from "../../lib/agent-versions";
import { modelSelectionLabel } from "../../lib/agent-model-selection";
import { useApp } from "../../lib/app-state";
import { dateTimeLabel } from "../../lib/presentation";
import { Pill, TechnicalId } from "../ui";

export default function AgentVersionHistory({ agentId, enabled }: { agentId: string; enabled: boolean }) {
  useTranslationUpdates();
  const app = useApp();
  const { history: versions, current, rows } = useAgentVersions(agentId, enabled);

  return (
    <section className="agent-version-history" aria-labelledby="agent-version-history-title">
      <div className="row" style={{ justifyContent: "space-between", alignItems: "flex-start" }}>
        <div>
          <h3 id="agent-version-history-title">{uiText("Agent version history")}</h3>
          <p className="hint">{uiText("Published configurations remain immutable. Lifecycle changes are shown separately; draft edits never rewrite an existing Session.")}</p>
        </div>
        {rows.length > 0 && <Pill tone="neutral">{rows.length} {uiText("versions")}</Pill>}
      </div>
      {(versions.isLoading ? (
        <span className="mut">…</span>
      ) : (versions.error && !isAbsent(versions.error) ? (
        <ApiProblemNotice error={versions.error} />
      ) : (rows.length === 0 ? (
        <p className="mut">{uiText("No published versions yet. Review the draft diff, then publish the first immutable version.")}</p>
      ) : (
        <div role="list" aria-label={uiText("Published Agent versions")}>
          {rows.map((version) => (
            <div role="listitem" key={version.version} className="agent-version-row">
              <span>
                <strong><UiText message="v{value0}" values={{ value0: version.version }} /></strong>
                {agentVersionLifecycle(version) !== "published" ? <Pill tone="neutral">{uiText(agentVersionLifecycle(version))}</Pill>
                  : version.version === current.data?.version && safeAgentVersion(version.version) ? <Pill tone="ok">{uiText("latest published")}</Pill> : null}
              </span>
              <span className="mut">{modelSelectionLabel(version.model) || "—"}</span>
              <span className="mut"><UiText message="{value0} {value1} · {value2} MCP · {value3} Skills" values={{ value0: version.tools.length, value1: uiText("tools"), value2: version.mcp_servers.length, value3: version.skills.length }} /></span>
              <span className="mut">{dateTimeLabel(version.updated_at, app.locale)}</span>
              <TechnicalId value={`${version.id}@${version.version}`} />
            </div>
          ))}
        </div>
      ))))}
      {versions.hasNextPage ? <Button disabled={versions.isFetchingNextPage} onClick={() => void versions.fetchNextPage()}>{uiText("Load more versions")}</Button> : null}
      {versions.isFetchNextPageError ? <InlineNotice tone="warning" actions={<Button onClick={() => void versions.fetchNextPage()}>{uiText("Retry")}</Button>}>{uiText("More versions could not be loaded. The visible history is kept.")}</InlineNotice> : null}
    </section>
  );
}
