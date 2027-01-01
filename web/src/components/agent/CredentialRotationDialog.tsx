// @formal surface requirement=credential.lifecycle.credential_lifecycle
// @formal reason: Credential rotation submits the existing Vault CAS command outside formal browser proof.
import { Button, InlineNotice } from "@awaken/ui/core";
import { useEffect, useRef, useState } from "react";
import { text as uiText } from "../../i18n";
import { api, ws } from "../../lib/api/client";
import type { CredentialSource } from "../../lib/api/types";
import { assertRequestWorkspace } from "../../lib/agent-session-preparation";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { Modal, SecretField, useConfirm } from "../ui";

/** A write-only view over the existing Vault CAS command. Reading a changed
 * revision cannot prove which writer changed it and never acknowledges a lost
 * rotation. No shadow credential, impact inventory or retry authority exists. */
export default function CredentialRotationDialog({ source, onClose, onSaved, onCommandLocked }: {
  source: CredentialSource;
  onClose: () => void;
  onSaved: () => void;
  onCommandLocked: (locked: boolean) => void;
}) {
  const scope = useRef(ws("/v1/"));
  const path = useRef(ws(`/v1/config/credentials/${encodeURIComponent(source.id)}`));
  const confirm = useConfirm();
  const [secret, setSecret] = useState("");
  const [expected, setExpected] = useState(source.version);
  const [pending, setPending] = useState(false);
  const [uncertain, setUncertain] = useState(false);
  const [conflict, setConflict] = useState(false);
  const [observed, setObserved] = useState<CredentialSource>();
  const [error, setError] = useState<Error>();
  const attempt = useRef<{ expected_version: number; secret: string } | undefined>(undefined);
  const locked = Boolean(secret) || pending || uncertain;
  useEffect(() => { onCommandLocked(locked); return () => onCommandLocked(false); }, [locked, onCommandLocked]);
  const close = () => {
    if (pending || uncertain) return false;
    if (!secret) { onClose(); return; }
    void confirm({ title: uiText("Discard credential update?"), body: uiText("The new key has not been confirmed as saved."), confirmLabel: uiText("Discard") }).then(yes => { if (yes) onClose(); });
    return false;
  };
  const save = async () => {
    if (pending || conflict || !secret) return;
    setPending(true); setError(undefined);
    attempt.current ??= { expected_version: expected, secret };
    try {
      assertRequestWorkspace(scope.current);
      const saved = await api.post<CredentialSource>(`${path.current}/rotate`, attempt.current);
      if (saved.id !== source.id || saved.workspace_id !== source.workspace_id || saved.version !== expected + 1) throw new Error(uiText("Credential update receipt could not be verified."));
      setSecret(""); attempt.current = undefined; setUncertain(false); onSaved(); onClose();
    } catch (cause) {
      const problem = cause instanceof Error ? cause : new Error(String(cause));
      const status = (problem as Error & { status?: number }).status;
      const known = status !== undefined && [400, 401, 403, 404, 409, 422].includes(status);
      setUncertain(!known); setConflict(status === 409); setObserved(undefined); setError(problem);
      if (known) attempt.current = undefined;
    } finally { setPending(false); }
  };
  const read = async () => {
    setPending(true); setError(undefined);
    try {
      assertRequestWorkspace(scope.current);
      const value = await api.get<CredentialSource>(path.current);
      if (value.id !== source.id || value.workspace_id !== source.workspace_id) throw new Error(uiText("Credential update receipt could not be verified."));
      setObserved(value);
    } catch (cause) { setError(cause instanceof Error ? cause : new Error(String(cause))); }
    finally { setPending(false); }
  };
  const prepare = async () => {
    if (!observed || observed.status !== "active" || pending) return;
    if (await confirm({ title: uiText("Prepare another credential update?"), body: uiText("A different revision may have been saved. Check the connection first; a new update will replace the currently observed revision."), confirmLabel: uiText("Use current revision") })) {
      setExpected(observed.version); setObserved(undefined); setSecret(""); attempt.current = undefined; setUncertain(false); setConflict(false); setError(undefined);
    }
  };
  return <Modal title={uiText("Update provider key")} onClose={close}>
    <div className="ui-stack">
      <code>{source.id}</code>
      <p>{uiText("Updates this Workspace credential at revision {value0}. Future materialization uses the credential lifecycle; existing Sessions may retain their frozen revision.", { values: { value0: expected } })}</p>
      <fieldset key={expected} disabled={pending || uncertain || conflict} style={{ border: 0, padding: 0, margin: 0 }}><SecretField label={uiText("New API key (write-only)")} hasStored={false} onChange={intent => setSecret(intent.value ?? "")} /></fieldset>
      {error ? <ApiProblemNotice error={error} /> : null}
      {uncertain || conflict ? <>
        <InlineNotice tone="warning">{uiText("Read the current revision before continuing. A changed revision does not identify which request saved it.")}</InlineNotice>
        <Button disabled={pending} onClick={() => void read()}>{uiText("Read current revision")}</Button>
        {observed ? <>
          <p>{uiText("Current revision: {value0}", { values: { value0: observed.version } })} · {observed.status}</p>
          {uncertain && observed.version === expected && observed.status === "active"
            ? <Button disabled={pending} onClick={() => void save()}>{uiText("Retry the same request")}</Button>
            : <Button disabled={pending || observed.status !== "active"} onClick={() => void prepare()}>{uiText("Use current revision")}</Button>}
        </> : null}
      </> : <Button variant="primary" disabled={!secret || pending} onClick={() => void save()}>{pending ? uiText("Saving…") : uiText("Save new key")}</Button>}
    </div>
  </Modal>;
}
