// @formal surface requirement=resource.files.resource_lifecycle
// @formal reason: File upload, listing, routing, and deletion cross the browser/file effect boundary.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { ArrowDown, ArrowRight, ChevronDown, Plus } from "@awaken/ui/icons";
import { Button, SegmentedControl as Segmented } from "@awaken/ui/core";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useMemo, useRef, useState } from "react";
import { Link } from "react-router";
import { DataGrid, type Column } from "../ui/DataGrid";
import { Pill, TechnicalId } from "../ui";
import { useToast } from "../ui/Toast";
import { api, filesQuery, ws } from "../../lib/api/client";
import type { FileArtifact } from "../../lib/api/types";
import { useApp } from "../../lib/app-state";
import { useListState } from "../../lib/useListState";
import { dateTimeLabel } from "../../lib/presentation";
import { PageNextStep } from "../app/PageIntentHeader";

function bytesLabel(value: number | undefined): string {
  if (value == null) return "—";
  if (value < 1024) return `${value} B`;
  if (value < 1024 * 1024) return `${(value / 1024).toFixed(1)} KB`;
  return `${(value / (1024 * 1024)).toFixed(1)} MB`;
}

interface FileTreeRow {
  key: string;
  path: string;
  depth: number;
  directory: boolean;
  file?: FileArtifact;
}

const FILE_PATH_COLLATOR = new Intl.Collator();

export function fileTreeRows(files: readonly FileArtifact[]): FileTreeRow[] {
  const directories = new Map<string, number>();
  const rows: FileTreeRow[] = [];
  for (const file of files) {
    const path = file.filename.replace(/^\/+/, "");
    const parts = path.split("/").filter(Boolean);
    let prefix = "";
    for (let index = 0; index < parts.length - 1; index += 1) {
      prefix = index === 0 ? parts[index]! : `${prefix}/${parts[index]!}`;
      if (!directories.has(prefix)) directories.set(prefix, index);
    }
    rows.push({
      key: file.id,
      path,
      depth: Math.max(0, parts.length - 1),
      directory: false,
      file,
    });
  }
  for (const [path, depth] of directories) {
    rows.push({ key: `dir:${path}`, path, depth, directory: true });
  }
  return rows.sort((left, right) => FILE_PATH_COLLATOR.compare(left.path, right.path));
}

export function filesForPurpose(files: readonly FileArtifact[], purpose: "input" | "artifact") {
  return files.filter((file) => purpose === "artifact" ? file.scope?.type === "session" : file.scope == null);
}

/** Both presentations retain the same output-to-Session evidence destination. */
function ArtifactSessionLink({ file, workspaceId }: { file: FileArtifact; workspaceId: string }) {
  useTranslationUpdates();
  return file.scope?.id ? <span style={{ display: "flex", flexDirection: "column", gap: 3 }}>
    <Link to={`/w/${encodeURIComponent(workspaceId)}/sessions/${encodeURIComponent(file.scope.id)}`}>
      {uiText("Open Session")}
    </Link>
    <TechnicalId value={file.scope.id} />
  </span> : <span className="mut">—</span>;
}

