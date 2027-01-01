// @formal surface requirement=resource.files.resource_lifecycle
// @formal reason: Session resource attachment selects and submits resource inputs for a Session.
import { useRef, useState } from "react";
import { useQueries, useQuery } from "@tanstack/react-query";
import { Button } from "@awaken/ui/core";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { api, fileMetadataQuery, IdempotencyScope, memoryStoresQuery } from "../../lib/api/client";
import { addSessionResource, InputChangeUnapplied, resourceInput, resourceManifestPath, sessionInputName, type SessionResourceObservation } from "../../lib/session-resources";
import { Modal, SecretField, SelectField, TextField } from "../ui";
import type { InputReference } from "../../lib/conversation-inputs";
import ApiProblemNotice from "../app/ApiProblemNotice";
import CreateMemoryStoreModal from "../memory/CreateMemoryStoreModal";

export default function AddSessionResource({ base, kind: initialKind = "memory_store", observation, onClose, onAdded, onSelected }: {
  base: string; kind?: "memory_store" | "github_repository"; observation: SessionResourceObservation; onClose: () => void; onAdded: (observation: SessionResourceObservation) => void; onSelected: (reference: InputReference) => void;
}) {
  useTranslationUpdates();
  const [reviewed, setReviewed] = useState(observation);
  const [kind, setKind] = useState<"memory_store" | "github_repository">(initialKind);
  const [memory, setMemory] = useState("");
  const [creatingMemory, setCreatingMemory] = useState(false);
  const [access, setAccess] = useState<"read_only" | "read_write">("read_only");
  const [url, setUrl] = useState("");
  const [branch, setBranch] = useState("");
  const [token, setToken] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<Error>();
  const [reviewCurrent, setReviewCurrent] = useState(false);
  const identity = useRef(new IdempotencyScope("session-resource"));
  const stores = useQuery({
    ...memoryStoresQuery(),
    enabled: kind === "memory_store" || reviewed.resources.some(resource => resource.type === "memory_store"), retry: false,
  });
  const filesPath = base.replace(/\/sessions\/[^/]+$/, "/files");
  const files = useQueries({ queries: reviewed.resources.flatMap(resource => resource.type === "file" ? [{ ...fileMetadataQuery(filesPath, resource.file_id), retry: false }] : []) });
  const refreshInputs = async () => {
    setBusy(true);
    try {
      const current = await api.get<SessionResourceObservation>(resourceManifestPath(base));
      setReviewed(current); onAdded(current); identity.current.complete(); setReviewCurrent(true); setError(undefined);
    } catch (cause) { setError(cause instanceof Error ? cause : new Error(String(cause))); }
    finally { setBusy(false); }
  };
  const add = async () => {
    setBusy(true); setError(undefined);
    try {
      const resource = kind === "memory_store"
        ? { type: kind, memory_store_id: memory, access } as const
        : { type: kind, url: url.trim(), ...(branch.trim() ? { checkout: { type: "branch" as const, name: branch.trim() } } : {}), ...(token ? { authorization_token: token } : {}) };
      const next = await addSessionResource(base, reviewed, resource, identity.current);
      const selected = next.resources.find(selected => resource.type === "memory_store" ? selected.type === "memory_store" && selected.memory_store_id === resource.memory_store_id : selected.type === "github_repository" && selected.url === resource.url);
      if (!selected) throw new Error("The selected input is not associated.");
      const detail = next.inputs.find(input => input.mount_path === selected.mount_path);
      onSelected({ kind: selected.type, id: selected.type === "memory_store" ? selected.memory_store_id : selected.type === "file" ? selected.file_id : detail?.target_id || selected.id,
        name: sessionInputName(selected, files.flatMap(file => file.data ? [file.data] : []), stores.data?.data ?? []),
        ...(detail?.access ? { access: detail.access } : {}), ...(detail?.configuration_version ? { configuration_version: detail.configuration_version } : {}), ...(selected.mount_path ? { mount_path: selected.mount_path } : {}) });
      setToken(""); onAdded(next); onClose();
    } catch (cause) {
      if (cause instanceof InputChangeUnapplied
        && JSON.stringify(reviewed.resources.map(resourceInput)) === JSON.stringify(cause.observation.resources.map(resourceInput))) {
        // Known rollback with the same selected inputs: refresh only the fence.
        // The operator's next Add is an explicit new attempt, never an auto retry.
        setReviewed(cause.observation);
        onAdded(cause.observation);
      }
      setError(cause instanceof Error ? cause : new Error(String(cause)));
    }
    finally { setBusy(false); }
  };
  const disabled = busy || !reviewed.mutations.replace_manifest || (kind === "memory_store" ? !memory : !url.trim());
  return <Modal title={uiText("Add to this conversation")} onClose={() => busy ? false : onClose()} footer={<>
    <Button disabled={busy} onClick={onClose}>{uiText("Cancel")}</Button>
    <Button variant="primary" disabled={disabled} onClick={() => void add()}>{busy ? uiText("Preparing inputs…") : uiText("Add to conversation")}</Button>
  </>}>
    <p>{uiText("These inputs belong to this conversation. The Agent's defaults stay unchanged.")}</p>
    <SelectField label={uiText("Resource type")} value={kind} disabled={busy} onChange={(event) => { setKind(event.target.value as typeof kind); setError(undefined); }}>
      <option value="memory_store" disabled={!reviewed.mutations.replace_manifest}>{uiText("Memory store")}</option>
      <option value="github_repository" disabled={!reviewed.mutations.replace_manifest}>{uiText("Code repository")}</option>
    </SelectField>
    {kind === "memory_store" && <>
      <SelectField label={uiText("Memory store")} value={memory} disabled={busy} onChange={(event) => setMemory(event.target.value)}>
        <option value="">{uiText("Choose a memory store")}</option>
        {stores.data?.data.filter((store) => !store.archived_at).map((store) => <option key={store.id} value={store.id}>{store.name || store.id}</option>)}
      </SelectField>
      <SelectField label={uiText("Access")} value={access} disabled={busy} onChange={(event) => setAccess(event.target.value as typeof access)}>
        <option value="read_only">{uiText("Read only")}</option><option value="read_write">{uiText("Read and write")}</option>
      </SelectField>
      <Button disabled={busy} onClick={() => setCreatingMemory(true)}>{uiText("New memory store")}</Button>
      {stores.error instanceof Error && <ApiProblemNotice error={stores.error} />}
      {creatingMemory && <CreateMemoryStoreModal onClose={() => setCreatingMemory(false)} onCreated={(store) => setMemory(store.id)} />}
    </>}
    {kind === "github_repository" && <>
      <TextField label={uiText("Repository URL")} value={url} disabled={busy} onChange={(event) => setUrl(event.target.value)} placeholder="https://github.com/owner/repository.git" />
      <TextField label={uiText("Branch (optional)")} value={branch} disabled={busy} onChange={(event) => setBranch(event.target.value)} />
      <SecretField label={uiText("Repository access token (optional, write-only)")} hasStored={false} onChange={(intent) => setToken(intent.value ?? "")} />
      <p className="hint">{uiText("Private repository access is sealed by the existing credential service. Repository preparation must finish before use.")}</p>
    </>}
    {(reviewCurrent || (error as { status?: number } | undefined)?.status === 409) && <>
      <p>{uiText("Review the current inputs before adding your selection again. Your form is kept.")}</p>
      <Button disabled={busy} onClick={() => void refreshInputs()}>{uiText("Review current inputs")}</Button>
      {reviewCurrent && <ul>{reviewed.resources.map((resource, index) => <li key={index}>{sessionInputName(resource, files.flatMap(file => file.data ? [file.data] : []), stores.data?.data ?? [])}</li>)}</ul>}
    </>}
    {error && <ApiProblemNotice error={error} />}
  </Modal>;
}
