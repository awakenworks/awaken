// @formal surface requirement=protocol.mcp.mcp_protocol
// @formal reason: Session integrations project MCP connections from the immutable Session snapshot;
// @formal reason: display state cannot prove peer activation or protocol behavior.
import { agentEditorPath } from "../../lib/navigation/paths";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { ArrowRight } from "@awaken/ui/icons";
import { Card, InlineNotice } from "@awaken/ui/core";
import { Link } from "react-router";
import { EmptyState, Pill } from "../ui";
import type { Session } from "../../lib/api/types";

function objectOf(value: unknown): Record<string, unknown> {
  return value && typeof value === "object" && !Array.isArray(value)
    ? value as Record<string, unknown>
    : {};
}

export default function SessionIntegrations({ session, workspaceId }: { session?: Session; workspaceId: string }) {
  useTranslationUpdates();
  const servers = (session?.agent.mcp_servers ?? []).map(objectOf);
  const agentHref = session?.agent.id
    ? agentEditorPath(workspaceId, session.agent.id, "integrations")
    : null;
  return (
    <Card style={{ marginTop: 10 }}>
      <div className="row" style={{ justifyContent: "space-between", alignItems: "flex-start" }}>
        <div>
          <h2 className="section-title">{uiText("MCP configuration for this Session")}</h2>
          <p className="hint">{uiText("These are the selected MCP servers. Inspect Activity for connection attempts, tool calls, and failures.")}</p>
        </div>
        <Pill tone="neutral">
          {servers.length} {uiText("configured")}
        </Pill>
      </div>
      {agentHref && (
        <InlineNotice
          tone="info"
          actions={
            <>
              <Link to={agentHref}>{uiText("Open current MCP configuration")} <ArrowRight /></Link>
            </>
          }
          style={{ marginTop: 10 }}
        >
          <span>{uiText("These settings belong to this Session. Editing the current Agent affects future Sessions after publication.")}</span>
        </InlineNotice>
      )}
      {(servers.length === 0 ? (
        <EmptyState
          title={uiText("No MCP servers selected.")}
          hint={uiText("Choose MCP integrations in the Agent configuration before starting a new Session.")}
        />
      ) : (
        <div className="stack">
          {servers.map((server, index) => (
            <div className="row" key={`${String(server.name)}-${index}`} style={{ justifyContent: "space-between" }}>
              <span style={{ display: "flex", flexDirection: "column", gap: 3 }}>
                <strong>{(typeof server.name === "string" ? server.name : uiText("MCP server"))}</strong>
                <code className="mut">
                  {typeof server.url === "string"
                    ? server.url
                    : server.type === "sandbox_stdio" && typeof server.command === "string"
                      ? `sandbox stdio · ${server.command}`
                      : "—"}
                </code>
              </span>
              <span className="row">
                {server.prompts_as_skills === true && (
                  <Pill tone="agent">{uiText("remote Skills")}</Pill>
                )}
                <Pill tone="neutral">{uiText("configured")}</Pill>
              </span>
            </div>
          ))}
        </div>
      ))}
    </Card>
  );
}
