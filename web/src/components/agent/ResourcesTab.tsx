// @formal surface requirement=resource.shared_state.logical_addressing
// @formal reason: The resource tab selects logical attachments and mutations; mount enforcement remains
// @formal reason: outside the browser.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { ArrowRight, Plus, TriangleAlert, X } from "@awaken/ui/icons";
import { Button, InlineNotice } from "@awaken/ui/core";
// Agent default inputs (ADR-0063): typed File/Memory/Repository identities composed
// with temporary Session attachments. Skills are configured under Build / Skills & MCP and
// outputs belong to the Environment, so neither appears in this input editor.

import { useQueries, useQuery, useQueryClient } from "@tanstack/react-query";
import { useRef, useState } from "react";
import CreateMemoryStoreModal from "../memory/CreateMemoryStoreModal";
import { EmptyState, SelectField, TextAreaField, TextField } from "../ui";
import { useToast } from "../ui/Toast";
import { api, memoryStoresQuery, ws } from "../../lib/api/client";
import type {
  InputBinding,
  InputResourceKind,
  ResourceInputDefaultMounts,
  ResourceAccess,
} from "../../lib/api/types";
import {
  createDefaultResourceBinding,
  switchResourceBindingKind,
} from "../../lib/resource-input-defaults";
import type { AttachAgentResourceFile } from "./useAgentResourceDraft";

// One editable row = a binding plus a client-only label (a file's filename, shown after
// upload since the binding stores only the opaque blob id).
type Row = InputBinding & { label?: string };

