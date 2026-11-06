// @formal surface requirement=resource.files.resource_lifecycle
// @formal reason: Session resource manifest reads and input changes over the existing Session API.
import { text as uiText } from "../i18n";
import { api, IdempotencyScope, type ApiClientError } from "./api/client";
import type { CreateSessionRequest, FileArtifact, MemoryStore, SessionResource } from "./api/types";

/** Awaken's existing manifest observation; Managed resource DTOs stay unchanged. */
export interface SessionResourceObservation {
  etag: string;
  revision: number;
  unapplied_revision?: number;
  desired_revision: number;
  applied_revision: number;
  phase: "active" | "applying";
  resources: SessionResource[];
  inputs: Array<{ binding_id: string; resource_kind: string; target_id: string; mount_path: string; access: "read_only" | "read_write"; configuration_version?: string; instructions?: string }>;
  skills: Array<{ kind: string; skill_id: string; version: number; bundle_sha256: string }>;
  mutations: { files: boolean; replace_manifest: boolean; repository_credentials: boolean };
}
export type SessionResourceInput = NonNullable<CreateSessionRequest["resources"]>[number];

export class InputChangeUnapplied extends Error {
  constructor(readonly observation: SessionResourceObservation) {
    super(uiText("The requested input is not selected. Review the current inputs before trying again."));
  }
}

export const sessionExtensionPath = (base: string, section: string) => `${base.replace(/\/sessions\//, "/awaken/sessions/")}/${section}`;
export const resourceManifestPath = (base: string) => sessionExtensionPath(base, "resources");
export const resourceManifestKey = (base: string) => ["session-resource-manifest", base] as const;

/** Human repository label omits URL credentials, queries and fragments. */
export function repositoryInputName(value: string): string {
  try { const url = new URL(value); return `${url.host}${url.pathname.replace(/\.git$/, "")}`; }
  catch { return uiText("Code repository"); }
}

export function sessionInputName(resource: SessionResource, files: readonly FileArtifact[], memories: readonly MemoryStore[]): string {
  if (resource.type === "file") return files.find(file => file.id === resource.file_id)?.filename ?? uiText("File name unavailable");
  if (resource.type === "memory_store") return memories.find(store => store.id === resource.memory_store_id)?.name || uiText("Memory store unavailable");
  return repositoryInputName(resource.url);
}

export function sessionResourceAccess(resource: { type: SessionResource["type"]; access?: "read_write" | "read_only" | null }) {
  if (resource.type === "file") return "read_only";
  return resource.type === "memory_store" ? resource.access ?? undefined : undefined;
}

/** Applied-state display only. The existing Run boundary owns preparation and admission. */
export function resourceInputsReady(view: SessionResourceObservation): boolean {
  return view.phase === "active" && Number.isSafeInteger(view.desired_revision)
    && view.desired_revision >= 0 && view.desired_revision === view.applied_revision;
}

/** Preserve every existing binding when adding one input to a complete manifest. */
export function resourceInput(resource: SessionResource): SessionResourceInput {
  switch (resource.type) {
    case "file": return { type: "file", file_id: resource.file_id, mount_path: resource.mount_path };
    case "memory_store": return {
      type: "memory_store", memory_store_id: resource.memory_store_id,
      ...(resource.access ? { access: resource.access } : {}),
      ...(resource.instructions ? { instructions: resource.instructions } : {}),
    };
    case "github_repository": return {
      type: "github_repository", url: resource.url, mount_path: resource.mount_path,
      ...(resource.checkout ? { checkout: resource.checkout } : {}),
    };
  }
}

export function fileMountPath(filename: string): string {
  // A basename only. File identity is server-owned; the path is an authored hint.
  const name = filename.replace(/[\/\\\x00-\x1f]/g, "_").replace(/^\.+/, "_");
  if (!name.trim()) throw new Error("Choose a file with a name.");
  return `/mnt/files/${name}`;
}

/** Plan an authored mount ONCE before the first item command. Repeated image.png
 * pastes keep distinct immutable File ids without a changed-payload retry. */
