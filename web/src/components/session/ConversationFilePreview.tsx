// @formal surface requirement=resource.files.resource_lifecycle
// @formal reason: Conversation file preview reads a Session file and its input association.
import { useEffect, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Link } from "react-router";
import { Button } from "@awaken/ui/core";
import { api, fileMetadataQuery } from "../../lib/api/client";
import { snapshotSource } from "../../lib/conversation-inputs";
import type { SessionResourceObservation } from "../../lib/session-resources";
import { useApp } from "../../lib/app-state";
import { text as uiText } from "../../i18n";
import { Modal } from "../ui";
import ApiProblemNotice from "../app/ApiProblemNotice";

export default function ConversationFilePreview({ base, id, association, onClose }: { base: string; id: string; association?: SessionResourceObservation["inputs"][number]; onClose: () => void }) {
  const app = useApp();
  const [downloadError, setDownloadError] = useState<Error>();
  const [image, setImage] = useState<string>();
  const path = `${base.replace(/\/sessions\/[^/]+$/, "/files")}/${encodeURIComponent(id)}`;
  const file = useQuery({ ...fileMetadataQuery(base.replace(/\/sessions\/[^/]+$/, "/files"), id), retry: false });
  const previewPath = file.data?.scope ? `${path}/content` : `${path.replace(/\/files\//, "/awaken/files/")}/preview`;
  const canPreview = Boolean(file.data && (!file.data.scope || file.data.downloadable) && (file.data.size_bytes ?? Infinity) <= 1_000_000);
  const raster = /^image\/(png|jpeg|gif|webp)$/.test(file.data?.mime_type ?? "");
  const textual = Boolean(file.data && (/^text\//.test(file.data.mime_type ?? "") || /\.(txt|md|csv|json)$/i.test(file.data.filename)));
  const pixels = useQuery({ queryKey: ["file-image", path], enabled: canPreview && raster, queryFn: () => api.bytes(previewPath), retry: false });
  useEffect(() => {
    if (!pixels.data) return;
    const url = URL.createObjectURL(new Blob([pixels.data], { type: file.data?.mime_type })); setImage(url);
    return () => { URL.revokeObjectURL(url); setImage(undefined); };
  }, [pixels.data, file.data?.mime_type]);
  const content = useQuery({ queryKey: ["file-content", path], enabled: canPreview && textual,
    queryFn: async () => new TextDecoder("utf-8", { fatal: true }).decode(await api.bytes(previewPath)), retry: false });
  const source = content.data ? snapshotSource(content.data, app.workspaceId) : undefined;
  const error = file.error || content.error || pixels.error;
  return <Modal title={source ? `${uiText("Reference a conversation")} · ${source.title}` : file.data?.filename ?? uiText("File")} onClose={onClose}>
    {file.isPending && <p role="status">{uiText("Loading…")}</p>}
    {error instanceof Error && <ApiProblemNotice error={error} />}
    {downloadError && <ApiProblemNotice error={downloadError} />}
    {file.data && !canPreview && <p>{uiText("Preview is available for readable files up to 1 MB.")}</p>}
    {file.data && canPreview && !textual && !raster && <p>{uiText("Inline preview is unavailable for this format. The original file is unchanged.")}</p>}
    {image && <img src={image} alt={file.data?.filename} style={{ maxWidth: "100%", maxHeight: "45vh", objectFit: "contain" }} />}
    {source && <p><Link to={`/w/${app.workspaceId}/sessions/${encodeURIComponent(source.session_id)}`}>{uiText("Open source conversation")} · {source.title}</Link></p>}
    {((content.isPending && content.fetchStatus === "fetching") || (pixels.isPending && pixels.fetchStatus === "fetching")) && <p role="status">{uiText("Loading…")}</p>}
    {content.data && <pre className="session-input-preview" tabIndex={0} aria-label={uiText("Selected file content")}>{source ? content.data.split("\n").slice(2).join("\n") : content.data}</pre>}
    {file.data && <details><summary>{uiText("Details")}</summary><p>{file.data.filename}</p><code>{file.data.id}</code><p>{file.data.mime_type} · {file.data.size_bytes} {uiText("bytes")}</p>
      {association && <div className="stack"><code>{association.mount_path}</code><p>{uiText("Binding")} <code>{association.binding_id}</code></p>
        {association.configuration_version && <p>{uiText("Configuration version")} {association.configuration_version}</p>}
        {association.instructions && <p>{association.instructions}</p>}
      </div>}
    </details>}
    {file.data?.downloadable && <Button onClick={() => void api.download(`${path}/content`, file.data!.filename).catch(cause => setDownloadError(cause instanceof Error ? cause : new Error(String(cause))))}>{uiText("Download")}</Button>}
  </Modal>;
}
