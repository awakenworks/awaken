// @formal surface requirement=resource.files.resource_lifecycle
// @formal reason: Conversation input references and pasted files become Session message inputs.
import { text as uiText } from "../i18n";
import type { ContentBlock, InboundEvent, Session, SessionEvent } from "./api/types";
import type { SessionResourceObservation } from "./session-resources";
import { api } from "./api/client";
import type { FileArtifact } from "./api/types";

export type MessageContent = Extract<InboundEvent, { type: "user.message" }>["content"];

/** Browser paste may expose File items before its FileList. Text is left to
 * the original textarea; directory/string entries are never uploaded. */
export function filesFromTransfer(data: Pick<DataTransfer, "files" | "items">): File[] {
  const files = Array.from(data.files ?? []);
  return files.length ? files : Array.from(data.items ?? []).flatMap(item => {
    const file = item.kind === "file" ? item.getAsFile() : null;
    return file ? [file] : [];
  });
}

export const INPUT_REFERENCE_TITLE = "Selected conversation inputs";
export const CONVERSATION_REFERENCE_MESSAGE_LIMIT = 200;
const SNAPSHOT_PREFIX = "AWAKEN_CONVERSATION_REFERENCE_V1 ";
export interface InputReference {
  kind: string; id: string; name: string; access?: string; mount_path?: string; configuration_version?: string; binding_id?: string; mime_type?: string;
}
export interface InputReferences { schema: "awaken.conversation-inputs/v1"; inputs: InputReference[] }
export interface QuotedMessage { id: string; role: "user" | "assistant"; text: string }

/** One bounded decoder for draft and committed presentation metadata. */
export function parseInputReferences(value: unknown): InputReference[] | undefined {
  if (!Array.isArray(value) || value.length > 1000 || !value.every(input => input && ["file", "memory_store", "github_repository"].includes(input.kind) && typeof input.id === "string" && typeof input.name === "string")) return;
  return value.map(input => ({ kind: input.kind, id: input.id, name: input.name,
    ...Object.fromEntries(["access", "mount_path", "configuration_version", "binding_id", "mime_type"].filter(key => typeof input[key] === "string").map(key => [key, input[key]])) }));
}

/** Visible committed text only; tool payloads, reasoning and redactions are not exports. */
export function quotableMessages(events: readonly SessionEvent[]): QuotedMessage[] {
  return events.flatMap(event => {
    if (event.type !== "user.message" && event.type !== "agent.message") return [];
    const text = event.content.flatMap(block => block.type === "text" ? [block.text] : []).join("");
    return text.trim() ? [{ id: event.id, role: event.type === "user.message" ? "user" as const : "assistant" as const, text }] : [];
  });
}

export function referenceResource(view: SessionResourceObservation, reference: InputReference) {
  return view.resources.find(resource => reference.kind === "file" ? resource.type === "file" && resource.file_id === reference.id
    : reference.kind === "memory_store" ? resource.type === "memory_store" && resource.memory_store_id === reference.id
    : resource.type === "github_repository" && (resource.id === reference.id || view.inputs.some(input => input.target_id === reference.id && input.mount_path === resource.mount_path)));
}

/** References record submitted selection; the Run owner alone proves actual use. */
export async function messageInputContent(base: string, view: SessionResourceObservation, references: readonly InputReference[], knownFiles: readonly FileArtifact[] = []): Promise<MessageContent> {
  const filesPath = base.replace(/\/sessions\/[^/]+$/, "/files");
  const content: MessageContent = [], linked: InputReference[] = [];
  for (const reference of references) {
    const resource = referenceResource(view, reference);
    if (!resource) throw new Error(uiText("Some draft materials are no longer associated. Reattach or remove them before sending."));
    if (reference.kind === "file") {
      const file = knownFiles.find(file => file.id === reference.id) ?? await api.get<FileArtifact>(`${filesPath}/${encodeURIComponent(reference.id)}`);
      if (/^image\/(png|jpeg|gif|webp)$/.test(file.mime_type ?? "")) content.push({ type: "image", source: { type: "file", file_id: file.id } });
      else if (file.mime_type === "text/plain" || file.mime_type === "application/pdf") content.push({ type: "document", title: reference.name, source: { type: "file", file_id: file.id } });
      else linked.push(reference); // Mounted tool input; never pretend it is a PDF.
    } else linked.push(reference);
  }
  if (linked.length) content.push({ type: "document", title: INPUT_REFERENCE_TITLE, source: { type: "text", media_type: "text/plain", data: JSON.stringify({ schema: "awaken.conversation-inputs/v1", inputs: linked } satisfies InputReferences) } });
  return content;
}

export function inputReferenceDocument(block: ContentBlock): InputReferences | undefined {
  if (block.type !== "document" || block.title !== INPUT_REFERENCE_TITLE || block.source.type !== "text") return;
  try {
    const value = JSON.parse(block.source.data);
    if (value?.schema !== "awaken.conversation-inputs/v1") return;
    const inputs = parseInputReferences(value.inputs);
    if (inputs) return { schema: "awaken.conversation-inputs/v1", inputs };
  } catch { return; }
}

export function inputReferences(content: readonly ContentBlock[]): InputReference[] {
  const linked = content.flatMap(block => inputReferenceDocument(block)?.inputs ?? []);
  const files = content.flatMap(block => ((block.type === "document" || block.type === "image") && block.source.type === "file")
    ? [{ kind: "file", id: block.source.file_id, name: block.type === "document" ? block.title || block.source.file_id : block.source.file_id }] : []);
  return [...files, ...linked];
}

export function conversationSnapshot(session: Pick<Session, "id" | "title">, workspace: string, messages: readonly QuotedMessage[], capturedAt: string) {
  if (!messages.length || messages.length > CONVERSATION_REFERENCE_MESSAGE_LIMIT) throw new Error(uiText("Choose between 1 and {value0} messages.", { values: { value0: CONVERSATION_REFERENCE_MESSAGE_LIMIT } }));
  const header = { session_id: session.id, title: session.title || "Conversation", workspace, captured_at: capturedAt, event_ids: messages.map(message => message.id) };
  const text = SNAPSHOT_PREFIX + JSON.stringify(header) + "\n\nSelected committed messages. This is a read-only snapshot, not live synchronization.\n\n"
    + messages.map(message => `## ${message.role}\n${message.text}`).join("\n\n");
  if (new TextEncoder().encode(text).length > 1_000_000) throw new Error(uiText("This selection is too large. Select fewer messages."));
  return text;
}
export function snapshotSource(text: string, workspace: string): { session_id: string; title: string } | undefined {
  if (!text.startsWith(SNAPSHOT_PREFIX)) return;
  try {
    const value = JSON.parse(text.split("\n", 1)[0]!.slice(SNAPSHOT_PREFIX.length));
    if (value.workspace === workspace && typeof value.session_id === "string" && value.session_id && typeof value.title === "string") return { session_id: value.session_id, title: value.title };
  } catch { /* User-authored text grants no source access. */ }
}
