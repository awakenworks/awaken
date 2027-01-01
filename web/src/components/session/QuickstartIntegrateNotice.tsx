// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: The Quickstart integrate step's notice pointing at the SDK example; it renders guidance
// @formal reason: and owns no configuration. Classification only, not formal evidence.
import { text as uiText, useTranslationUpdates } from "../../i18n";
// Step 4 of the Quickstart arc, rendered on the durable Session route. The
// editor owns steps 1–3; this points from a server-read Session to integration.
// The query is presentational, not proof that prior steps or the first task
// finished. Dismissing the notice changes no Session fact.

import { ArrowRight, Info, X } from "@awaken/ui/icons";
import { Button, CopyButton, InlineNotice } from "@awaken/ui/core";
import { Link } from "react-router";
import QuickstartProgress from "../agent/QuickstartProgress";
import { protocolHelpPath } from "../../lib/navigation/paths";
import { managedSdkExample } from "../../lib/sdk-examples";
import { useConfigCapabilities } from "../../lib/useConfigCapabilities";

export default function QuickstartIntegrateNotice({
  workspaceId,
  agentId,
  agentVersion,
  environmentId,
  onDismiss,
}: {
  workspaceId: string;
  agentId?: string;
  agentVersion?: number;
  environmentId?: string | null;
  onDismiss: () => void;
}) {
  useTranslationUpdates();
  const capabilities = useConfigCapabilities();
  // The same template the protocol directory shows, with this Session's own
  // execution coordinates filled in. Copy-time convenience only: the snippet is
  // never configuration authority.
  const snippet = managedSdkExample({ agentId, agentVersion, environmentId, workspaceId,
    noLogin: capabilities.data?.identity.mode === "no-login" });
  return (
    <InlineNotice
      tone="info"
      icon={<Info />}
      actions={
        <Button
          variant="ghost"
          aria-label={uiText("Dismiss Quickstart guidance")}
          onClick={onDismiss}
        >
          <X />
        </Button>
      }
    >
      <span style={{ flex: 1, minWidth: 0 }}>
        <QuickstartProgress current="integrate" />
        {uiText("This Session uses the Agent revision shown below. Review its recorded events, then connect the same Agent from your trusted backend with the Managed Agents SDK.")}{" "}
        <Link
          className="protocol-help-link"
          to={protocolHelpPath(workspaceId, "managed", { agentId, agentVersion, environmentId })}
        >
          {uiText("Open Managed Agents SDK setup")} <ArrowRight />
        </Link>
        <details>
          <summary style={{ cursor: "pointer", marginTop: 8 }}>
            {uiText("Export as code")}
          </summary>
          <div className="row" style={{ justifyContent: "flex-end", marginTop: 6 }}>
            <CopyButton
              value={snippet}
              label={uiText("copy")}
              copiedLabel={uiText("copied")}
            />
          </div>
          <pre className="quickstart-code">{snippet}</pre>
        </details>
      </span>
    </InlineNotice>
  );
}
