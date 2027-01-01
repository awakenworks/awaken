// @formal surface requirement=resource.memory.memory_consistency
// @formal reason: The drawer issues MemoryStore queries and mutations; database consistency is not a UI
// @formal reason: claim.
import { text as uiText, useTranslationUpdates, RichText as UiText } from "../../i18n";
import { ChevronDown, Plus } from "@awaken/ui/icons";
import { Button, Card, SegmentedControl as Segmented } from "@awaken/ui/core";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useMemo, useState } from "react";
import { useSearchParams } from "react-router";
import type {
  MemoryEntry,
  MemoryStore,
  MemoryVersion,
  Page,
} from "../../lib/api/types";
import { api, memoryEntriesQuery, ws } from "../../lib/api/client";
import { useApp } from "../../lib/app-state";
import { formatDateTime } from "../../lib/format";
import { Drawer, Modal, Pill, SkeletonRows, TextAreaField, TextField, useConfirm, useToast } from "../ui";
import DreamList from "./DreamList";
import DreamPolicyPanel from "./DreamPolicyPanel";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { useUnsavedGuard } from "../../lib/useUnsavedGuard";

type Tab = "content" | "history" | "dreams" | "automation";

interface MemoryTreeRow {
  key: string;
  path: string;
  depth: number;
  directory: boolean;
  memory?: MemoryEntry;
}

const MEMORY_PATH_COLLATOR = new Intl.Collator();

export function memoryTreeRows(memories: readonly MemoryEntry[]): MemoryTreeRow[] {
  const directories = new Map<string, string[]>();
  const keyed: Array<{ row: MemoryTreeRow; segments: string[] }> = [];
  for (const memory of memories) {
    const cleanPath = memory.path.replace(/^\/+/, "");
    const parts = cleanPath.split("/").filter(Boolean);
    let prefix = "";
    for (let index = 0; index < parts.length - 1; index += 1) {
      prefix = index === 0 ? parts[index]! : `${prefix}/${parts[index]!}`;
      if (!directories.has(prefix)) directories.set(prefix, parts.slice(0, index + 1));
    }
    keyed.push({
      row: {
        key: memory.id,
        path: cleanPath,
        depth: Math.max(0, parts.length - 1),
        directory: false,
        memory,
      },
      segments: cleanPath.split("/"),
    });
  }
  for (const [path, segments] of directories) {
    keyed.push({
      row: {
        key: `dir:${path}`,
        path,
        depth: segments.length - 1,
        directory: true,
      },
      segments,
    });
  }
  keyed.sort((left, right) => {
    const leftPath = left.segments;
    const rightPath = right.segments;
    const shared = Math.min(leftPath.length, rightPath.length);
    for (let index = 0; index < shared; index += 1) {
      const comparison = MEMORY_PATH_COLLATOR.compare(leftPath[index]!, rightPath[index]!);
      if (comparison !== 0) return comparison;
    }
    return leftPath.length - rightPath.length;
  });
  return keyed.map((entry) => entry.row);
}

function MemoryEditor({
  base,
  memory,
  onClose,
  onSaved,
}: {
  base: string;
  memory?: MemoryEntry;
  onClose: () => void;
  onSaved: () => void;
}) {
  useTranslationUpdates();
  const [path, setPath] = useState(memory?.path.replace(/^\/+/, "") ?? "notes/new.md");
  const [content, setContent] = useState(memory?.content ?? "");
  const confirm = useConfirm();
  const dirty = path !== (memory?.path.replace(/^\/+/, "") ?? "notes/new.md") || content !== (memory?.content ?? "");
  useUnsavedGuard(dirty, uiText("You have unsaved changes. Leave anyway?"));
  const save = useMutation({
    mutationFn: () => {
      const durablePath = `/${path.trim().replace(/^\/+/, "")}`;
      return memory
        ? api.post<MemoryEntry>(`${base}/memories/${encodeURIComponent(memory.id)}`, {
          path: durablePath,
          content,
          precondition: { content_sha256: memory.content_sha256 },
        })
        : api.post<MemoryEntry>(`${base}/memories`, { path: durablePath, content });
    },
    onSuccess: onSaved,
  });
  const close = async () => {
    if (save.isPending) return;
    if (!dirty || await confirm({ title: uiText("Discard unsaved memory changes?"), confirmLabel: uiText("Discard") })) onClose();
  };
  return (
    <Modal
      title={(memory ? uiText("Edit memory") : uiText("New memory"))}
      onClose={() => void close()}
      width="min(760px, 94vw)"
      footer={<><Button disabled={save.isPending} onClick={() => void close()}>{uiText("Cancel")}</Button><Button variant="primary" disabled={!path.trim() || save.isPending} onClick={() => save.mutate()}>{uiText("Save")}</Button></>}
    >
      <fieldset disabled={save.isPending} style={{ border: 0, padding: 0, margin: 0 }}>
      <TextField label={uiText("Path")} mono value={path} onChange={(event) => setPath(event.target.value)} placeholder={uiText("customers/acme/preferences.md")} />
      <span className="mut">{uiText("Slash-separated paths are rendered as virtual folders. Awaken adds the required leading slash when saving.")}</span>
      <TextAreaField label={uiText("Content")} mono rows={16} value={content} onChange={(event) => setContent(event.target.value)} />
      </fieldset>
      {save.error instanceof Error && <ApiProblemNotice error={save.error} />}
    </Modal>
  );
}

