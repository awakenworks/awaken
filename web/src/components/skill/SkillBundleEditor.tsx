// @formal surface requirement=resource.skills.version_pinning
// @formal reason: One ephemeral bundle editor submits only the canonical Skills API; the browser is not a content store.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { Box, FileText, Play } from "@awaken/ui/icons";
import { Button, Card, InlineNotice } from "@awaken/ui/core";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Link, useLocation } from "react-router";
import { useMutation } from "@tanstack/react-query";
import { api, ApiClientError } from "../../lib/api/client";
import type { Skill, SkillVersion } from "../../lib/api/types";
import { Modal, TextAreaField, TextField, useConfirm } from "../ui";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { decoder, encoder, exactSkillVersion, multipart, sameBytes, skillFilesFromTar, skillNeedsSandbox, textFile, type DraftFile } from "../../lib/skill-bundle";
import type { AssistantSkillProposal } from "../../lib/assistant-events";
import { useUnsavedGuard } from "../../lib/useUnsavedGuard";
import AgentInlineAssist, { normalizeSingleFieldProposal } from "../agent/AgentInlineAssist";

export interface SavedSkillVersion { skillId: string; version: string }

export default function SkillBundleEditor({ path, skill, proposal, inline = false, onClose, onPublished, onCommandLocked }: {
  path: string; skill?: Skill; proposal?: AssistantSkillProposal; inline?: boolean;
  onClose: () => void; onPublished: (saved: SavedSkillVersion) => void;
  onCommandLocked?: (locked: boolean) => void;
}) {
  useTranslationUpdates();
  const confirm = useConfirm();
  const location = useLocation();
  // The parent keys this editor by scope, proposal call and explicit target.
  // Background conversation refresh must never overwrite local file edits.
  const seed = useRef(proposal).current;
  const [displayTitle, setDisplayTitle] = useState(seed?.displayTitle ?? "");
  const [base, setBase] = useState<SkillVersion | null>(null);
  const [original, setOriginal] = useState<DraftFile[]>([]);
  const [files, setFiles] = useState<DraftFile[]>(() => seed?.files.map(file => ({ path: file.path, bytes: encoder.encode(file.content), executable: file.executable })) ?? []);
  const [selected, setSelected] = useState("SKILL.md");
  const [newPath, setNewPath] = useState("");
  const [loadingError, setLoadingError] = useState<Error | string>("");
  const [saveUnconfirmed, setSaveUnconfirmed] = useState(false);
  const [readingResult, setReadingResult] = useState(false);
  const addInput = useRef<HTMLInputElement>(null);
  const readPublished = useCallback(async () => {
    if (!skill) throw new Error("Choose a saved Skill to read its version.");
    const versionsPath = `${path}/${encodeURIComponent(skill.id)}/versions`;
    const version = await api.get<SkillVersion>(`${versionsPath}/latest`);
    if (version.skill_id !== skill.id) throw new Error("Skill version belongs to another Skill.");
    const archive = await api.bytes(`${versionsPath}/${exactSkillVersion(version.version)}/content`);
    return { version, files: skillFilesFromTar(new Uint8Array(archive)) };
  }, [path, skill?.id]);

  useEffect(() => {
    let cancelled = false;
    setBase(null); setLoadingError("");
    if (!skill) {
      setOriginal([]);
      return () => { cancelled = true; };
    }
    void (async () => {
      try {
        const { version, files: loaded } = await readPublished();
        if (!cancelled) {
          setBase(version);
          setOriginal(loaded.map((file) => ({ ...file, bytes: file.bytes.slice() })));
          if (!seed) {
            setFiles(loaded);
            setSelected(loaded.some((file) => file.path === "SKILL.md") ? "SKILL.md" : loaded[0]?.path ?? "");
          }
        }
      } catch (cause) {
        if (!cancelled) setLoadingError(cause instanceof Error ? cause : String(cause));
      }
    })();
    return () => { cancelled = true; };
  }, [path, skill?.id, seed, readPublished]);

  const selectedFile = files.find((file) => file.path === selected);
  const skillMd = files.find((file) => file.path.endsWith("SKILL.md"));
  const needsSandbox = skillNeedsSandbox(files.map((file) => file.path), skillMd && textFile(skillMd) ? decoder.decode(skillMd.bytes) : "");
  const diff = useMemo(() => {
    const before = new Map(original.map((file) => [file.path, file]));
    const after = new Map(files.map((file) => [file.path, file]));
    const added = files.filter((file) => !before.has(file.path)).map((file) => file.path);
    const deleted = original.filter((file) => !after.has(file.path)).map((file) => file.path);
    const modified = files.filter((file) => {
      const old = before.get(file.path);
      return old && (old.executable !== file.executable || !sameBytes(old.bytes, file.bytes));
    }).map((file) => file.path);
    return { added, modified, deleted, count: added.length + modified.length + deleted.length };
  }, [files, original]);
  useUnsavedGuard(diff.count > 0, uiText("You have unsaved changes. Leave anyway?"));

  function replaceFile(path: string, update: (file: DraftFile) => DraftFile): void {
    setFiles((current) => current.map((file) => file.path === path ? update(file) : file));
  }

  function addBrowserFiles(browserFiles: FileList | null): void {
    if (!browserFiles) return;
    void Promise.all(Array.from(browserFiles).map(async (file) => ({
      path: file.name,
      bytes: new Uint8Array(await file.arrayBuffer()),
      executable: false,
    }))).then((added) => {
      setFiles((current) => {
        const next = new Map(current.map((file) => [file.path, file]));
        for (const file of added) {
          next.set(file.path, { ...file, executable: next.get(file.path)?.executable ?? false });
        }
        return Array.from(next.values()).sort((left, right) => left.path.localeCompare(right.path));
      });
      if (added[0]) setSelected(added[0].path);
    });
  }

  const publish = useMutation({
    mutationFn: async () => {
      if (skill && (!base || base.skill_id !== skill.id)) throw new Error("Skill version is still loading");
      if (!files.some((file) => file.path === "SKILL.md")) throw new Error("The bundle must contain SKILL.md");
      if (!skill) {
        const saved = await api.uploadMany<Skill>(path, multipart(files), {
          ...(displayTitle.trim() ? { display_title: displayTitle.trim() } : {}),
          executable_paths: JSON.stringify(files.filter(file => file.executable).map(file => file.path)),
        });
        if (!saved.id?.trim()) throw new Error("Skill save was not confirmed. Inspect the catalog before starting another save.");
        return { skillId: saved.id, version: exactSkillVersion(saved.latest_version) };
      }
      const saved = await api.uploadMany<SkillVersion>(
        `${path}/${encodeURIComponent(skill.id)}/versions`,
        multipart(files),
        { executable_paths: JSON.stringify(files.filter((file) => file.executable).map((file) => file.path)) },
        { "if-match": base!.version },
      );
      if (saved.skill_id !== skill.id || BigInt(exactSkillVersion(saved.version)) <= BigInt(base!.version)) throw new Error("Skill save was not confirmed. Inspect the catalog before starting another save.");
      return { skillId: saved.skill_id, version: exactSkillVersion(saved.version) };
    },
    onSuccess: saved => {
      setSaveUnconfirmed(false);
      onPublished(saved);
      if (!inline) onClose();
    },
    onError: cause => {
      setSaveUnconfirmed(!(cause instanceof ApiClientError && [400, 401, 403, 404, 409, 422].includes(cause.status)));
      setLoadingError(cause instanceof Error ? cause : String(cause));
    },
  });
  useEffect(() => {
    onCommandLocked?.(publish.isPending || saveUnconfirmed);
    return () => onCommandLocked?.(false);
  }, [onCommandLocked, publish.isPending, saveUnconfirmed]);
  const readSaveResult = async () => {
    if (!skill || readingResult) return;
    setReadingResult(true);
    try {
      const latest = await readPublished();
      const same = latest.files.length === files.length && latest.files.every(file => {
        const local = files.find(candidate => candidate.path === file.path);
        return local && local.executable === file.executable && sameBytes(local.bytes, file.bytes);
      });
      if (saveUnconfirmed && same) {
        onPublished({ skillId: skill.id, version: latest.version.version });
        if (!inline) onClose();
        return;
      }
      // A read updates only the comparison base. Keep every local file edit;
      // the next explicit save still performs the original If-Match command.
      setBase(latest.version); setOriginal(latest.files); setLoadingError("");
    } catch (cause) { setLoadingError(cause instanceof Error ? cause : String(cause)); }
    finally { setReadingResult(false); }
  };
  const newSaveIntent = async () => {
    if (await confirm({ title: uiText("Start a new Skill save request?"), body: uiText("The earlier request may already have saved a version. Inspect the catalog and recorded files first. This creates a new save request, not a retry of the earlier result."), confirmLabel: uiText("Start a new request") })) {
      setSaveUnconfirmed(false); setLoadingError(""); publish.reset();
    }
  };

  const title = skill ? <>{uiText("Edit Skill")} · <span className="mono">{skill.id}</span></> : uiText("Review Skill candidate");
  const footer = <><span className="mut" style={{ marginInlineEnd: "auto" }}>{base ? uiText("v{value0} · {value1} {value2}", { values: { value0: base.version, value1: diff.count, value2: uiText("changes") } }) : !skill ? uiText("New Skill") : uiText("Loading…")}</span><Button onClick={onClose}>{uiText("Cancel")}</Button><Button variant="primary" disabled={saveUnconfirmed || readingResult || Boolean(skill && (!base || base.skill_id !== skill.id)) || diff.count === 0 || publish.isPending} onClick={() => publish.mutate()}>{uiText(skill ? "Publish new version" : "Save Skill version")}</Button></>;
  const content = <>
      {!skill ? <TextField label={uiText("Display title")} value={displayTitle} onChange={event => setDisplayTitle(event.target.value)} /> : null}
      {loadingError && <ApiProblemNotice error={loadingError} />}
      {saveUnconfirmed ? <InlineNotice tone="warning" actions={<>
        <Link target="_blank" rel="noreferrer" to={location.pathname}>{uiText("Review Skills catalog")}</Link>
        {skill ? <Button disabled={readingResult} onClick={() => void readSaveResult()}>{uiText("Read saved result")}</Button> : null}
        <Button disabled={readingResult} onClick={() => void newSaveIntent()}>{uiText("Review before a new save")}</Button>
      </>}>{uiText("The save result is unconfirmed. Your files are kept; do not repeat the publication automatically.")}</InlineNotice>
        : loadingError && skill ? <Button disabled={readingResult} onClick={() => void readSaveResult()}>{uiText("Reload published version for comparison")}</Button> : null}
      {(base || !skill) && <InlineNotice tone={needsSandbox ? "warning" : "info"} icon={needsSandbox ? <Box /> : <FileText />}>
        <span>{(needsSandbox ? uiText("Sandbox required: this version declares filesystem access or includes supporting files.") : uiText("Instruction-only: this version runs without creating a Sandbox."))}</span>
      </InlineNotice>}
      <div className="skill-bundle-editor">
        <Card style={{ padding: 8, overflow: "auto" }}>
          <div className="row" style={{ gap: 6, marginBottom: 8 }}>
            <Button onClick={() => addInput.current?.click()}>{uiText("Add file")}</Button>
            <input ref={addInput} type="file" multiple style={{ display: "none" }} onChange={(event) => addBrowserFiles(event.target.files)} />
          </div>
          <div className="row" style={{ gap: 6, marginBottom: 8 }}>
            <TextField placeholder={uiText("references/new.md")} value={newPath} onChange={(event) => setNewPath(event.target.value)} />
            <Button disabled={!newPath || files.some((file) => file.path === newPath)} onClick={() => {
              const path = newPath.replaceAll("\\", "/");
              setFiles((current) => [...current, { path, bytes: new Uint8Array(), executable: false }].sort((left, right) => left.path.localeCompare(right.path)));
              setSelected(path);
              setNewPath("");
            }}>{uiText("New")}</Button>
          </div>
          {files.map((file) => (
            <Button key={file.path} className="mono" variant={selected === file.path ? "primary" : "ghost"} style={{ width: "100%", textAlign: "start", marginBottom: 2 }} onClick={() => setSelected(file.path)}>{(file.executable ? <Play label={uiText("Executable")} /> : null)}{file.path}</Button>
          ))}
        </Card>
        <div className="stack">
          {(selectedFile ? (
            <>
              <TextField
                label={uiText("Path")}
                mono
                value={selectedFile.path}
                onChange={(event) => {
                  const old = selectedFile.path;
                  const path = event.target.value.replaceAll("\\", "/");
                  replaceFile(old, (file) => ({ ...file, path }));
                  setSelected(path);
                }}
                action={<Button variant="danger" disabled={selectedFile.path === "SKILL.md"} onClick={() => {
                  setFiles((current) => current.filter((file) => file.path !== selectedFile.path));
                  setSelected(files.find((file) => file.path !== selectedFile.path)?.path ?? "");
                }}>{uiText("Delete")}</Button>}
              />
              <label className="row" style={{ justifyContent: "flex-start", gap: 8 }}>
                <input type="checkbox" checked={selectedFile.executable} onChange={(event) => replaceFile(selectedFile.path, (file) => ({ ...file, executable: event.target.checked }))} />
                {uiText("Executable script")}
              </label>
              {(textFile(selectedFile) ? (
                <>
                  <AgentInlineAssist<"content">
                    key={selectedFile.path}
                    kind="skill_draft"
                    targetField="content"
                    current={{
                      display_title: displayTitle || skill?.display_title || skill?.id || "",
                      path: selectedFile.path,
                      content: decoder.decode(selectedFile.bytes),
                      files: files.map((file) => file.path),
                    }}
                    values={{ content: decoder.decode(selectedFile.bytes) }}
                    hasContent={Boolean(decoder.decode(selectedFile.bytes).trim())}
                    defaultEmptyInstruction={selectedFile.path === "SKILL.md"
                      ? "Draft a complete SKILL.md from the Skill's display title with clear purpose, trigger criteria, step-by-step instructions, and constraints."
                      : `Draft concise, well-structured content for ${selectedFile.path} supporting this Skill.`}
                    presets={[
                      {
                        id: "structure_skill",
                        label: uiText("Structure & clarify"),
                        description: uiText("Organize purpose, triggers, steps, and constraints."),
                        instruction: "Structure and clarify this Skill file with clear purpose, trigger criteria, workflow steps, and guardrails.",
                      },
                      {
                        id: "add_examples",
                        label: uiText("Add examples"),
                        description: uiText("Include concise input/output examples and edge cases."),
                        instruction: "Add concrete input/output examples and edge cases to this Skill file.",
                      },
                      {
                        id: "make_concise",
                        label: uiText("Make concise"),
                        description: uiText("Tighten wording while keeping actionable rules."),
                        instruction: "Make this Skill file more concise without removing essential instructions.",
                      },
                    ]}
                    allowCustomInstruction
                    triggerLabels={{
                      generate: selectedFile.path === "SKILL.md" ? uiText("Generate SKILL.md") : uiText("Generate file"),
                      optimize: uiText("AI Optimize"),
                    }}
                    normalizeProposal={(proposal) => normalizeSingleFieldProposal(
                      proposal,
                      "content",
                      selectedFile.path,
                      ["instructions", "markdown", "body", "skill_md"],
                    )}
                    onApply={(applied) => {
                      if (applied.content !== undefined) {
                        replaceFile(selectedFile.path, (file) => ({ ...file, bytes: encoder.encode(applied.content!) }));
                      }
                    }}
                    onUndo={(previous) => {
                      if (previous.content !== undefined) {
                        replaceFile(selectedFile.path, (file) => ({ ...file, bytes: encoder.encode(previous.content!) }));
                      }
                    }}
                    copilotContext={{
                      buildMessage: ({ error }) =>
                        `Help author Skill file "${selectedFile.path}" for "${displayTitle || skill?.display_title || skill?.id || "this Skill"}".${error ? ` Inline assist note: ${error}` : ""}`,
                    }}
                  />
                  <TextAreaField label={uiText("File content")} mono style={{ minHeight: 350 }} value={decoder.decode(selectedFile.bytes)} onChange={(event) => replaceFile(selectedFile.path, (file) => ({ ...file, bytes: encoder.encode(event.target.value) }))} />
                </>
              ) : (
                <Card><span className="mut">{uiText("Binary file; preserved unchanged. Upload a file with the same path to replace it.")}</span></Card>
              ))}
            </>
          ) : <div className="mut">{uiText("Select a file.")}</div>)}
          {diff.count > 0 && <Card><strong>{uiText("Pending diff")}</strong>{diff.added.map((path) => <div key={`a-${path}`} className="mono">+ {path}</div>)}{diff.modified.map((path) => <div key={`m-${path}`} className="mono">~ {path}</div>)}{diff.deleted.map((path) => <div key={`d-${path}`} className="mono">− {path}</div>)}</Card>}
        </div>
      </div>
    </>;
  return inline ? <Card className="ui-stack"><h2>{title}</h2>{content}<div className="row" style={{ flexWrap: "wrap" }}>{footer}</div></Card>
    : <Modal title={title} onClose={onClose} width="min(1040px, 96vw)" footer={footer}>{content}</Modal>;
}