export default function FileCatalog({ purpose }: { purpose: "input" | "artifact" }) {
  useTranslationUpdates();
  const app = useApp();
  const toast = useToast();
  const queryClient = useQueryClient();
  const picker = useRef<HTMLInputElement>(null);
  const [view, setView] = useState<"tree" | "list">("tree");
  const list = useListState("created_at");
  const files = useQuery({
    ...filesQuery(),
    refetchInterval: purpose === "artifact" ? 15_000 : false,
  });
  const upload = useMutation({
    mutationFn: (file: File) => api.upload<FileArtifact>(ws("/v1/files"), file),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["files"] });
      toast.ok(uiText("File uploaded."));
    },
    onError: (error) => toast.err(error instanceof Error ? error : String(error)),
  });
  const download = (file: FileArtifact) =>
    api.download(ws(`/v1/files/${file.id}/content`), file.filename).catch((error) =>
      toast.err(error instanceof Error ? error : uiText("Download failed.")),
    );

  const columns: Column<FileArtifact>[] = [
    {
      key: "filename",
      header: (purpose === "artifact" ? uiText("Artifact") : uiText("File")),
      sortValue: (file) => file.filename,
      cell: (file) => (
        <span style={{ display: "flex", flexDirection: "column", gap: 3 }}>
          <strong>{file.filename}</strong>
          <TechnicalId value={file.id} />
        </span>
      ),
    },
    ...(purpose === "artifact"
      ? [{
          key: "session",
          header: uiText("Session"),
          sortValue: (file: FileArtifact) => file.scope?.id ?? "",
          cell: (file: FileArtifact) => <ArtifactSessionLink file={file} workspaceId={app.workspaceId} />,
        } satisfies Column<FileArtifact>]
      : [{
          key: "availability",
          header: uiText("Use"),
          cell: () => <Pill tone="info">{uiText("Agent input")}</Pill>,
        } satisfies Column<FileArtifact>]),
    {
      key: "type",
      header: uiText("Type"),
      sortValue: (file) => file.mime_type ?? "",
      cell: (file) => <span className="mut">{file.mime_type || "—"}</span>,
    },
    {
      key: "size",
      header: uiText("Size"),
      sortValue: (file) => file.size_bytes ?? 0,
      cell: (file) => <span className="mut">{bytesLabel(file.size_bytes)}</span>,
    },
    {
      key: "created_at",
      header: uiText("Created"),
      sortValue: (file) => file.created_at ?? "",
      cell: (file) => <span className="mut">{dateTimeLabel(file.created_at, app.locale)}</span>,
    },
    ...(purpose === "artifact"
      ? [{
          key: "actions",
          header: "",
          cell: (file: FileArtifact) => (
            <Button
              variant="ghost"
              disabled={file.downloadable === false}
              onClick={() => void download(file)}
            >
              ↓ {uiText("Download")}
            </Button>
          ),
        } satisfies Column<FileArtifact>]
      : []),
  ];

  const rows = useMemo(() => filesForPurpose(files.data ?? [], purpose), [files.data, purpose]);
  const tree = useMemo(() => fileTreeRows(rows), [rows]);
  return (
    <>
      <div className="row" style={{ justifyContent: "space-between", alignItems: "flex-start" }}>
        <p className="mut" style={{ margin: 0, maxWidth: 760 }}>
          {(purpose === "artifact" ? uiText("The Session link is the evidence trail for each output: it opens the conversation, runtime inputs, and Trace that produced the file.") : uiText("Upload inputs that can be reused by Agents in this Workspace. Add files to an Agent or directly to a conversation before using them."))}
        </p>
        <span className="row">
          <Segmented value={view} onChange={setView} options={[{ value: "tree", label: uiText("Folders") }, { value: "list", label: uiText("List") }]} />
          {purpose === "input" && <>
            <input
              ref={picker}
              type="file"
              hidden
              aria-label={uiText("Choose file")}
              onChange={(event) => {
                const file = event.target.files?.[0];
                if (file) upload.mutate(file);
                event.target.value = "";
              }}
            />
            <Button
              variant="primary"
              disabled={upload.isPending}
              onClick={() => picker.current?.click()}
            >
              <Plus /> {(upload.isPending ? uiText("Uploading…") : uiText("Upload file"))}
            </Button>
          </>}
        </span>
      </div>
      {files.error ? <ApiProblemNotice intent="read" error={files.error} actions={<Button onClick={() => void files.refetch()}>{uiText("Try again")}</Button>} /> : (view === "list" ? <DataGrid
        rows={rows}
        columns={columns}
        rowKey={(file) => file.id}
        state={list}
        loading={files.isLoading}
        filter={(file, query) => [
          file.id,
          file.filename,
          file.scope?.id,
          file.mime_type,
        ].some((value) => value?.toLowerCase().includes(query.toLowerCase()))}
        searchPlaceholder={(purpose === "artifact" ? uiText("Filter artifacts…") : uiText("Filter files…"))}
        emptyTitle={(purpose === "artifact" ? uiText("No artifacts yet.") : uiText("No input files yet."))}
        emptyHint={(purpose === "artifact" ? uiText("Files written by Agents under their output mount appear here.") : uiText("Upload a file, then bind it to an Agent under Memory & resources."))}
        emptyAction={<PageNextStep />}
      /> : <div className="ui-card responsive-table-card" style={{ padding: 0, overflow: "hidden" }}>
        <div className="mut" style={{ padding: "10px 14px", borderBottom: "1px solid var(--line)" }}>{uiText("Names containing / are grouped into folders for easier browsing. Moving between folder and list views does not change the files.")}</div>
        <table className="ui-data-grid__table"><thead><tr><th>{uiText("Folder / file")}</th>{purpose === "artifact" && <th>{uiText("Session")}</th>}<th>{uiText("Type")}</th><th>{uiText("Size")}</th>{purpose === "artifact" && <th />}</tr></thead><tbody>
          {tree.map((row) => row.directory ? <tr key={row.key}><td colSpan={purpose === "artifact" ? 5 : 3} className="mono mut" style={{ paddingInlineStart: 14 + row.depth * 18 }}><ChevronDown /> {row.path.split("/").at(-1)}/</td></tr> : row.file && <tr key={row.key}><td data-label={uiText("Folder / file")} style={{ paddingInlineStart: 14 + row.depth * 18 }}><strong>└ {row.path.split("/").at(-1)}</strong><TechnicalId value={row.file.id} /></td>{purpose === "artifact" && <td data-label={uiText("Session")}><ArtifactSessionLink file={row.file} workspaceId={app.workspaceId} /></td>}<td data-label={uiText("Type")} className="mut">{row.file.mime_type || "—"}</td><td data-label={uiText("Size")} className="mut">{bytesLabel(row.file.size_bytes)}</td>{purpose === "artifact" && <td className="responsive-table-actions" style={{ textAlign: "end" }}><Button variant="ghost" disabled={row.file.downloadable === false} onClick={() => void download(row.file!)}><ArrowDown /> {uiText("Download")}</Button></td>}</tr>)}
          {!files.isLoading && tree.length === 0 && <tr><td colSpan={purpose === "artifact" ? 5 : 3}>
            <div className="empty-inline">
              <strong>{(purpose === "artifact" ? uiText("No artifacts yet.") : uiText("No input files yet."))}</strong>
              <span className="mut">{(purpose === "artifact" ? uiText("Run a published Agent that writes an output file.") : uiText("Upload a reusable input, then bind it under Agent → Build → Knowledge."))}</span>
              {purpose === "artifact" && <Link to={`/w/${app.workspaceId}/sessions`}>{uiText("Open Sessions")} <ArrowRight /></Link>}
              {purpose === "input" && <Button variant="primary" onClick={() => picker.current?.click()}>{uiText("Upload first file")}</Button>}
            </div>
          </td></tr>}
        </tbody></table>
      </div>)}
    </>
  );
}
