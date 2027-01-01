// @formal surface requirement=resource.skills.version_pinning
// @formal reason: Skill upload and selection author versioned resources; content verification occurs
// @formal reason: outside the browser.
import { text as uiText, useTranslationUpdates, RichText as UiText } from "../i18n";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import { Plus } from "@awaken/ui/icons";
import { Button, Card, SegmentedControl as Segmented } from "@awaken/ui/core";

// Workspace · Skills: one immutable, versioned bundle catalog. Local directory,
// ZIP import, and browser edits all publish through the same multipart Skills API;
// the browser owns only an ephemeral draft and never becomes a second content store.

import { useRef, useState, type InputHTMLAttributes } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useParams, useSearchParams } from "react-router";
import { api, skillsQuery } from "../lib/api/client";
import type { Skill } from "../lib/api/types";
import { Modal, Pill, SkeletonRows, TechnicalId, TextAreaField, TextField, useConfirm, useToast } from "../components/ui";
import { identifierLabel } from "../lib/presentation";
import SkillBundleEditor from "../components/skill/SkillBundleEditor";
import SkillProposalReview from "../components/skill/SkillProposalReview";
import { ASSISTANT_REQUEST_EVENT } from "../lib/assistant-events";
import { exactSkillVersion, skillRuntimeFromTar } from "../lib/skill-bundle";
import { PageNextStep } from "../components/app/PageIntentHeader";

const directoryInputAttributes = {
  webkitdirectory: "",
  directory: "",
} as InputHTMLAttributes<HTMLInputElement>;

function CreateSkillModal({ path, onClose, onCreated }: { path: string; onClose: () => void; onCreated: () => void }) {
  useTranslationUpdates();
  const [id, setId] = useState("");
  const [title, setTitle] = useState("");
  const [description, setDescription] = useState("");
  const [environment, setEnvironment] = useState<"instruction-only" | "filesystem">("instruction-only");
  const [instructions, setInstructions] = useState("");
  const [error, setError] = useState<Error | string>("");
  const create = useMutation({
    mutationFn: () => {
      const skillId = id.trim();
      if (!skillId) throw new Error(uiText("Skill id is required."));
      if (!instructions.trim()) throw new Error(uiText("Instructions are required."));
      const document = [
        "---",
        `name: ${skillId}`,
        `description: ${description.trim() || title.trim() || skillId}`,
        `environment: ${environment}`,
        "---",
        "",
        instructions.trim(),
        "",
      ].join("\n");
      return api.uploadMany<Skill>(
        path,
        [{ path: "SKILL.md", blob: new Blob([document], { type: "text/markdown" }) }],
        title.trim() ? { display_title: title.trim() } : undefined,
      );
    },
    onSuccess: () => {
      onCreated();
      onClose();
    },
    onError: (cause) => setError(cause instanceof Error ? cause : String(cause)),
  });
  return (
    <Modal
      title={uiText("Create Skill")}
      onClose={onClose}
      width="min(760px, 94vw)"
      footer={<><Button onClick={onClose}>{uiText("Cancel")}</Button><Button variant="primary" disabled={create.isPending} onClick={() => create.mutate()}>{uiText("Create & publish")}</Button></>}
    >
      <div className="stack">
        <div className="grid-2">
          <TextField label={uiText("Skill id")} mono placeholder={uiText("release-check")} value={id} onChange={(event) => setId(event.target.value)} />
          <TextField label={uiText("Display title")} value={title} onChange={(event) => setTitle(event.target.value)} />
        </div>
        <TextField label={uiText("Description")} value={description} onChange={(event) => setDescription(event.target.value)} />
        <div className="ui-field">
          <label>{uiText("Execution substrate")}</label>
          <Segmented
            value={environment}
            onChange={setEnvironment}
            options={[
              { value: "instruction-only", label: uiText("Instruction only · no Sandbox") },
              { value: "filesystem", label: uiText("Filesystem/scripts · Sandbox required") },
            ]}
          />
          <span className="mut">{(environment === "instruction-only" ? uiText("Runs in the Agent brain. Add supporting files later and the runtime will require a Sandbox automatically.") : uiText("Use when the Skill reads files, runs scripts, or needs a forked workspace."))}</span>
        </div>
        <TextAreaField label={uiText("Instructions")} rows={12} value={instructions} onChange={(event) => setInstructions(event.target.value)} placeholder={uiText("Explain when and how the Agent should use this Skill…")} />
        {error && <ApiProblemNotice error={error} />}
      </div>
    </Modal>
  );
}

