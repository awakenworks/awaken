import { afterEach, describe, expect, it, vi } from "vitest";
import { readDraftState, retainSubmittedDraft, submittedDraftTransition } from "./useSubmittedDraft";
afterEach(() => vi.unstubAllGlobals());

describe("one composer draft recovery", () => {
  it("preserves exact pending input, restores failure and never replaces fresh edits", () => {
    // DT-DRAFT: submit -> empty visible draft + retained exact input; failed
    // request without/with fresh text -> restore original/preserve fresh;
    // confirmed request -> clear only submitted backup, retaining fresh text.
    const pending = submittedDraftTransition({ draft: "  original\n" }, { type: "submit" });
    expect(pending).toEqual({ draft: "", submitted: "  original\n" });
    expect(submittedDraftTransition(pending, { type: "restore" })).toEqual({ draft: "  original\n" });
    const edited = submittedDraftTransition(pending, { type: "edit", value: "fresh text" });
    expect(submittedDraftTransition(edited, { type: "restore" })).toEqual({ draft: "fresh text" });
    expect(submittedDraftTransition(edited, { type: "finish" })).toEqual({ draft: "fresh text" });
    expect(submittedDraftTransition(pending, { type: "finish" })).toEqual({ draft: "" });
  });
  it("retains text per exact Workspace/Session and clears a confirmed empty draft", () => {
    // DT-STORE: tab store available -> reload exact selected Session draft;
    // another scope -> original seed; pending input -> retain across navigation;
    // finished empty -> remove backup. No File bytes or execution state.
    const storage = new Map<string, string>();
    vi.stubGlobal("sessionStorage", { getItem: (key: string) => storage.get(key) ?? null, setItem: (key: string, value: string) => storage.set(key, value), removeItem: (key: string) => storage.delete(key) });
    const key = "/v1/workspaces/a/sessions/one";
    retainSubmittedDraft(key, { draft: "", submitted: "inspect the checklist" });
    expect(readDraftState(key, "").draft).toBe("inspect the checklist");
    expect(readDraftState("/v1/workspaces/b/sessions/one", "new").draft).toBe("new");
    retainSubmittedDraft(key, { draft: "" });
    expect(readDraftState(key, "seed").draft).toBe("seed");
  });
  it("keeps the live composer usable when browser storage is unavailable", () => {
    // DT-STORE R4: denied/quota-limited browser store -> seed/live in-memory
    // transitions remain usable; storage failure never starts a request.
    vi.stubGlobal("sessionStorage", { getItem: () => { throw new Error("denied"); }, setItem: () => { throw new Error("quota"); } });
    expect(readDraftState("session", "my text").draft).toBe("my text");
    expect(() => retainSubmittedDraft("session", { draft: "still here" })).not.toThrow();
  });
});

it("keeps explicit materials with the unsent or unconfirmed draft, without duplicating defaults", () => {
  // DT-ATTACH: explicit selection -> one captured ref; same-id update -> replace;
  // submit -> backup; failure/reload without fresh edits -> restore both;
  // fresh text OR fresh materials -> preserve the new draft; success -> clear
  // only the submitted backup. No resource/config/File bytes are persisted.
  const file = { kind: "file", id: "f", name: "notes.txt", mount_path: "/mnt/files/notes.txt" };
  let state = submittedDraftTransition({ draft: "  inspect\n" }, { type: "attach", reference: file });
  state = submittedDraftTransition(state, { type: "attach", reference: file });
  expect(state.attachments).toEqual([file]);
  const sent = submittedDraftTransition(state, { type: "submit" });
  expect(sent).toEqual({ draft: "", submitted: "  inspect\n", submittedAttachments: [file] });
  expect(submittedDraftTransition(sent, { type: "restore" })).toEqual(state);
  expect(submittedDraftTransition(sent, { type: "finish" })).toEqual({ draft: "" });
  const next = submittedDraftTransition(sent, { type: "attach", reference: { ...file, id: "next" } });
  expect(submittedDraftTransition(next, { type: "restore" }).attachments?.[0]?.id).toBe("next");
  expect(submittedDraftTransition(next, { type: "finish" }).attachments?.[0]?.id).toBe("next");
  const storage = new Map<string, string>();
  vi.stubGlobal("sessionStorage", { getItem: (key: string) => storage.get(key) ?? null, setItem: (key: string, value: string) => storage.set(key, value), removeItem: (key: string) => storage.delete(key) });
  retainSubmittedDraft("a", sent);
  expect(readDraftState("a", "")).toEqual(state);
  expect(readDraftState("b", "")).toEqual({ draft: "" });
  storage.set("awaken.composer:legacy", "{literal user input");
  expect(readDraftState("legacy", "")).toEqual({ draft: "{literal user input" });
  retainSubmittedDraft("legacy", readDraftState("legacy", ""));
  expect(storage.has("awaken.composer:legacy")).toBe(false);
  storage.set("awaken.composer:v1:raw", "unfinished {text");
  expect(readDraftState("raw", "")).toEqual({ draft: "unfinished {text" });
});
