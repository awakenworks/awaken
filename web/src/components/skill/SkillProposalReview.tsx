// @formal surface requirement=resource.skills.version_pinning
// @formal reason: A projection of a committed conversation candidate; only the existing Skill API publishes immutable versions.
import { Button, Card, InlineNotice, SelectField } from "@awaken/ui/core";
import { useState } from "react";
import { Link } from "react-router";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { ws } from "../../lib/api/client";
import type { Skill } from "../../lib/api/types";
import { assistantSkillProposal } from "../../lib/assistant-events";
import { agentEditorPath } from "../../lib/navigation/paths";
import { useSessionLog } from "../../lib/useSessionLog";
import ApiProblemNotice from "../app/ApiProblemNotice";
import SkillBundleEditor, { type SavedSkillVersion } from "./SkillBundleEditor";

export default function SkillProposalReview({ workspace, path, sessionId, callId, catalog, onClose, onSaved }: {
  workspace: string; path: string; sessionId: string; callId: string; catalog: Skill[];
  onClose: () => void; onSaved: () => void;
}) {
  useTranslationUpdates();
  // Share the original Assistant's committed history owner/cache. This read
  // neither subscribes another live stream nor starts a conversation or Run.
  const history = useSessionLog(ws(`/v1/sessions/${encodeURIComponent(sessionId)}`), ["assistant-events", sessionId], { live: false, subscribe: false });
  const tool = history.log.find(event => event.id === callId);
  const proposal = tool ? assistantSkillProposal(tool, history.results.get(tool.id)) : undefined;
  const [target, setTarget] = useState("");
  const [saved, setSaved] = useState<SavedSkillVersion>();
  const [commandLocked, setCommandLocked] = useState(false);
  const selected = catalog.find(skill => skill.id === target);
  const error = history.loadError || history.projectionError;
  if (error) return <ApiProblemNotice error={error} actions={<><Button onClick={history.refetch}>{uiText("Retry")}</Button><Button onClick={onClose}>{uiText("Back to Skills")}</Button></>} />;
  if (!proposal) return <Card className="ui-stack"><p>{uiText("This Skill candidate is not available in committed Session history.")}</p><Button onClick={history.refetch}>{uiText("Refresh history")}</Button><Button onClick={onClose}>{uiText("Back to Skills")}</Button></Card>;
  if (saved) return <Card className="ui-stack">
    <InlineNotice tone="info">{uiText("Skill version saved. This is not a test result.")}</InlineNotice>
    <code>{saved.skillId} · v{saved.version}</code>
    <Link className="ui-button" to={agentEditorPath(workspace, "new", "instructions", { skill: saved.skillId, skill_version: saved.version, view: "test" })}>{uiText("Try this version with an Agent")}</Link>
    <p className="hint">{uiText("Configure the Agent and test Environment, then submit a sample. New Sessions use the saved Skill version; existing Sessions keep their original bindings.")}</p>
    <Button onClick={onClose}>{uiText("Back to Skills")}</Button>
  </Card>;
  return <div className="ui-stack">
    <InlineNotice tone="info">{uiText("Continue describing changes in the same conversation. Review a new candidate explicitly; your file edits are never overwritten by a background reply.")}</InlineNotice>
    <SelectField label={uiText("Save target")} value={target} disabled={commandLocked} onChange={event => setTarget(event.target.value)}>
      <option value="">{uiText("New Skill")}</option>
      {catalog.map(skill => <option value={skill.id} key={skill.id}>{skill.display_title || skill.display_name || skill.name || skill.id} · {skill.id}</option>)}
    </SelectField>
    <SkillBundleEditor key={callId} path={path} skill={selected} proposal={proposal} inline onClose={onClose} onCommandLocked={setCommandLocked} onPublished={receipt => { setSaved(receipt); onSaved(); }} />
  </div>;
}
