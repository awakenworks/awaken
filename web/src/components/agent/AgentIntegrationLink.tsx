// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: The integration link projects original publication history;
// @formal reason: it performs no publication, Session creation or credential write.
import { Link } from "react-router";
import { text as uiText } from "../../i18n";
import { useApp } from "../../lib/app-state";
import { agentVersionLifecycle, safeAgentVersion, useAgentVersions } from "../../lib/agent-versions";
import { protocolHelpPath } from "../../lib/navigation/paths";

export default function AgentIntegrationLink({id,isNew,environmentId}:{id:string;isNew:boolean;environmentId?:string}) {
  const {workspaceId}=useApp();
  const versions=useAgentVersions(id,!isNew);
  const head=versions.current.data;
  const version=!versions.history.isError&&head&&agentVersionLifecycle(head)==="published"&&safeAgentVersion(head.version)?head.version:undefined;
  return <Link className="ui-button" data-variant="ghost" to={protocolHelpPath(workspaceId,"ai-sdk",{
    agentId:isNew?undefined:id,agentVersion:version,environmentId,
  })} title={uiText(version?"Use this published version in your application; unsaved draft edits are not included.":"Read the integration guide now. Publish this Agent before connecting it to an application.")}>
    {version?uiText("Integrate v{value0}",{values:{value0:version}}):uiText("Integration guide")}
  </Link>;
}
