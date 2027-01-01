// @formal surface requirement=resource.files.resource_lifecycle
// @formal reason: Session inputs own the composer attachment state and its upload requests.
import { useEffect, useRef, useState, type ReactNode } from "react";
import { useQueries, useQuery, useQueryClient } from "@tanstack/react-query";
import { Button, InlineNotice } from "@awaken/ui/core";
import { Plus, X } from "@awaken/ui/icons";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { api, fileMetadataQuery, filesQuery, IdempotencyScope, memoryStoresQuery } from "../../lib/api/client";
import type { FileArtifact, SessionResource } from "../../lib/api/types";
import { attachSessionFile, planSessionFileMount, removeSessionResource, sessionInputName, sessionResourceAccess, resourceManifestKey, resourceManifestPath, uploadOutcomeUnconfirmed, type SessionResourceObservation } from "../../lib/session-resources";
import { messageInputContent, referenceResource, type MessageContent, type InputReference } from "../../lib/conversation-inputs";
import type { ComposerDraft } from "../../lib/useSubmittedDraft";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { Modal, TextField } from "../ui";
import AddSessionResource from "./AddSessionResource";
import ConversationReferencePicker from "./ConversationReferencePicker";
import ConversationFilePreview from "./ConversationFilePreview";

export function useSessionInputs(base: string | undefined) {
  return useQuery({ queryKey: resourceManifestKey(base ?? ""), queryFn: () => api.get<SessionResourceObservation>(resourceManifestPath(base!)), enabled: Boolean(base), retry: false,
    refetchInterval: 15_000 });
}
export interface ConversationInputControls {
  items: ReactNode; action: ReactNode; busy: boolean;
  onFiles: (files: File[]) => void; prepareContent: (references: readonly InputReference[]) => Promise<MessageContent>;
}
interface FileJob { identity: IdempotencyScope; id: string; file: File; uploaded?: FileArtifact; mount?: string; phase: "queued" | "uploading" | "attaching" | "error"; error?: Error; unconfirmed?: boolean }

