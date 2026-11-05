import { createHash } from "node:crypto";

// One closed entry/dependency packet for the real runnable application source.
// Paths are evidence coordinates, not a dependency scanner or source registry.
const files = [
  { path: "examples/application/managed.mjs", file: "managed.mjs" },
  { path: "examples/application/support.mjs", file: "support.mjs" },
].map((file) => Object.freeze({ ...file, mount: `/mnt/files/${file.file}`,
  toolPath: `/mnt/session/uploads/mnt/files/${file.file}` }));
export const REVIEW_SOURCE = Object.freeze({ entry: files[0].path, files: Object.freeze(files) });

// The Managed Session wire keeps an opaque string map. The existing source
// packet owns every reference; encode it without another projection or store.
export function reviewSourceMetadata(packet) {
  return {
    repository_revision: packet.revision,
    source_entry: packet.entry,
    source_files: JSON.stringify(packet.files),
  };
}

export function verifyReviewSourceFiles(files) {
  const [entry, support] = files;
  if (files.length !== REVIEW_SOURCE.files.length || files.some((file, index) => file.path !== REVIEW_SOURCE.files[index].path)
    || !/^import Anthropic from ['"]@anthropic-ai\/sdk['"];$/m.test(entry.source)
    || !/^import \{ readCommand, openManagedSession, managedConsolePath, observe \} from ['"]\.\/support\.mjs['"];$/m.test(entry.source)
    || !entry.source.includes("await openManagedSession(Anthropic,")
    || !entry.source.includes("beta.sessions.events.send") || !entry.source.includes("events.list")
    || !entry.source.includes("managedConsolePath(session.id,")
    || !support.source.includes("await client.beta.sessions.create(")
    || !support.source.includes("export async function openManagedSession(")
    || !support.source.includes("export function managedConsolePath(")) {
    throw new Error("the real application entry and support no longer match this review's verified premise");
  }
}

// The original frame's exact committed read check, shared with its cause tests.
// This is a pure projection of recorded tool events, not another input store.
export function sha256(text) {
  return createHash("sha256").update(text).digest("hex");
}

export function reviewSourceRead(source, events) {
  const read = events.find((event) => event.type === "agent.tool_use" && event.name === "read"
    && event.input?.file_path === source.toolPath);
  const result = read && events.find((event) => event.type === "agent.tool_result" && event.tool_use_id === read.id);
  if (result && (result.is_error === true || !result.content?.length
    || !result.content.every((block) => block.type === "text" && typeof block.text === "string")
    || sha256(result.content.map((block) => block.text).join("")) !== source.sha256)) {
    throw new Error(`the runtime did not read the exact pinned source ${source.path}`);
  }
  return { ...source, read, result };
}
