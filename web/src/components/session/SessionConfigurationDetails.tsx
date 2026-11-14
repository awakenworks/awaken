// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Session configuration details read only the Session response, never the current Draft.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import type { Session } from "../../lib/api/types";

/** Read only the Session response, never substitute the current Agent draft. */
export default function SessionConfigurationDetails({ session }: { session: Session }) {
  useTranslationUpdates();
  const agent = session.agent;
  const sections = [
    { label: uiText("Tools & permissions"), value: agent.tools },
    { label: uiText("Skills"), value: agent.skills },
    { label: uiText("MCP integrations"), value: agent.mcp_servers },
    { label: uiText("Orchestration"), value: agent.multiagent },
  ];
  return <div className="stack" aria-label={uiText("Reported Session configuration")}>
    <details><summary>{uiText("System instructions")}</summary>
      <pre className="session-input-preview" tabIndex={0}>{agent.system ?? uiText("No system instructions reported.")}</pre>
    </details>
    {sections.map(({ label, value }) => <details key={label}><summary>{label}</summary>
      <pre className="session-input-preview" tabIndex={0}>{JSON.stringify(value, null, 2)}</pre>
    </details>)}
  </div>;
}