/** One state owner feeds the shared composer action and its attachment strip. */
export default function SessionInputs({ base, active, draft, children }: { base: string; active: boolean; draft: ComposerDraft; children: (controls: ConversationInputControls) => ReactNode }) {
  useTranslationUpdates();
  const query = useSessionInputs(base), qc = useQueryClient(), view = query.data;
  const [adding, setAdding] = useState<"memory_store" | "github_repository">();
  const [menu, setMenu] = useState(false), [library, setLibrary] = useState(false), [referencing, setReferencing] = useState(false);
  const [librarySelected, setLibrarySelected] = useState<string[]>([]), [fileSearch, setFileSearch] = useState("");
  const [detailResource, setDetailResource] = useState<SessionResource>();
  const [preview, setPreview] = useState<string>(), [error, setError] = useState<Error>();
  const [removing, setRemoving] = useState(false), [jobs, setJobs] = useState<FileJob[]>([]);
  const picker = useRef<HTMLInputElement>(null), menuRef = useRef<HTMLDivElement>(null), queue = useRef(Promise.resolve());
  const removal = useRef(new IdempotencyScope("remove-session-input"));
  const filesPath = base.replace(/\/sessions\/[^/]+$/, "/files");
  const saved = (observed: SessionResourceObservation) => { qc.setQueryData(resourceManifestKey(base), observed); void qc.invalidateQueries({ queryKey: resourceManifestKey(base) }); };
  const fileIds = Array.from(new Set([...(view?.resources ?? []).flatMap(resource => resource.type === "file" ? [resource.file_id] : []), ...draft.attachments.filter(reference => reference.kind === "file").map(reference => reference.id)]));
  const fileQueries = useQueries({ queries: fileIds.map(id => ({ ...fileMetadataQuery(filesPath, id), retry: false })) });
  const memories = useQuery({ ...memoryStoresQuery(), enabled: Boolean(view?.resources.some(resource => resource.type === "memory_store")), retry: false });
  const available = useQuery({ ...filesQuery(filesPath), enabled: library, retry: false });
  const busy = removing || jobs.length > 0;
  const wasActive = useRef(active);
  useEffect(() => { if (wasActive.current && !active) void qc.invalidateQueries({ queryKey: resourceManifestKey(base) }); wasActive.current = active; }, [active, base, qc]);
  useEffect(() => {
    if (!menu) return;
    menuRef.current?.querySelector<HTMLButtonElement>('[role="menuitem"]:not([disabled])')?.focus();
    const dismiss = (event: MouseEvent) => { if (!menuRef.current?.contains(event.target as Node)) setMenu(false); };
    document.addEventListener("mousedown", dismiss);
    return () => document.removeEventListener("mousedown", dismiss);
  }, [menu]);
  const changeJob = (id: string, patch: Partial<FileJob>) => setJobs(jobs => jobs.map(job => job.id === id ? { ...job, ...patch } : job));
  const run = (job: FileJob) => {
    queue.current = queue.current.then(async () => {
      try {
        if (!job.uploaded) {
          changeJob(job.id, { phase: "uploading", error: undefined });
          try { job.uploaded = await api.upload<FileArtifact>(filesPath, job.file, undefined, job.identity.headersFor({ job: job.id, filename: job.file.name, media_type: job.file.type, size: job.file.size })); job.unconfirmed = false; }
          catch (cause) { job.unconfirmed = uploadOutcomeUnconfirmed(cause); throw cause; }
          qc.setQueryData(fileMetadataQuery(filesPath, job.uploaded.id).queryKey, job.uploaded);
          draft.addAttachment({ kind: "file", id: job.uploaded.id, name: job.uploaded.filename, mime_type: job.uploaded.mime_type });
          void qc.invalidateQueries({ queryKey: ["files", filesPath] });
        }
        job.mount ??= await planSessionFileMount(base, job.uploaded);
        draft.addAttachment({ kind: "file", id: job.uploaded.id, name: job.uploaded.filename, mime_type: job.uploaded.mime_type, mount_path: job.mount });
        changeJob(job.id, { phase: "attaching", uploaded: job.uploaded, mount: job.mount });
        saved(await attachSessionFile(base, job.uploaded, job.mount));
        setJobs(jobs => jobs.filter(item => item.id !== job.id));
      } catch (cause) { changeJob(job.id, { phase: "error", uploaded: job.uploaded, mount: job.mount, unconfirmed: job.unconfirmed, error: cause instanceof Error ? cause : new Error(String(cause)) }); }
    });
  };
  const onFiles = (files: File[]) => {
    if (!view?.mutations.files) { setError(new Error(uiText("This conversation does not allow new files."))); return; }
    const next = files.map(file => ({ identity: new IdempotencyScope("session-file"), id: crypto.randomUUID(), file, phase: "queued" as const }));
    setJobs(jobs => [...jobs, ...next]); next.forEach(run);
  };
  const attachExisting = (file: FileArtifact) => {
    setLibrary(false);
    const job: FileJob = { identity: new IdempotencyScope("existing-file"), id: crypto.randomUUID(), file: new File([], file.filename), uploaded: file, phase: "queued" };
    draft.addAttachment({ kind: "file", id: file.id, name: file.filename, mime_type: file.mime_type });
    setJobs(jobs => [...jobs, job]); run(job);
  };
  const remove = async (resource: SessionResource) => {
    if (!view) return;
    setRemoving(true); setError(undefined);
    try { saved(await removeSessionResource(base, view, resource, removal.current)); draft.removeAttachment(resource.type === "file" ? resource.file_id : resource.type === "memory_store" ? resource.memory_store_id : view.inputs.find(input => input.mount_path === resource.mount_path)?.target_id || resource.id); }
    catch (cause) { setError(cause instanceof Error ? cause : new Error(String(cause))); }
    finally { setRemoving(false); }
  };
  const discard = async (job: FileJob) => {
    if (job.uploaded) {
      try {
        // Explicit removal observes the original identity first. Dismissing a
        // lost attach response must not pretend that a committed binding vanished.
        const observed = await api.get<SessionResourceObservation>(resourceManifestPath(base));
        const resource = observed.resources.find(resource => resource.type === "file" && resource.file_id === job.uploaded!.id && (!job.mount || resource.mount_path === job.mount));
        saved(resource ? await removeSessionResource(base, observed, resource, removal.current) : observed);
      } catch (cause) { setError(cause instanceof Error ? cause : new Error(String(cause))); return; }
    }
    if (job.uploaded) draft.removeAttachment(job.uploaded.id);
    setJobs(jobs => jobs.filter(item => item.id !== job.id));
  };
  const prepareContent = async (references: readonly InputReference[]) => {
    if (busy) throw new Error(uiText("Resolve pending attachments before sending."));
    if (!references.length) return [];
    const current = await api.get<SessionResourceObservation>(resourceManifestPath(base));
    return messageInputContent(base, current, references, fileQueries.flatMap(query => query.data ? [query.data] : []));
  };
  const action = <div className="session-input-menu" ref={menuRef} onKeyDown={event => {
    if (["ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) {
      const items = Array.from(menuRef.current?.querySelectorAll<HTMLButtonElement>('[role="menuitem"]:not([disabled])') ?? []);
      if (items.length) { event.preventDefault(); const at = items.indexOf(document.activeElement as HTMLButtonElement); const index = event.key === "Home" ? 0 : event.key === "End" ? items.length - 1 : (at + (event.key === "ArrowUp" ? -1 : 1) + items.length) % items.length; items[index]?.focus(); }
    }
    if (event.key === "Escape") { setMenu(false); menuRef.current?.querySelector<HTMLButtonElement>('button')?.focus(); } }}>
    <Button variant="ghost" aria-label={uiText("Add to conversation")} title={uiText("Add to conversation")} aria-haspopup="menu" aria-expanded={menu} disabled={!view || removing || !(view.mutations.files || view.mutations.replace_manifest)} onClick={() => setMenu(!menu)}><Plus /></Button>
    {menu && <div role="menu" aria-label={uiText("Add to conversation")}>
      <Button role="menuitem" disabled={!view?.mutations.files} onClick={() => { setMenu(false); picker.current?.click(); }}>{uiText("Upload files")}</Button>
      <Button role="menuitem" disabled={!view?.mutations.files} onClick={() => { setMenu(false); setLibrarySelected([]); setFileSearch(""); setLibrary(true); }}>{uiText("Choose existing files")}</Button>
      <Button role="menuitem" disabled={!view?.mutations.files} onClick={() => { setMenu(false); setReferencing(true); }}>{uiText("Reference a conversation")}</Button>
      <Button role="menuitem" disabled={busy || !view?.mutations.replace_manifest} onClick={() => { setMenu(false); setAdding("memory_store"); }}>{uiText("Memory store")}</Button>
      <Button role="menuitem" disabled={busy || !view?.mutations.replace_manifest} onClick={() => { setMenu(false); setAdding("github_repository"); }}>{uiText("Code repository")}</Button>
      {view && !view.mutations.replace_manifest && <p className="hint">{uiText("This conversation keeps its reviewed Memory and repository configuration. Change the owning task or start a new conversation to use different resources.")}</p>}
    </div>}
  </div>;
  const detailName = detailResource ? sessionInputName(detailResource, fileQueries.flatMap(query => query.data ? [query.data] : []), memories.data?.data ?? []) : "";
  const detailAccess = detailResource ? view?.inputs.find(input => input.mount_path === detailResource.mount_path)?.access ?? sessionResourceAccess(detailResource) : undefined;
  const previewResource = view?.resources.find(resource => resource.type === "file" && resource.file_id === preview);
  const items = <section className="session-inputs session-inputs--compact" aria-label={uiText("Conversation inputs")}>
    {view && !view.mutations.files && !view.mutations.replace_manifest && <p className="hint">{uiText("This conversation keeps its reviewed Memory and repository configuration. Change the owning task or start a new conversation to use different resources.")}</p>}
    {query.error instanceof Error && <ApiProblemNotice error={query.error} actions={<Button onClick={() => void query.refetch()}>{uiText("Try again")}</Button>} />}
    {error && <ApiProblemNotice error={error} />}
    {view?.unapplied_revision && <InlineNotice tone="warning">{uiText("The latest input change was not applied. The previous inputs remain selected.")}</InlineNotice>}
    <div className="session-inputs__items">
      {view && draft.attachments.filter(reference => !referenceResource(view, reference) && !jobs.some(job => job.uploaded?.id === reference.id)).map(reference => <div key={`pending:${reference.kind}:${reference.id}`} className="session-inputs__item"><span>{reference.name} · {uiText("Needs attention")}</span><Button variant="ghost" aria-label={`${uiText("Remove")}: ${reference.name}`} onClick={() => draft.removeAttachment(reference.id)}><X /></Button></div>)}
      {jobs.map(job => <div key={job.id} className="session-inputs__item session-inputs__item--pending"><strong>{job.file.name}</strong><span role="status">{job.phase === "uploading" ? uiText("Uploading…") : job.phase === "error" ? uiText("Needs attention") : uiText("Preparing inputs…")}</span>
        {job.error && <ApiProblemNotice error={job.error} />}
        {job.phase === "error" && <>{job.unconfirmed && <p>{uiText("The upload result is unconfirmed. Check the original upload without creating another File.")}</p>}<Button onClick={() => { changeJob(job.id, { phase: "queued" }); run(job); }}>{job.unconfirmed ? uiText("Check original upload") : uiText("Try again")}</Button><Button onClick={() => void discard(job)}>{job.uploaded ? uiText("Remove from conversation") : uiText("Remove")}</Button></>}
      </div>)}
      {view?.resources.map(resource => {
        const key = resource.type === "memory_store" ? resource.memory_store_id : resource.id;
        const name = sessionInputName(resource, fileQueries.flatMap(query => query.data ? [query.data] : []), memories.data?.data ?? []);
        const canRemove = resource.type === "file" ? view.mutations.files : view.mutations.replace_manifest;
        return <div key={`${resource.type}:${key}`} className="session-inputs__item">
          <Button size="sm" variant="ghost" title={name} onClick={() => resource.type === "file" ? setPreview(resource.file_id) : setDetailResource(resource)}><bdi>{name}</bdi></Button>
          {resource.type === "file" && <span className="session-input-access">{uiText("Read only")}</span>}
          {canRemove && <Button size="sm" variant="ghost" disabled={busy} aria-label={`${uiText("Remove from conversation")}: ${name}`} onClick={() => void remove(resource)}><X /></Button>}
        </div>;
      })}
    </div>
    {Boolean(view?.skills.length) && <details aria-label={uiText("Frozen Skill versions")}>
      <summary>{uiText("Frozen Skill versions")}</summary>
      <div className="stack">{view?.skills.map(skill => <div key={`${skill.kind}:${skill.skill_id}`}>
        <strong>{skill.skill_id} · v{skill.version}</strong><code className="session-input-preview">{skill.bundle_sha256}</code>
      </div>)}</div>
    </details>}
  </section>;
  return <>{children({ items, action, busy, onFiles, prepareContent })}
    <input ref={picker} type="file" multiple hidden aria-label={uiText("Upload files")} onChange={event => { onFiles(Array.from(event.target.files ?? [])); event.target.value = ""; }} />
    {adding && view && <AddSessionResource key={adding} base={base} kind={adding} observation={view} onClose={() => setAdding(undefined)} onAdded={saved} onSelected={reference => draft.addAttachment(reference)} />}
    {detailResource && <Modal title={detailResource.type === "memory_store"
      ? uiText("{value0} · {value1}", { values: { value0: detailName, value1: uiText("Memory store") } })
      : detailName} onClose={() => setDetailResource(undefined)}>
      {detailAccess && <p>{detailAccess === "read_write" ? uiText("Read and write") : uiText("Read only")}</p>}
      {detailResource.type === "github_repository" && detailResource.checkout && <p>
        {uiText(detailResource.checkout.type === "branch" ? "Branch" : "Commit")} <code>{detailResource.checkout.type === "branch" ? detailResource.checkout.name : detailResource.checkout.sha}</code>
      </p>}
      <details><summary>{uiText("Details")}</summary><code>{detailResource.mount_path}</code>
        {view?.inputs.filter(input => input.mount_path === detailResource.mount_path).map(input => <div key={input.binding_id}><p>{uiText("Configuration version")} {input.configuration_version ?? "—"}</p><code>{input.binding_id}</code><code>{input.target_id}</code>{input.instructions && <p>{input.instructions}</p>}</div>)}
      </details>
    </Modal>}
    {referencing && <ConversationReferencePicker base={base} onClose={() => setReferencing(false)} onSelected={onFiles} />}
    {preview && <ConversationFilePreview base={base} id={preview} association={view?.inputs.find(input => input.mount_path === previewResource?.mount_path)} onClose={() => setPreview(undefined)} />}
    {library && <Modal title={uiText("Choose existing files")} onClose={() => setLibrary(false)} footer={<><Button onClick={() => setLibrary(false)}>{uiText("Cancel")}</Button><Button variant="primary" disabled={!librarySelected.length} onClick={() => available.data?.filter(file => librarySelected.includes(file.id)).forEach(attachExisting)}>{uiText("Add selected files")}</Button></>}>
      {available.isPending && <p role="status">{uiText("Loading…")}</p>}{available.error instanceof Error && <ApiProblemNotice error={available.error} />}
      <TextField label={uiText("Search files")} value={fileSearch} onChange={event => setFileSearch(event.target.value)} />
      <div className="stack">{available.data?.filter(file => !file.scope && file.filename.toLowerCase().includes(fileSearch.toLowerCase())).map(file => <label key={file.id} className="row"><input type="checkbox" checked={librarySelected.includes(file.id)} onChange={event => setLibrarySelected(event.target.checked ? [...librarySelected, file.id] : librarySelected.filter(id => id !== file.id))} />{file.filename} · {file.size_bytes ?? 0} {uiText("bytes")}</label>)}</div>
    </Modal>}
  </>;
}