function SkillRuntimeCell({ path, skill }: { path: string; skill: Skill }) {
  useTranslationUpdates();
  const runtime = useQuery({
    queryKey: ["skill-runtime", path, skill.id, skill.latest_version],
    queryFn: async () => {
      const version = exactSkillVersion(skill.latest_version);
      const archive = await api.bytes(`${path}/${encodeURIComponent(skill.id)}/versions/${version}/content`);
      return skillRuntimeFromTar(new Uint8Array(archive));
    },
    staleTime: 60_000,
  });
  if (runtime.isLoading) return <span className="mut">…</span>;
  if (runtime.isError) return <Pill tone="warn">{uiText("Unknown")}</Pill>;
  return runtime.data
    ? <Pill tone="warn">{uiText("Sandbox required")}</Pill>
    : <Pill tone="ok">{uiText("No Sandbox")}</Pill>;
}

function ImportSkillModal({ path, onClose, onImported }: { path: string; onClose: () => void; onImported: () => void }) {
  useTranslationUpdates();
  const [files, setFiles] = useState<File[]>([]);
  const [displayTitle, setDisplayTitle] = useState("");
  const [error, setError] = useState<Error | string>("");
  const folderInput = useRef<HTMLInputElement>(null);
  const zipInput = useRef<HTMLInputElement>(null);
  const publish = useMutation({
    mutationFn: async () => {
      if (files.length === 0) throw new Error(uiText("Choose a Skill folder or ZIP."));
      const parts = files.map((file) => ({
        path: (file as File & { webkitRelativePath?: string }).webkitRelativePath || file.name,
        blob: file,
      }));
      return api.uploadMany<Skill>(path, parts, displayTitle ? { display_title: displayTitle } : undefined);
    },
    onSuccess: () => {
      onImported();
      onClose();
    },
    onError: (cause) => setError(cause instanceof Error ? cause : String(cause)),
  });

  return (
    <Modal
      title={uiText("Import Skill")}
      onClose={onClose}
      width="min(720px, 94vw)"
      footer={<><Button onClick={onClose}>{uiText("Cancel")}</Button><Button variant="primary" disabled={publish.isPending || files.length === 0} onClick={() => publish.mutate()}>{uiText("Import")}</Button></>}
    >
      <div className="stack">
        <TextField label={uiText("Display title (optional)")} value={displayTitle} onChange={(event) => setDisplayTitle(event.target.value)} />
        <div className="row" style={{ gap: 8 }}>
          <Button onClick={() => folderInput.current?.click()}>{uiText("Choose folder")}</Button>
          <Button onClick={() => zipInput.current?.click()}>{uiText("Choose ZIP")}</Button>
          <input {...directoryInputAttributes} ref={folderInput} type="file" multiple style={{ display: "none" }} onChange={(event) => setFiles(Array.from(event.target.files ?? []))} />
          <input ref={zipInput} type="file" accept=".zip,application/zip" style={{ display: "none" }} onChange={(event) => setFiles(Array.from(event.target.files ?? []))} />
        </div>
        <div className="mut">
          {uiText("The bundle must contain one root SKILL.md. references/, scripts/, and binary assets are preserved.")}
        </div>
        {files.length > 0 && (
          <Card style={{ maxHeight: 240, overflow: "auto" }}>
            {files.map((file) => <div className="mono" key={`${file.name}-${file.size}`}>{(file as File & { webkitRelativePath?: string }).webkitRelativePath || file.name} <span className="mut"><UiText message="({value0} B)" values={{ value0: file.size }} /></span></div>)}
          </Card>
        )}
        {error && <ApiProblemNotice error={error} />}
      </div>
    </Modal>
  );
}


export default function SkillsSurface() {
  const { ws: workspace = "default" } = useParams();
  const query = skillsQuery();
  return <SkillsWorkspace key={`${workspace}:${query.path}`} query={query} />;
}

