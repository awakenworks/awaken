// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: The integration trigger projects original publication history into an in-place code drawer;
// @formal reason: it performs no publication, Session creation or credential write.
import { useState } from "react";
import { Code2 } from "@awaken/ui/icons";
import { Button } from "@awaken/ui/core";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { agentVersionLifecycle, safeAgentVersion, useAgentVersions } from "../../lib/agent-versions";
import type { AgentConfig, InputBinding } from "../../lib/api/types";
import AgentQuickIntegrateDrawer from "./AgentQuickIntegrateDrawer";

export default function AgentIntegrationLink({
  id,
  name,
  isNew,
  dirty,
  environmentId,
  config,
  resources,
  samplePrompt,
  onPublish,
}: {
  id: string;
  name?: string | null;
  isNew: boolean;
  dirty?: boolean;
  environmentId?: string;
  config?: Partial<AgentConfig> | null;
  resources?: readonly InputBinding[];
  samplePrompt?: string;
  onPublish?: () => void;
}) {
  useTranslationUpdates();
  const [open, setOpen] = useState(false);
  const versions = useAgentVersions(id, !isNew);
  const head = versions.current.data;
  const version = !versions.history.isError && head && agentVersionLifecycle(head) === "published" && safeAgentVersion(head.version)
    ? head.version
    : undefined;

  return (
    <>
      <Button
        variant="ghost"
        type="button"
        onClick={() => setOpen(true)}
        title={uiText(
          version
            ? "Use this published version in your application; unsaved draft edits are not included."
            : "Read the integration guide now. Publish this Agent before connecting it to an application.",
        )}
      >
        <Code2 size={14} />{" "}
        {version ? uiText("Integrate v{value0}", { values: { value0: version } }) : uiText("Integration guide")}
      </Button>
      {open ? (
        <AgentQuickIntegrateDrawer
          open={open}
          onClose={() => setOpen(false)}
          agentId={id}
          agentName={name}
          publishedVersion={version}
          dirty={dirty}
          environmentId={environmentId}
          config={config}
          resources={resources}
          samplePrompt={samplePrompt}
          onPublish={onPublish}
        />
      ) : null}
    </>
  );
}
