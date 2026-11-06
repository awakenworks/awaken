import { afterEach, describe, expect, it, vi } from "vitest";
import { ApiClientError, api, IdempotencyScope, memoryStoresQuery, setResolvedWorkspace } from "./api/client";
import { addSessionResource, attachSessionFile, InputChangeUnapplied, fileMountPath, resourceInput, resourceInputsReady, planSessionFileMount, removeSessionResource, resourceManifestPath, uploadOutcomeUnconfirmed, type SessionResourceObservation } from "./session-resources";

const file = { type: "file" as const, id: "binding-1", file_id: "file-1", mount_path: "/mnt/files/checklist.txt", created_at: "now", updated_at: "now" };
const ready: SessionResourceObservation = { etag: '"observed-selection-2"', revision: 2, desired_revision: 2, applied_revision: 2, phase: "active", resources: [file], inputs: [], skills: [], mutations: { files: true, replace_manifest: true, repository_credentials: true } };
afterEach(() => { vi.restoreAllMocks(); setResolvedWorkspace(""); });

describe("Session input observations and commands", () => {
  it("keeps Memory directory identity inside its original Workspace", async () => {
    // DT-SCOPE: select Workspace A, then B before a prior query starts ->
    // distinct cache keys; A still reads A. Every directory uses the one
    // complete cursor reader instead of sharing an unscoped browser cache.
    setResolvedWorkspace("workspace-a"); const first = memoryStoresQuery();
    setResolvedWorkspace("workspace-b"); const second = memoryStoresQuery();
    expect(first.queryKey).not.toEqual(second.queryKey);
    const getAll = vi.spyOn(api, "getAll").mockResolvedValue([]);
    await first.queryFn();
    expect(getAll).toHaveBeenCalledWith("/v1/workspaces/workspace-a/memory_stores", undefined);
  });

  it("reports applied input state without creating another Run-admission policy", () => {
    // DT-R: phase active + equal nonnegative integral revisions -> ready;
    // applying, divergent or malformed revisions -> show not yet applied.
    // These observations never authorize or forbid a Run; its owner prepares inputs.
    expect(resourceManifestPath("/v1/workspaces/team/sessions/s1")).toBe("/v1/workspaces/team/awaken/sessions/s1/resources");
    expect(resourceInputsReady(ready)).toBe(true);
    // A rolled-back attempt retains a higher CAS watermark, but the old
    // selected/applied pair is still reported as applied.
    expect(resourceInputsReady({ ...ready, revision: 3, desired_revision: 2, applied_revision: 2, unapplied_revision: 3 })).toBe(true);
    for (const patch of [{ phase: "applying" as const }, { applied_revision: 1 }, { desired_revision: -1, applied_revision: -1 }, { desired_revision: 1.5, applied_revision: 1.5 }]) {
      expect(resourceInputsReady({ ...ready, ...patch })).toBe(false);
    }
  });

  it("preserves all existing input types when adding a Memory and fences the reviewed generation", async () => {
    // DT-M: existing File + Memory + Repo, new Memory -> preserve their
    // identities/access/checkout, omit output-only fields, If-Match the exact
    // observed revision; a rejected command keeps its retry identity.
    const memory = { type: "memory_store" as const, memory_store_id: "m1", access: "read_write" as const, instructions: "Remember accepted facts." };
    const repo = { type: "github_repository" as const, id: "r1", url: "https://github.com/team/app.git", mount_path: "/workspace/app", checkout: { type: "commit" as const, sha: "a".repeat(40) }, created_at: "now", updated_at: "now" };
    expect(resourceInput(memory)).toEqual(memory);
    expect(resourceInput(repo)).not.toHaveProperty("id");
    const put = vi.spyOn(api, "put").mockRejectedValue(new ApiClientError(409, "conflict", "changed"));
    const identity = new IdempotencyScope("test-input");
    const input = { type: "memory_store" as const, memory_store_id: "m2", access: "read_only" as const };
    for (let n = 0; n < 2; n++) await expect(addSessionResource("/v1/sessions/s1", { ...ready, resources: [file, memory, repo] }, input, identity)).rejects.toThrow("changed");
    const [path, body, headers] = put.mock.calls[0];
    expect(path).toBe("/v1/awaken/sessions/s1/resources");
    expect(body).toEqual({ resources: [resourceInput(file), memory, resourceInput(repo), input] });
    expect(headers?.["if-match"]).toBe(ready.etag);
    expect(put.mock.calls[1][2]).toEqual(headers);
  });

  it("reads after acceptance and distinguishes an unapplied attempt from selected inputs", async () => {
    // DT-SETTLE: PUT accepted + GET reports old selected inputs -> explicit
    // unapplied result, not Success/Preparing forever. A concurrent later failed
    // attempt must not hide our input if it is still selected. GET failure
    // retains the operation key, so user recovery replays the original command.
    const input = { type: "memory_store" as const, memory_store_id: "m2", access: "read_only" as const };
    const identity = new IdempotencyScope("settle");
    const put = vi.spyOn(api, "put").mockResolvedValue({});
    const get = vi.spyOn(api, "get").mockResolvedValue({ ...ready, revision: 3, unapplied_revision: 3 });
    await expect(addSessionResource("/v1/sessions/s1", ready, input, identity)).rejects.toBeInstanceOf(InputChangeUnapplied);
    get.mockResolvedValue({ ...ready, revision: 5, desired_revision: 4, applied_revision: 4, unapplied_revision: 5, resources: [file, input] });
    expect(await addSessionResource("/v1/sessions/s1", ready, input, identity)).toHaveProperty("revision", 5);
    get.mockRejectedValue(new Error("observation lost"));
    for (let n = 0; n < 2; n++) await expect(addSessionResource("/v1/sessions/s1", ready, input, identity)).rejects.toThrow("observation lost");
    expect(put.mock.calls.at(-1)?.[2]).toEqual(put.mock.calls.at(-2)?.[2]);
  });

  it("observes a lost attach response without re-uploading or deleting the original File", async () => {
    // DT-A: attach fails after root CAS + same exact File/path observed ->
    // accepted; absent/different path -> retain the failure. No rollback may
    // remove resources from a possibly accepted Run.
    const post = vi.spyOn(api, "post").mockRejectedValue(new Error("response lost"));
    const get = vi.spyOn(api, "get").mockResolvedValue(ready);
    const upload = vi.spyOn(api, "upload");
    const del = vi.spyOn(api, "del");
    expect(await attachSessionFile("/v1/sessions/s1", { id: "file-1", filename: "checklist.txt" })).toEqual(ready);
    expect(post).toHaveBeenCalledTimes(1);
    expect(upload).not.toHaveBeenCalled(); expect(del).not.toHaveBeenCalled();
    get.mockResolvedValue({ ...ready, resources: [{ ...file, mount_path: "/another/file" }] });
    await expect(attachSessionFile("/v1/sessions/s1", { id: "file-1", filename: "checklist.txt" })).rejects.toThrow("response lost");
  });

  it("confirms accepted bindings through the canonical read before returning", async () => {
    // DT-A2: POST receipt alone -> not ready evidence; follow with GET. A
    // failed observation remains an error, allowing exact File/path replay.
    vi.spyOn(api, "post").mockResolvedValue({ id: "binding-1" });
    const get = vi.spyOn(api, "get").mockResolvedValue({ ...ready, phase: "applying" });
    expect(await attachSessionFile("/v1/sessions/s1", { id: "file-1", filename: "checklist.txt" })).toHaveProperty("phase", "applying");
    expect(get).toHaveBeenCalledWith("/v1/awaken/sessions/s1/resources");
  });

  it("bounds user filenames and distinguishes refused uploads from ambiguous outcomes", () => {
    // DT-U: file basename with separators -> safe authored mount; empty ->
    // refusal. Network/timeout/5xx -> check existing upload, never automatic
    // re-upload; definite 4xx refusal -> allow correction.
    expect(fileMountPath("../checklist.txt")).toBe("/mnt/files/__checklist.txt");
    expect(() => fileMountPath("")).toThrow();
    for (const error of [new Error("network"), new ApiClientError(503, "unavailable", "unknown"), new ApiClientError(408, "timeout", "unknown")]) expect(uploadOutcomeUnconfirmed(error)).toBe(true);
    expect(uploadOutcomeUnconfirmed(new ApiClientError(400, "invalid", "refused"))).toBe(false);
  });
});