function SkillsWorkspace({ query }: { query: ReturnType<typeof skillsQuery> }) {
  useTranslationUpdates();
  const qc = useQueryClient();
  const confirm = useConfirm();
  const toast = useToast();
  const { ws: workspace = "default" } = useParams();
  const [search, setSearch] = useSearchParams();
  const sourceSession = search.get("assistant_session");
  const sourceCall = search.get("skill_proposal");
  const [importing, setImporting] = useState(false);
  const [creating, setCreating] = useState(false);
  const [editing, setEditing] = useState<Skill | null>(null);
  const skills = useQuery({ ...query, refetchInterval: 30_000 });
  const remove = useMutation({
    mutationFn: (id: string) => api.del(`${query.path}/${encodeURIComponent(id)}`),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: query.queryKey, exact: true });
      toast.ok(uiText("Skill deleted."));
    },
    onError: (cause) => toast.err(cause instanceof Error ? cause : String(cause)),
  });
  const refresh = () => void qc.invalidateQueries({ queryKey: query.queryKey, exact: true });
  const rows = skills.data?.data ?? [];

  const closeProposal = () => setSearch(current => { const next = new URLSearchParams(current); next.delete("skill_proposal"); return next; });
  return (
    <div className="skill-authoring-workspace ui-stack">
      <div className="row" style={{ justifyContent: "space-between" }}>
        <span />
        <span className="row">
          <Button variant="primary" onClick={() => window.dispatchEvent(new CustomEvent(ASSISTANT_REQUEST_EVENT, { detail: { requestId: crypto.randomUUID() } }))}>{uiText("Create with Assistant")}</Button>
          <Button onClick={() => setImporting(true)}>{uiText("Import Skill")}</Button>
          <Button onClick={() => setCreating(true)}><Plus /> {uiText("Create Skill")}</Button>
        </span>
      </div>
      {sourceSession && sourceCall ? <SkillProposalReview key={`${sourceSession}:${sourceCall}`} workspace={workspace} path={query.path} sessionId={sourceSession} callId={sourceCall} catalog={rows} onClose={closeProposal} onSaved={refresh} /> : null}
      {(!sourceCall && skills.error instanceof Error ? <Card><ApiProblemNotice
        error={skills.error}
        title={uiText("Skills could not be loaded")}
        actions={<Button onClick={() => void skills.refetch()}>{uiText("Try again")}</Button>}
      /></Card> : !sourceCall ? <Card className="responsive-table-card" style={{ padding: 0 }}>
        <table className="ui-data-grid__table">
          <thead><tr><th>{uiText("Skill")}</th><th>{uiText("Version")}</th><th>{uiText("Sandbox")}</th><th /></tr></thead>
          {(skills.isLoading ? <SkeletonRows rows={4} cols={4} /> : <tbody>
            {rows.map((skill) => (
              <tr key={skill.id}>
                <td data-label={uiText("Skill")}><strong>{skill.display_title ?? skill.name ?? skill.display_name ?? identifierLabel(skill.id)}</strong><TechnicalId value={skill.id} /></td>
                <td data-label={uiText("Version")} className="mut">{skill.latest_version ?? "—"}</td>
                <td data-label={uiText("Sandbox")}><SkillRuntimeCell path={query.path} skill={skill} /></td>
                <td className="responsive-table-actions" style={{ textAlign: "end" }}><div className="row" style={{ justifyContent: "flex-end", gap: 6 }}><Button onClick={() => setEditing(skill)}>{uiText("Edit")}</Button><Button variant="danger" disabled={remove.isPending} onClick={async () => {
                  const approved = await confirm({
                    title: uiText("Delete this Skill?"),
                    body: uiText("All published versions in this catalog entry will become unavailable to new sessions."),
                    confirmLabel: uiText("Delete"),
                    danger: true,
                  });
                  if (approved) remove.mutate(skill.id);
                }}>{uiText("Delete")}</Button></div></td>
              </tr>
            ))}
            {!skills.isLoading && rows.length === 0 && <tr><td colSpan={4} className="mut">{uiText("No Skills yet. Create one online or import a Skill folder.")}<PageNextStep /></td></tr>}
          </tbody>)}
        </table>
      </Card> : null)}
      {importing && <ImportSkillModal path={query.path} onClose={() => setImporting(false)} onImported={refresh} />}
      {creating && <CreateSkillModal path={query.path} onClose={() => setCreating(false)} onCreated={refresh} />}
      {editing && <SkillBundleEditor path={query.path} skill={editing} onClose={() => setEditing(null)} onPublished={refresh} />}
    </div>
  );
}