export default function MemoryStoreDrawer({ store, onClose }: { store: MemoryStore; onClose: () => void }) {
  useTranslationUpdates();
  const app = useApp();
  const toast = useToast();
  const confirm = useConfirm();
  const qc = useQueryClient();
  const [searchParams, setSearchParams] = useSearchParams();
  const requestedTab = searchParams.get("store_tab");
  const tab: Tab = requestedTab === "history" || requestedTab === "dreams" || requestedTab === "automation" ? requestedTab : "content";
  const [editing, setEditing] = useState<MemoryEntry | "new" | null>(null);
  const base = ws(`/v1/memory_stores/${encodeURIComponent(store.id)}`);
  const entries = memoryEntriesQuery(store.id);
  const memories = useQuery({
    ...entries,
    enabled: tab === "content",
  });
  const versions = useQuery({
    queryKey: ["memory-store-versions", base],
    queryFn: () => api.get<Page<MemoryVersion>>(`${base}/memory_versions`),
    enabled: tab === "history",
  });

  const redact = useMutation({
    mutationFn: (versionId: string) => api.post(`${base}/memory_versions/${encodeURIComponent(versionId)}/redact`),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: ["memory-store-versions", base] });
      toast.ok(uiText("Version content redacted."));
    },
    onError: (cause) => toast.err(cause instanceof Error ? cause : String(cause)),
  });
  const remove = useMutation({
    mutationFn: (memoryId: string) => api.del(`${base}/memories/${encodeURIComponent(memoryId)}`),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: entries.queryKey });
      void qc.invalidateQueries({ queryKey: ["memory-store-versions", base] });
      toast.ok(uiText("Memory deleted."));
    },
    onError: (cause) => toast.err(cause instanceof Error ? cause : String(cause)),
  });
  const refreshContent = () => {
    setEditing(null);
    void qc.invalidateQueries({ queryKey: entries.queryKey });
    void qc.invalidateQueries({ queryKey: ["memory-store-versions", base] });
  };

  const memoryRows = useMemo(() => memoryTreeRows(memories.data?.data ?? []), [memories.data?.data]);
  return (
    <Drawer title={uiText("{value0} · {value1}", { values: { value0: store.name || store.id, value1: uiText("Memory Store") } })} onClose={onClose}>
      <div className="stack">
        <div className="row" style={{ justifyContent: "space-between", alignItems: "flex-start" }}>
          <div>
            <div className="mono">{store.id}</div>
            <div className="mut">{store.description || uiText("No description")}</div>
          </div>
          {(store.archived_at ? <Pill tone="neutral">{uiText("Archived")}</Pill> : <Pill tone="ok">{uiText("Active")}</Pill>)}
        </div>

        <Segmented
          value={tab}
          onChange={(value) => setSearchParams(current => {
            const next = new URLSearchParams(current);
            if (value === "content") next.delete("store_tab"); else next.set("store_tab", value);
            return next;
          })}
          options={[
            { value: "content", label: uiText("Content") },
            { value: "history", label: uiText("History") },
            { value: "dreams", get label() { return uiText("Dreams"); } },
            { value: "automation", label: uiText("Automation") },
          ]}
        />

        {tab === "content" && memories.error instanceof Error && (
          <ApiProblemNotice error={memories.error} actions={<Button onClick={() => void memories.refetch()}>{uiText("Try again")}</Button>} />
        )}
        {tab === "content" && !memories.error && (
          <Card style={{ padding: 0, overflow: "hidden" }}>
            <div className="row" style={{ justifyContent: "space-between", padding: "10px 12px", borderBottom: "1px solid var(--line)" }}>
              <span className="mut">{uiText("ID is stable and machine-owned; name is the human label. Memory paths form virtual folders.")}</span>
              <Button variant="primary" onClick={() => setEditing("new")}><Plus /> {uiText("New memory")}</Button>
            </div>
            <table className="ui-data-grid__table">
              <thead><tr><th>{uiText("Path")}</th><th>{uiText("Content")}</th><th>{uiText("Size")}</th><th>{uiText("Updated")}</th><th /></tr></thead>
              {(memories.isLoading ? <SkeletonRows rows={4} cols={5} /> : (
                <tbody>
                  {memoryRows.map((row) => row.directory ? (
                    <tr key={row.key}>
                      <td colSpan={5} className="mono mut" style={{ paddingInlineStart: 12 + row.depth * 18 }}><ChevronDown /> {row.path.split("/").at(-1)}/</td>
                    </tr>
                  ) : row.memory && (
                    <tr key={row.key}>
                      <td className="mono" style={{ paddingInlineStart: 12 + row.depth * 18 }}>└ {row.path.split("/").at(-1)}</td>
                      <td style={{ minWidth: 220, maxWidth: 360 }}>
                        <details>
                          <summary style={{ cursor: "pointer" }}>{uiText("View content")}</summary>
                          <pre className="mono" tabIndex={0} aria-label={row.path} style={{ whiteSpace: "pre-wrap", overflowWrap: "anywhere", maxHeight: 260, overflowY: "auto", overflowX: "hidden" }}>{row.memory.content || uiText("Empty")}</pre>
                        </details>
                      </td>
                      <td><UiText message="{value0} B" values={{ value0: row.memory.content_size_bytes }} /></td>
                      <td className="mut">{formatDateTime(row.memory.updated_at, app.locale)}</td>
                      <td><span className="row" style={{ justifyContent: "flex-end" }}><Button onClick={() => setEditing(row.memory!)}>{uiText("Edit")}</Button><Button variant="danger" disabled={remove.isPending} onClick={async () => {
                        const approved = await confirm({ title: uiText("Delete this memory?"), body: uiText("The current head is deleted and a deletion version is recorded."), confirmLabel: uiText("Delete"), danger: true });
                        if (approved) remove.mutate(row.memory!.id);
                      }}>{uiText("Delete")}</Button></span></td>
                    </tr>
                  ))}
                  {(memories.data?.data.length ?? 0) === 0 && (
                    <tr><td colSpan={5} className="mut">{uiText("This store has no memory entries yet.")}</td></tr>
                  )}
                </tbody>
              ))}
            </table>
          </Card>
        )}

        {tab === "history" && versions.error instanceof Error && (
          <ApiProblemNotice error={versions.error} actions={<Button onClick={() => void versions.refetch()}>{uiText("Try again")}</Button>} />
        )}
        {tab === "history" && !versions.error && (
          <Card style={{ padding: 0, overflow: "auto" }}>
            <table className="ui-data-grid__table">
              <thead><tr><th>{uiText("Version")}</th><th>{uiText("Path")}</th><th>{uiText("Operation")}</th><th>{uiText("Created")}</th><th /></tr></thead>
              {(versions.isLoading ? <SkeletonRows rows={4} cols={5} /> : (
                <tbody>
                  {(versions.data?.data ?? []).map((version) => (
                    <tr key={version.id}>
                      <td className="mono">{version.id}</td>
                      <td className="mono">{version.path}</td>
                      <td><Pill tone={version.operation === "deleted" ? "neutral" : "agent"}>{version.operation}</Pill></td>
                      <td className="mut">{formatDateTime(version.created_at, app.locale)}</td>
                      <td className="responsive-table-actions" style={{ textAlign: "end" }}>{(version.redacted_at ? <Pill tone="neutral">{uiText("Redacted")}</Pill> : <Button variant="danger" disabled={redact.isPending} onClick={async () => {
                        const approved = await confirm({ title: uiText("Redact this version?"), body: uiText("Its historical content will be permanently removed. The audit record remains."), confirmLabel: uiText("Redact"), danger: true });
                        if (approved) redact.mutate(version.id);
                      }}>{uiText("Redact")}</Button>)}</td>
                    </tr>
                  ))}
                  {(versions.data?.data.length ?? 0) === 0 && <tr><td colSpan={5} className="mut">{uiText("No memory versions yet.")}</td></tr>}
                </tbody>
              ))}
            </table>
          </Card>
        )}
        {tab === "dreams" && <DreamList storeId={store.id} />}
        {tab === "automation" && <DreamPolicyPanel storeId={store.id} />}
      </div>
      {editing && <MemoryEditor base={base} memory={editing === "new" ? undefined : editing} onClose={() => setEditing(null)} onSaved={refreshContent} />}
    </Drawer>
  );
}