it("removes a Memory through the same complete-manifest CAS while retaining the File", async () => {
  // DT-REMOVE C1 selected File+Memory -> omit only Memory; C2 original
  // revision -> same If-Match; C3 desired omission not observed -> explicit
  // unapplied error. Item File removal retains its original DELETE route.
  const memory = { type: "memory_store" as const, memory_store_id: "m1", access: "read_only" as const };
  const put = vi.spyOn(api, "put").mockResolvedValue({});
  const get = vi.spyOn(api, "get").mockResolvedValue(ready);
  const identity = new IdempotencyScope("remove");
  await removeSessionResource("/v1/sessions/s1", { ...ready, resources: [file, memory] }, memory, identity);
  expect(put.mock.calls[0]?.[1]).toEqual({ resources: [resourceInput(file)] });
  expect(put.mock.calls[0]?.[2]?.["if-match"]).toBe(ready.etag);
  get.mockResolvedValue({ ...ready, resources: [file, memory] });
  await expect(removeSessionResource("/v1/sessions/s1", { ...ready, resources: [file, memory] }, memory, identity)).rejects.toBeInstanceOf(InputChangeUnapplied);
});


it("plans same-name attachments once and keeps the selected retry mount exact", async () => {
  // DT-NAME C1 unused basename -> readable mount; C2 another File already
  // occupies it -> stable File-id hash directory; C3 same File already bound
  // -> original mount. The chosen mount is passed unchanged to every retry;
  // a response loss never authorizes an upload or a new destination.
  const get = vi.spyOn(api, "get").mockResolvedValue({ ...ready, resources: [] });
  expect(await planSessionFileMount("/v1/sessions/s", { id: "image-a", filename: "image.png" })).toBe("/mnt/files/image.png");
  get.mockResolvedValue({ ...ready, resources: [{ ...file, mount_path: "/mnt/files/image.png" }] });
  const mount = await planSessionFileMount("/v1/sessions/s", { id: "image-b", filename: "image.png" });
  expect(mount).toMatch(/^\/mnt\/files\/[0-9a-f]{64}\/image.png$/);
  const selected = { ...ready, resources: [{ ...file, file_id: "image-b", mount_path: mount }] };
  get.mockResolvedValue(selected);
  expect(await planSessionFileMount("/v1/sessions/s", { id: "image-b", filename: "image.png" })).toBe(mount);
  const post = vi.spyOn(api, "post").mockRejectedValue(new Error("lost response"));
  expect(await attachSessionFile("/v1/sessions/s", { id: "image-b", filename: "image.png" }, mount)).toEqual(selected);
  expect(post.mock.calls[0]?.[1]).toEqual({ type: "file", file_id: "image-b", mount_path: mount });
});