export default function ResourcesTab({
  inputs,
  defaultMounts,
  onChange,
  onFileUploaded,
}: {
  inputs: InputBinding[];
  defaultMounts?: ResourceInputDefaultMounts;
  onChange: (inputs: InputBinding[]) => void;
  onFileUploaded: AttachAgentResourceFile;
}) {
  useTranslationUpdates();
  const toast = useToast();
  const fileInput = useRef<HTMLInputElement>(null);
  const uploadingBinding = useRef<string | null>(null);
  const uploadChoices = useRef(new Map<string, symbol>());

  const stores = useQuery({
    ...memoryStoresQuery(),
  });
  const storeList = stores.data?.data ?? [];
  const rows = inputs as Row[];
  const qc = useQueryClient();
  const [creatingMemory, setCreatingMemory] = useState(false);
  const filesPath = ws("/v1/files");
  const fileMetadata = useQueries({ queries: rows.filter((row) => row.target.kind === "file" && row.target.id).map((row) => ({
    queryKey: ["file", filesPath, row.target.id],
    queryFn: () => api.get<{ id: string; filename: string }>(`${filesPath}/${encodeURIComponent(row.target.id)}`),
    retry: false, staleTime: 60_000,
  })) });
  const repositories = useQuery({
    queryKey: ["repositories", ws("/v1/awaken/repositories")],
    queryFn: () => api.getAll<{ id: string; name: string; state: string }>(ws("/v1/awaken/repositories")), retry: false,
  });
  const setRow = (i: number, patch: Partial<Row>) => {
    if (patch.target && rows[i]) uploadChoices.current.delete(rows[i].binding_id);
    onChange(rows.map((r, j) => (j === i ? { ...r, ...patch } : r)).map(({ label: _label, ...binding }) => binding));
  };
  const removeRow = (i: number) => {
    if (rows[i]) uploadChoices.current.delete(rows[i].binding_id);
    onChange(rows.filter((_, j) => j !== i));
  };
  const addRow = (kind: InputResourceKind, target = "") => {
    const candidate = createDefaultResourceBinding(
      defaultMounts,
      kind,
      `input-${crypto.randomUUID()}`,
      target,
    );
    if (candidate) onChange([...rows, candidate]);
  };

  // A file binding stores a blob id, so uploading is a two-step: pick a file → POST it to
  // the Files API → stamp the returned id (and its filename, for display) onto the row.
  const pickFile = (i: number) => {
    uploadingBinding.current = rows[i]?.binding_id ?? null;
    fileInput.current?.click();
  };
  const onFileChosen = async (e: React.ChangeEvent<HTMLInputElement>) => {
    const file = e.target.files?.[0];
    const bindingId = uploadingBinding.current;
    uploadingBinding.current = null;
    e.target.value = "";
    const original = rows.find(row => row.binding_id === bindingId);
    if (!file || !bindingId || original?.target.kind !== "file") return;
    const choice = Symbol("file choice");
    uploadChoices.current.set(bindingId, choice);
    try {
      const meta = await api.upload<{ id: string; filename?: string }>(filesPath, file);
      if (uploadChoices.current.get(bindingId) !== choice) return;
      const filename = meta.filename || file.name;
      if (!onFileUploaded(bindingId, original.target.id, { id: meta.id, filename }, defaultMounts)) return;
      qc.setQueryData(["file", filesPath, meta.id], { ...meta, filename });
      toast.ok(uiText("File uploaded."));
    } catch (err) {
      if (!fileInput.current?.isConnected || uploadChoices.current.get(bindingId) !== choice) return;
      toast.err(err instanceof Error ? err : "upload failed");
    }
  };

  return (
    <>
      <input ref={fileInput} type="file" style={{ display: "none" }} onChange={onFileChosen} />
      <div className="ui-field">
        <label>{uiText("Resources mounted for this agent")}</label>
        <span className="mut">
          {uiText("Bind memory stores, immutable files, and managed repositories as Agent defaults. Add Skills under Build / Skills & MCP; outputs are configured by the Environment.")}
        </span>
      </div>

      {!defaultMounts && (
        <InlineNotice tone="warning" icon={<TriangleAlert />}>
          <span>{uiText("Resource mount defaults are unavailable. Adding resources and changing kinds are disabled.")}</span>
        </InlineNotice>
      )}

      {rows.length === 0 && (
        <EmptyState
          title={uiText("No resources bound yet.")}
          hint={uiText("Add one below to mount it in every session this agent runs.")}
        />
      )}

      {rows.map((r, i) => (
        <div key={r.binding_id} className="stack" style={{ gap: 6, padding: "10px 0", borderBottom: "1px solid var(--line)" }}>
        <div className="row" style={{ alignItems: "flex-end", gap: 8 }}>
          <SelectField
            label={uiText("Kind")}
            value={r.target.kind}
            disabled={!defaultMounts}
            onChange={(e) => {
              const kind = e.target.value as InputResourceKind;
              const candidate = switchResourceBindingKind(r, defaultMounts, kind);
              if (candidate) {
                setRow(i, {
                  target: candidate.target,
                  mount_path: candidate.mount_path,
                  access: candidate.access,
                  label: undefined,
                });
              }
            }}
          >
            <option value="memory_store">{uiText("Memory store")}</option>
            <option value="file">{uiText("File")}</option>
            <option value="repository">{uiText("Repository")}</option>
          </SelectField>

          {r.target.kind === "memory_store" && (
            <SelectField label={uiText("Store")} value={r.target.id} onChange={(e) => setRow(i, { target: { kind: "memory_store", id: e.target.value } })}>
              <option value="">{uiText("Choose a memory store")}</option>
              {storeList.map((s) => (
                <option key={s.id} value={s.id}>
                  {s.name || s.id}
                </option>
              ))}
            </SelectField>
          )}
          {r.target.kind === "file" && (
            <div className="ui-field">
              <label>{uiText("File")}</label>
              <Button style={{ height: 26 }} onClick={() => pickFile(i)}>
                {fileMetadata.find((query) => query.data?.id === r.target.id)?.data?.filename || uiText("Upload…")}
              </Button>
            </div>
          )}
          {r.target.kind === "repository" && (
            <SelectField label={uiText("Code repository")} value={r.target.id} onChange={(e) => setRow(i, { target: { kind: "repository", id: e.target.value } })}>
              <option value="">{uiText("Choose a code repository")}</option>
              {repositories.data?.filter((repository) => repository.state === "active").map((repository) => <option key={repository.id} value={repository.id}>{repository.name}</option>)}
            </SelectField>
          )}

          <TextField label={uiText("Mount path")} mono placeholder="/mnt/…" value={r.mount_path} onChange={(e) => setRow(i, { mount_path: e.target.value })} />
          <SelectField label={uiText("Access")} value={r.access} onChange={(e) => setRow(i, { access: e.target.value as ResourceAccess })}>
            <option value="read_write">{uiText("Read and write")}</option>
            <option value="read_only">{uiText("Read only")}</option>
          </SelectField>
          <Button variant="ghost" aria-label={uiText("Remove resource {value0}", { values: { value0: i + 1 } })} style={{ height: 26 }} onClick={() => removeRow(i)}>
            <X />
          </Button>
        </div>
        <TextAreaField
          label={uiText("Instructions for this resource (optional)")}
          hint={uiText("Tell the Agent what this resource contains and how to use it. This text is injected with the mounted resource at session preparation.")}
          rows={2}
          value={r.instructions ?? ""}
          onChange={(event) => setRow(i, { instructions: event.target.value || undefined })}
        />
        </div>
      ))}

      <div className="row" style={{ gap: 8, flexWrap: "wrap" }}>
        <Button
          disabled={!defaultMounts || stores.isLoading}
          title={(storeList.length === 0 ? uiText("Create a Memory Store first") : undefined)}
          onClick={() => addRow("memory_store")}
        ><Plus /> {uiText("bind a store")}</Button>
        <Button disabled={!defaultMounts} onClick={() => addRow("file")}><Plus /> {uiText("attach a file")}</Button>
        <Button disabled={!defaultMounts} onClick={() => addRow("repository")}><Plus /> {uiText("connect a repo")}</Button>
        {!stores.isLoading && storeList.length === 0 && !stores.error && (
          <Button variant="ghost" onClick={() => setCreatingMemory(true)}>
            {uiText("Create a Memory Store")} <ArrowRight />
          </Button>
        )}
        <span className="mut">{uiText("Resource changes are part of this Agent draft and are used by Try immediately.")}</span>
      </div>
      {creatingMemory && <CreateMemoryStoreModal onClose={() => setCreatingMemory(false)} onCreated={(store) => addRow("memory_store", store.id)} />}
      {repositories.error instanceof Error && <ApiProblemNotice error={repositories.error} />}
      {stores.error instanceof Error && (
        <ApiProblemNotice error={stores.error} actions={<Button variant="ghost" onClick={() => void stores.refetch()}>{uiText("Try again")}</Button>} />
      )}
    </>
  );
}
