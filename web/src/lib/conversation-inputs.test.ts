import { afterEach, expect, it, vi } from "vitest";
import { api } from "./api/client";
import type { SessionEvent } from "./api/types";
import type { SessionResourceObservation } from "./session-resources";
import { conversationSnapshot, inputReferences, messageInputContent, quotableMessages, snapshotSource, INPUT_REFERENCE_TITLE, filesFromTransfer } from "./conversation-inputs";

afterEach(() => vi.restoreAllMocks());
it("exports only selected visible committed message content with exact source identities", () => {
  // DT-QUOTE C1 user/agent visible text -> selectable; C2 tools, reasoning,
  // redactions or runtime status -> no exported content. R1 selected subset
  // -> exact text/source/event ids; R2 cancel/no selection/oversize -> no File.
  const events = [
    { id: "u1", type: "user.message", content: [{ type: "text", text: "Thursday, 45 minutes.\nKeep this newline." }] },
    { id: "a1", type: "agent.message", content: [{ type: "text", text: "What audience?" }, { type: "thinking", thinking: "private" }] },
    { id: "tool", type: "agent.tool_result", content: [{ type: "text", text: "private tool payload" }] },
    { id: "redacted", type: "agent.message", content: [{ type: "redacted" }] },
  ] as unknown as SessionEvent[];
  const messages = quotableMessages(events);
  expect(messages.map(message => message.id)).toEqual(["u1", "a1"]);
  const text = conversationSnapshot({ id: "source/one", title: "Customer workshop" }, "team", messages.slice(0, 1), "2026-11-05T00:00:00Z");
  expect(text).toContain("Keep this newline."); expect(text).not.toContain("private"); expect(text).not.toContain("What audience?");
  expect(snapshotSource(text, "team")).toEqual({ session_id: "source/one", title: "Customer workshop" });
  expect(snapshotSource(text, "foreign")).toBeUndefined();
  expect(snapshotSource("ordinary untrusted text", "team")).toBeUndefined();
  expect(() => conversationSnapshot({ id: "s", title: "s" }, "team", [], "now")).toThrow("Choose");
  expect(() => conversationSnapshot({ id: "s", title: "s" }, "team", [{ id: "u", role: "user", text: "x".repeat(1_000_001) }], "now")).toThrow("too large");
});

it("persists message File references through the official content union and keeps other sources inspectable", async () => {
  // DT-MESSAGE C1 immutable text/PDF/image File -> original official source;
  // C2 unsupported inline format -> retained mounted reference, no invalid
  // media conversion; C3 Memory/Repo -> provenance only, no grant or copy of
  // their mutable content. R1 only explicit materials preserve ids; later input
  // removal cannot change a message's serialized reference document.
  const resources = [
    { type: "file", id: "b1", file_id: "f1", mount_path: "/mnt/files/notes.txt" },
    { type: "file", id: "b2", file_id: "f2", mount_path: "/mnt/files/data.csv" },
    { type: "file", id: "b3", file_id: "f3", mount_path: "/mnt/files/image.png" },
    { type: "memory_store", memory_store_id: "memory", access: "read_only" },
    { type: "github_repository", id: "repo", url: "https://user:inert@github.com/example/app.git?transport_token=inert#fragment", mount_path: "/workspace/app" },
  ] as SessionResourceObservation["resources"];
  const view = { revision: 8, desired_revision: 7, resources, inputs: [] } as unknown as SessionResourceObservation;
  vi.spyOn(api, "get").mockImplementation(async path => {
    const id = path.split("/").at(-1)!;
    return { id, filename: id === "f1" ? "notes.txt" : id === "f2" ? "data.csv" : "image.png", mime_type: id === "f1" ? "text/plain" : id === "f2" ? "text/csv" : "image/png" };
  });
  const references = [
    { kind: "file", id: "f1", name: "notes.txt" },
    { kind: "file", id: "f2", name: "data.csv" },
    { kind: "file", id: "f3", name: "image.png" },
    { kind: "memory_store", id: "memory", name: "Workshop memory", access: "read_only" },
    { kind: "github_repository", id: "repo", name: "example/app" },
  ];
  expect(await messageInputContent("/v1/workspaces/team/sessions/s", view, [])).toEqual([]);
  const content = await messageInputContent("/v1/workspaces/team/sessions/s", view, references);
  expect(content[0]).toEqual({ type: "document", title: "notes.txt", source: { type: "file", file_id: "f1" } });
  expect(content[1]).toEqual({ type: "image", source: { type: "file", file_id: "f3" } });
  const refs = inputReferences(content);
  expect(refs.map(ref => ref.id)).toEqual(["f1", "f3", "f2", "memory", "repo"]);
  expect(refs[0]!.name).toBe("notes.txt");
  expect(JSON.stringify(content)).not.toContain("authorization_token");
  expect(JSON.stringify(content)).not.toContain("inert");
  expect(content.at(-1)).toMatchObject({ source: { data: expect.stringContaining('"schema":"awaken.conversation-inputs/v1"') } });
  expect(JSON.stringify(content)).not.toContain("revision");
  view.resources = [];
  expect(inputReferences(JSON.parse(JSON.stringify(content)))).toEqual(refs);
  await expect(messageInputContent("/v1/sessions/s", view, references)).rejects.toThrow("no longer associated");
});

it("does not turn malformed or foreign-shaped documents into input metadata", () => {
  // DT-DECODE C1 exact title/schema + bounded typed refs -> display; C2
  // malformed/unknown shape -> ordinary document, never an authorization fact.
  for (const data of ["null", "{}", "not JSON", JSON.stringify({ schema: "awaken.conversation-inputs/v1", revision: 1, inputs: [{ id: "missing-type" }] })]) {
    expect(inputReferences([{ type: "document", title: INPUT_REFERENCE_TITLE, source: { type: "text", media_type: "text/plain", data } }])).toEqual([]);
  }
  expect(inputReferences([{ type: "document", title: "Original", source: { type: "file", file_id: "original" } }])).toEqual([{ kind: "file", id: "original", name: "Original" }]);
});


it("extracts Files from lists or file items while leaving ordinary paste untouched", () => {
  // DT-PASTE FileList -> original files; item-only browser -> getAsFile;
  // string/directory(null) -> no file. The actual textarea keeps text paste.
  const file = new File(["inert"], "pasted.txt", { type: "text/plain" });
  expect(filesFromTransfer({ files: [file], items: [] } as unknown as DataTransfer)).toEqual([file]);
  expect(filesFromTransfer({ files: [], items: [{ kind: "file", getAsFile: () => file }, { kind: "string", getAsFile: () => null }] } as unknown as DataTransfer)).toEqual([file]);
  expect(filesFromTransfer({ files: [], items: [{ kind: "string", getAsFile: () => null }, { kind: "file", getAsFile: () => null }] } as unknown as DataTransfer)).toEqual([]);
});

it("accepts the snapshot message-count boundary and refuses one more before creating a file", () => {
  // DT-COUNT: 200 visible committed messages + total bytes below the existing
  // byte ceiling -> complete snapshot; 201 otherwise identical messages ->
  // actionable selection error, no File creation. UI and serializer share the
  // same bound; byte-limit and zero-selection partitions are above.
  const messages = Array.from({ length: 201 }, (_, index) => ({ id: String(index), role: "user" as const, text: "Known fact" }));
  expect(() => conversationSnapshot({ id: "source", title: "Discussion" }, "team", messages.slice(0, 200), "now")).not.toThrow();
  expect(() => conversationSnapshot({ id: "source", title: "Discussion" }, "team", messages, "now")).toThrow("Choose between 1 and 200 messages.");
});
