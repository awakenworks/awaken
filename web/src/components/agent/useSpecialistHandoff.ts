// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: A specialist-return navigation intent is consumed into the existing editor Draft.
import { useEffect, useRef, type Dispatch, type SetStateAction } from "react";
import { useLocation, useNavigate, useSearchParams } from "react-router";
import { text as uiText } from "../../i18n";
import type { AgentConfig, AgentConfigItem } from "../../lib/api/types";
import { agentTarget, delegateTargetView, rosterOf, withRoster } from "../../lib/agent-collaboration";
import { useApp } from "../../lib/app-state";
import { useToast } from "../ui/Toast";
import type { EditorLocation } from "./agent-editor-navigation";

/** Consume a specialist-return intent into the editor's existing Draft.
 * This hook owns no config, persistence, publication or authorization state. */
export function useSpecialistHandoff({
  workspaceId, agentId, parentId, targetId, saved, hasUnsavedChanges,
  setConfig, setDirty, setLocation,
}: {
  workspaceId: string;
  agentId: string;
  parentId: string;
  targetId: string;
  saved?: AgentConfigItem;
  hasUnsavedChanges: boolean;
  setConfig: Dispatch<SetStateAction<AgentConfig>>;
  setDirty: Dispatch<SetStateAction<boolean>>;
  setLocation: Dispatch<SetStateAction<EditorLocation>>;
}) {
  const app = useApp();
  const toast = useToast();
  const location = useLocation();
  const nav = useNavigate();
  const [searchParams] = useSearchParams();
  const handledTarget = useRef("");

  useEffect(() => {
    if (agentId !== "new" || !parentId) return;
    setConfig((current) => ({
      ...current,
      name: current.name || uiText("Specialist"),
      description: current.description || uiText("Specialist created for {value0}.", { values: { value0: parentId } }),
      multiagent: undefined,
      delegation_limits: undefined,
    }));
    setDirty(true);
    // Handoff initialization belongs to route identity, not locale/theme. A
    // presentation update must never reapply defaults over the human draft.
  }, [agentId, parentId, setConfig, setDirty, workspaceId]);

  useEffect(() => { handledTarget.current = ""; }, [workspaceId, agentId]);
  useEffect(() => {
    if (!targetId || !saved) return;
    const alreadyIncluded = rosterOf(saved).some((target) => target.id === targetId);
    if (alreadyIncluded || handledTarget.current === targetId) {
      handledTarget.current = targetId;
      // The URL is a one-shot handoff, not a permanent configuration. Keep the
      // dirty guard and human edits intact until the existing Save acknowledges.
      if (!hasUnsavedChanges) {
        const remaining = new URLSearchParams(searchParams);
        remaining.delete("attach");
        nav({ pathname: location.pathname, search: remaining.toString(), hash: location.hash }, {
          replace: true,
          preventScrollReset: true,
        });
      }
      return;
    }
    setConfig((current) => {
      const roster = current.multiagent?.agents ?? [];
      if (roster.some((target) => delegateTargetView(target, current.id).id === targetId)) return current;
      const self = roster.filter((target) => typeof target !== "string" && target.type === "self");
      const specialists = roster.filter((target) => typeof target === "string" || target.type !== "self");
      return { ...current, multiagent: withRoster([...specialists, agentTarget(targetId), ...self]) };
    });
    setDirty(true);
    setLocation({ section: "orchestration" });
    handledTarget.current = targetId;
    toast.info(uiText("Published specialist added to this Agent's draft. Review and publish the parent to activate it."));
  }, [app, targetId, saved, hasUnsavedChanges, location.hash, location.pathname, nav, searchParams, setConfig, setDirty, setLocation, toast]);
}