export async function planSessionFileMount(base: string, file: Pick<FileArtifact, "id" | "filename">): Promise<string> {
  const view = await api.get<SessionResourceObservation>(resourceManifestPath(base));
  const retained = view.resources.find(resource => resource.type === "file" && resource.file_id === file.id);
  if (retained) return retained.mount_path!;
  const mount = fileMountPath(file.filename);
  if (!view.resources.some(resource => resource.mount_path === mount)) return mount;
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(file.id));
  const folder = Array.from(new Uint8Array(digest)).map(byte => byte.toString(16).padStart(2, "0")).join("");
  return `/mnt/files/${folder}/${mount.slice("/mnt/files/".length)}`;
}

/** An exact File+path replay uses the server's existing convergent item command. */
export async function attachSessionFile(base: string, file: Pick<FileArtifact, "id" | "filename">, mount = fileMountPath(file.filename)): Promise<SessionResourceObservation> {
  try {
    await api.post(`${base}/resources`, { type: "file", file_id: file.id, mount_path: mount });
  } catch (error) {
    // A response can be lost after root CAS. Observe that same identity before
    // offering a retry; never delete the file or allocate another upload here.
    const observed = await api.get<SessionResourceObservation>(resourceManifestPath(base)).catch(() => undefined);
    if (observed?.resources.some((input) => input.type === "file" && input.file_id === file.id && input.mount_path === mount)) return observed;
    throw error;
  }
  return api.get<SessionResourceObservation>(resourceManifestPath(base));
}

function selectedInput(view: SessionResourceObservation, input: SessionResourceInput): boolean {
  return view.resources.some((resource) => {
    if (input.type === "file") return resource.type === "file" && resource.file_id === input.file_id
      && (!input.mount_path || resource.mount_path === input.mount_path);
    if (input.type === "memory_store") return resource.type === "memory_store" && resource.memory_store_id === input.memory_store_id
      && (!input.access || resource.access === input.access)
      && (!input.instructions || resource.instructions === input.instructions);
    return resource.type === "github_repository" && resource.url === input.url
      && (!input.checkout || JSON.stringify(resource.checkout) === JSON.stringify(input.checkout));
  });
}

async function replaceInputs(base: string, view: SessionResourceObservation, resources: SessionResourceInput[], identity: IdempotencyScope, selected: (view: SessionResourceObservation) => boolean) {
  const body = { resources };
  await api.put(resourceManifestPath(base), body, { ...identity.headersFor(body), "if-match": view.etag });
  const observed = await api.get<SessionResourceObservation>(resourceManifestPath(base));
  identity.complete();
  if (!selected(observed)) throw new InputChangeUnapplied(observed);
  return observed;
}

export async function addSessionResource(base: string, view: SessionResourceObservation, input: SessionResourceInput, identity: IdempotencyScope): Promise<SessionResourceObservation> {
  if (selectedInput(view, input)) return view;
  return replaceInputs(base, view, [...view.resources.map(resourceInput), input], identity, observed => selectedInput(observed, input));
}

export async function removeSessionResource(base: string, view: SessionResourceObservation, resource: SessionResource, identity: IdempotencyScope): Promise<SessionResourceObservation> {
  const present = (view: SessionResourceObservation) => view.resources.some(input => JSON.stringify(resourceInput(input)) === JSON.stringify(resourceInput(resource)));
  if (resource.type !== "file") return replaceInputs(base, view, view.resources.filter(input => JSON.stringify(resourceInput(input)) !== JSON.stringify(resourceInput(resource))).map(resourceInput), identity, observed => !present(observed));
  try { await api.del(`${base}/resources/${encodeURIComponent(resource.id)}`); }
  catch (cause) {
    const observed = await api.get<SessionResourceObservation>(resourceManifestPath(base)).catch(() => undefined);
    if (observed && !present(observed)) return observed;
    throw cause;
  }
  return api.get<SessionResourceObservation>(resourceManifestPath(base));
}

export function uploadOutcomeUnconfirmed(error: unknown): boolean {
  const status = (error as ApiClientError | undefined)?.status;
  return typeof status !== "number" || status >= 500 || status === 408;
}
