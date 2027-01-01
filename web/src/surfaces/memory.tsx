// @formal surface requirement=resource.memory.memory_consistency
// @formal reason: MemoryStore CRUD and routing are browser adapters over the consistency boundary.
import { text as uiText, useTranslationUpdates } from "../i18n";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import { Plus } from "@awaken/ui/icons";
import { Button, Card, SegmentedControl as Segmented } from "@awaken/ui/core";
// Workspace · Memory stores: persistent memory that survives
// across sessions (Managed Agents `/v1/memory_stores`). A session mounts one
// via a `resources[]` entry.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { useSearchParams } from "react-router";
import { api, memoryStoresQuery, ws } from "../lib/api/client";
import { Pill, SkeletonRows, TechnicalId, useConfirm, useToast } from "../components/ui";
import MemoryStoreDrawer from "../components/memory/MemoryStoreDrawer";
import DreamList from "../components/memory/DreamList";
import CreateMemoryStoreModal from "../components/memory/CreateMemoryStoreModal";
import { entityDisplayName, identifierLabel } from "../lib/presentation";
import { PageNextStep } from "../components/app/PageIntentHeader";

export default function MemorySurface() {
  return <MemoryWorkspace key={memoryStoresQuery().queryKey[1]} />;
}

function MemoryWorkspace() {
  useTranslationUpdates();
  const qc = useQueryClient();
  const confirm = useConfirm();
  const toast = useToast();
  const [creating, setCreating] = useState(false);
  const [searchParams, setSearchParams] = useSearchParams();
  const surface = searchParams.get("view") === "dreams" ? "dreams" : "stores";
  const stores = useQuery({
    ...memoryStoresQuery(),
    refetchInterval: 30_000,
  });
  const archive = useMutation({
    mutationFn: (id: string) => api.post(ws(`/v1/memory_stores/${id}/archive`)),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: ["memory-stores"] });
      toast.ok(uiText("Memory store archived."));
    },
    onError: (cause) => toast.err(cause instanceof Error ? cause : String(cause)),
  });
  const remove = useMutation({
    mutationFn: (id: string) => api.del(ws(`/v1/memory_stores/${id}`)),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: ["memory-stores"] });
      toast.ok(uiText("Memory store scheduled for deletion."));
    },
    onError: (cause) => toast.err(cause instanceof Error ? cause : String(cause)),
  });
  const rows = stores.data?.data ?? [];
  const requestedStore = searchParams.get("store") ?? "";
  const selected = rows.find((store) => store.id === requestedStore);
  const selectStore = (storeId: string | null) => setSearchParams(current => {
    const next = new URLSearchParams(current);
    if (storeId) next.set("store", storeId); else next.delete("store");
    next.delete("store_tab");
    return next;
  });

  return (
    <>
      <div className="row" style={{ justifyContent: "space-between" }}>
        <span className="row">
          <Segmented value={surface} onChange={(value) => setSearchParams(current => {
            const next = new URLSearchParams(current);
            if (value === "dreams") next.set("view", value); else next.delete("view");
            return next;
          })} options={[
            { value: "stores", label: uiText("Stores") },
            { value: "dreams", get label() { return uiText("Dreams"); } },
          ]} />
          <span className="mut">
          {(surface === "stores" ? uiText("Editable content shared across selected Agent Sessions.") : uiText("Review the source, evidence, status, and output of each consolidation run."))}
          </span>
        </span>
        {surface === "stores" && <Button variant="primary" onClick={() => setCreating(true)}>
          <Plus /> {uiText("New memory store")}
        </Button>}
      </div>
      {(surface === "dreams" ? <DreamList /> : (stores.error instanceof Error ? (
        <Card>
          <ApiProblemNotice
            intent="read"
            error={stores.error}
            title={uiText("Memory stores could not be loaded")}
            actions={<Button onClick={() => void stores.refetch()}>{uiText("Try again")}</Button>}
          />
        </Card>
      ) : <Card className="responsive-table-card" style={{ padding: 0 }}>
        <table className="ui-data-grid__table">
          <thead>
            <tr>
              <th>{uiText("Memory store")}</th>
              <th>{uiText("Description")}</th>
              <th />
            </tr>
          </thead>
          {(stores.isLoading ? <SkeletonRows rows={4} cols={3} /> : <tbody>
            {rows.map((s) => (
              <tr key={s.id}>
                <td data-label={uiText("Memory store")}><strong>{entityDisplayName(s.name, identifierLabel(s.id))}</strong><TechnicalId value={s.id} /></td>
                <td data-label={uiText("Description")} className="mut">{s.description ?? "—"}</td>
                <td className="responsive-table-actions" style={{ textAlign: "end" }}>
                  <div className="row" style={{ justifyContent: "flex-end" }}>
                    <Button variant="ghost" style={{ height: 22 }} onClick={() => selectStore(s.id)}>
                      {uiText("Open")}
                    </Button>
                    {(s.archived_at ? (
                      <Pill tone="neutral">{uiText("archived")}</Pill>
                    ) : (
                      <Button
                        variant="ghost"
                        style={{ height: 22 }}
                        disabled={archive.isPending}
                        onClick={async () => {
                          const approved = await confirm({
                            title: uiText("Archive this memory store?"),
                            body: uiText("New sessions will no longer be able to bind it. Existing governed sessions fail closed if they try to use it again."),
                            confirmLabel: uiText("Archive"),
                          });
                          if (approved) archive.mutate(s.id);
                        }}
                      >
                        {uiText("Archive")}
                      </Button>
                    ))}
                    <Button
                      variant="danger"
                      style={{ height: 22 }}
                      disabled={remove.isPending}
                      onClick={async () => {
                        const approved = await confirm({
                          title: uiText("Delete this memory store?"),
                          body: uiText("The store becomes unavailable immediately and its data is purged according to the retention policy. This cannot be undone."),
                          confirmLabel: uiText("Delete"),
                          danger: true,
                        });
                        if (approved) remove.mutate(s.id);
                      }}
                    >
                      {uiText("Delete")}
                    </Button>
                  </div>
                </td>
              </tr>
            ))}
            {!stores.isLoading && rows.length === 0 && (
              <tr>
                <td colSpan={3} className="mut">
                  {uiText("No Memory Stores yet. Create one for knowledge that must remain editable across Sessions.")}
                  <PageNextStep />
                </td>
              </tr>
            )}
          </tbody>)}
        </table>
      </Card>))}
      {requestedStore && stores.isSuccess && !selected && <Card>
        <p role="status">{uiText("This Memory Store is not available in the current Workspace.")}</p>
        <Button onClick={() => selectStore(null)}>{uiText("Back to Memory")}</Button>
        <Button onClick={() => void stores.refetch()}>{uiText("Try again")}</Button>
      </Card>}
      {creating && <CreateMemoryStoreModal onClose={() => setCreating(false)} />}
      {selected && <MemoryStoreDrawer key={selected.id} store={selected} onClose={() => selectStore(null)} />}
    </>
  );
}
