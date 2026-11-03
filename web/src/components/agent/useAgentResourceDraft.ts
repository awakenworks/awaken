// @formal surface requirement=resource.shared_state.logical_addressing
// @formal reason: Agent resource-binding edits keep acknowledged writes over older binding reads.
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef, useState, type SetStateAction } from "react";
import { text as uiText } from "../../i18n";
import { agentResourcesQuery, api } from "../../lib/api/client";
import type { AgentInputConfig, InputBinding, ResourceInputDefaultMounts } from "../../lib/api/types";
import { createDefaultResourceBinding } from "../../lib/resource-input-defaults";

export type AttachAgentResourceFile = (bindingId: string, expectedFileId: string,
  file: { id: string; filename: string }, defaults: ResourceInputDefaultMounts | undefined) => boolean;

/** The existing resource-binding edit state and API seam, kept together so an
 * acknowledged write cannot be replaced by its older read projection. Durable
 * bindings and their version remain owned by the config API. */
export function useAgentResourceDraft({ workspaceId, agentId, isNew, path, isCurrent, onEdit }: {
  workspaceId: string;
  agentId: string;
  isNew: boolean;
  path: string;
  isCurrent: () => boolean;
  onEdit: () => void;
}) {
  const client = useQueryClient();
  const query = useQuery({ ...agentResourcesQuery(workspaceId, isNew ? "new" : agentId), enabled: !isNew });
  const [inputs, setInputs] = useState<InputBinding[]>([]);
  const [base, setBase] = useState<{ path: string; config: AgentInputConfig }>();
  const [dirty, setDirty] = useState(false);
  const editSequence = useRef(0);
  const activePath = useRef(path);
  useEffect(() => {
    activePath.current = path;
    return () => { if (activePath.current === path) activePath.current = ""; };
  }, [path]);
  const snapshot = base?.path === path ? base.config : undefined;
  const revision = snapshot?.revision ?? 0;

  const reset = () => {
    editSequence.current += 1;
    setInputs([]); setBase(undefined); setDirty(false);
  };
  const change = (next: SetStateAction<InputBinding[]>): boolean => {
    if (!isCurrent() || activePath.current !== path) return false;
    editSequence.current += 1;
    setInputs(next); setDirty(true);
    onEdit();
    return true;
  };
  // A Files receipt changes one existing logical attachment, never the list
  // captured before network IO. Existing/user-authored mounts stay put; a new
  // untouched File uses the same capability-owned default factory for naming.
  const attachFile: AttachAgentResourceFile = (bindingId, expectedFileId, file, defaults) => change(current => current.map(binding => {
    if (binding.binding_id !== bindingId || binding.target.kind !== "file" || binding.target.id !== expectedFileId) return binding;
    const named = !expectedFileId && binding.mount_path === defaults?.file
      ? createDefaultResourceBinding(defaults, "file", bindingId, file.id, file.filename) : undefined;
    return { ...binding, target: { kind: "file", id: file.id }, mount_path: named?.mount_path ?? binding.mount_path };
  }));
  // The editor's original route effect calls reset before hydrate, preserving
  // its single scope owner. A cached next target can bypass the old target's
  // dirty fence; same-target older reads cannot rewind a confirmed revision.
  const hydrate = () => {
    const incoming = query.data;
    if (isNew || !incoming || incoming.agent_id !== agentId) return;
    if (isCurrent() && (dirty || incoming.revision < revision)) return;
    setInputs(incoming.inputs);
    setBase({ path, config: incoming });
    setDirty(false);
  };
  const save = async (): Promise<number> => {
    if (!isCurrent()) throw new Error(uiText("The authoring target changed. Return to the original Agent to continue."));
    if (!dirty && !(isNew && inputs.length > 0)) return revision;
    if (!agentId) throw new Error(uiText("Enter an Agent id before saving or publishing."));
    const savedEdit = editSequence.current;
    const saved = await api.put<AgentInputConfig>(`${path}/resources`, {
      agent_id: agentId, environment: snapshot?.environment, inputs, revision: revision + 1,
    });
    const queryKey = agentResourcesQuery(workspaceId, agentId).queryKey;
    await client.cancelQueries({ queryKey, exact: true });
    client.setQueryData(queryKey, saved);
    if (isCurrent() && activePath.current === path) {
      setBase({ path, config: saved });
      setDirty(editSequence.current !== savedEdit);
    }
    return saved.revision;
  };
  return { query, inputs, revision, dirty, change, attachFile, reset, hydrate, save, editSequence };
}
