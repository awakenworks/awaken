import { describe, expect, it } from "vitest";
import type { InputBinding, ResourceInputDefaultMounts } from "./api/types";
import {
  createDefaultResourceBinding,
  switchResourceBindingKind,
} from "./resource-input-defaults";

const defaults: ResourceInputDefaultMounts = {
  file: "/mnt/files/data",
  memory_store: "/mnt/memory",
  repository: "/workspace/repo",
};

describe("Resource input default capability cause/effect table", () => {
  it.each(["policy.txt", "folder/claim.csv", "folder\\claim.csv"])("names a new File only within its advertised directory (%s)", filename => {
    // DT-MOUNT W5 new File + acknowledged filename -> the advertised directory
    // and safe leaf name, never a second fixed browser path. W6 other kinds or
    // missing capabilities -> their existing projection/no invented candidate.
    const advertised = { ...defaults, file: "/custom/inputs/placeholder" };
    const leaf = filename === "policy.txt" ? "policy.txt" : "claim.csv";
    expect(createDefaultResourceBinding(advertised, "file", "new", "blob", filename)?.mount_path).toBe(`/custom/inputs/${leaf}`);
    expect(createDefaultResourceBinding(advertised, "memory_store", "new", "store", filename)?.mount_path).toBe(defaults.memory_store);
    expect(createDefaultResourceBinding(undefined, "file", "new", "blob", filename)).toBeUndefined();
  });

  it.each(["", ".", "..", "folder/"])("keeps the advertised placeholder for an unusable filename leaf (%s)", filename => {
    // W7 absent/dot/directory-only leaf -> retain the provided valid address;
    // a filename can never turn the candidate into a parent/directory mount.
    expect(createDefaultResourceBinding(defaults, "file", "new", "blob", filename)?.mount_path).toBe(defaults.file);
  });

  it("creates and switches every kind only from the capability projection", () => {
    // | Rule | capability | operation | kind | Effect |
    // | W1 | present | add | File/Memory/Repository | projected path + typed access |
    // | W2 | present | switch | Repository -> File | projected File path + forced RO |
    // The input binding id remains stable across a switch; no local path table exists.
    expect(createDefaultResourceBinding(defaults, "file", "file-binding", "")).toMatchObject({
      mount_path: "/mnt/files/data",
      access: "read_only",
    });
    expect(createDefaultResourceBinding(defaults, "memory_store", "memory-binding", "memory-1")).toMatchObject({
      mount_path: "/mnt/memory",
      access: "read_write",
    });
    const repository = createDefaultResourceBinding(defaults, "repository", "repo-binding", "repo-1");
    expect(repository).toMatchObject({
      mount_path: "/workspace/repo",
      access: "read_only",
    });
    expect(switchResourceBindingKind(repository!, defaults, "file")).toEqual({
      binding_id: "repo-binding",
      target: { kind: "file", id: "" },
      mount_path: "/mnt/files/data",
      access: "read_only",
    });
  });

  it("fails closed without capability data and leaves a reloaded binding untouched", () => {
    // | Rule | capability | operation | Effect |
    // | W3 | absent | add/switch | no candidate binding; caller cannot invent a path |
    // | W4 | absent | reload existing explicit binding | exact durable value retained |
    const reloaded: InputBinding = {
      binding_id: "persisted",
      target: { kind: "repository", id: "repo-1" },
      mount_path: "/workspace/custom",
      access: "read_write",
    };
    expect(createDefaultResourceBinding(undefined, "repository", "new", "")).toBeUndefined();
    expect(switchResourceBindingKind(reloaded, undefined, "file")).toBeUndefined();
    expect(reloaded.mount_path).toBe("/workspace/custom");
    expect(reloaded.target.kind).toBe("repository");
  });
});
