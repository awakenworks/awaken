// Protocol-neutral thread attachment upload & rollback helpers over
// `@awaken/client-auth` destination-confined `authorizedFetch`.

import type { ClientTokenGrant, ClientTokenProvider } from "./index.js";

export type ThreadAttachmentDelivery = "image" | "document" | "mounted";

export interface ThreadAttachmentReceipt {
  readonly file_id: string;
  readonly resource_id: string;
  readonly mount_path: string;
  readonly media_type: string;
  readonly filename: string;
  readonly delivery: ThreadAttachmentDelivery;
}

export interface UploadThreadAttachmentOptions {
  readonly mountPath?: string;
  readonly filename?: string;
  readonly idempotencyKey?: string;
  readonly signal?: AbortSignal;
}

export interface DeleteThreadAttachmentOptions {
  readonly signal?: AbortSignal;
}

export type AttachmentProviderLike = Pick<
  ClientTokenProvider,
  "getGrant" | "authorizedFetch"
> &
  Partial<Pick<ClientTokenProvider, "attachmentsUrl" | "aiSdkUrl" | "agUiUrl">>;

const VALID_DELIVERIES = new Set<string>(["image", "document", "mounted"]);

function isNonEmptyString(value: unknown): value is string {
  return typeof value === "string" && value.trim().length > 0;
}

function validateReceipt(value: unknown): ThreadAttachmentReceipt {
  if (typeof value !== "object" || value === null) {
    throw new Error("Attachment upload returned an invalid receipt payload");
  }
  const obj = value as Record<string, unknown>;
  const fileId = obj["file_id"];
  const resourceId = obj["resource_id"];
  const mountPath = obj["mount_path"];
  const mediaType = obj["media_type"];
  const filename = obj["filename"];
  const delivery = obj["delivery"];

  if (
    !isNonEmptyString(fileId) ||
    !isNonEmptyString(resourceId) ||
    !isNonEmptyString(mountPath) ||
    !isNonEmptyString(mediaType) ||
    !isNonEmptyString(filename) ||
    typeof delivery !== "string" ||
    !VALID_DELIVERIES.has(delivery)
  ) {
    throw new Error("Attachment upload returned an incomplete receipt");
  }

  return {
    file_id: fileId,
    resource_id: resourceId,
    mount_path: mountPath,
    media_type: mediaType,
    filename,
    delivery: delivery as ThreadAttachmentDelivery,
  };
}

function deriveBaseHref(fullUrl: string, endpointPath: string): string | undefined {
  if (fullUrl.endsWith(endpointPath)) {
    return fullUrl.slice(0, fullUrl.length - endpointPath.length);
  }
  return undefined;
}

async function resolveAttachmentsEndpointUrl(
  provider: AttachmentProviderLike,
  signal?: AbortSignal,
): Promise<string> {
  const grant: ClientTokenGrant = await provider.getGrant(
    signal === undefined ? undefined : { signal },
  );
  const endpointPath = grant.endpoints.attachments;
  if (!endpointPath) {
    throw new Error("Client token does not grant attachments access");
  }

  if (typeof provider.attachmentsUrl === "function") {
    return provider.attachmentsUrl();
  }

  if (grant.endpoints.ai_sdk && typeof provider.aiSdkUrl === "function") {
    const baseHref = deriveBaseHref(await provider.aiSdkUrl(), grant.endpoints.ai_sdk);
    if (baseHref !== undefined) {
      return `${baseHref}${endpointPath}`;
    }
  }
  if (grant.endpoints.ag_ui && typeof provider.agUiUrl === "function") {
    const baseHref = deriveBaseHref(await provider.agUiUrl(), grant.endpoints.ag_ui);
    if (baseHref !== undefined) {
      return `${baseHref}${endpointPath}`;
    }
  }
  return endpointPath;
}

function resolveFilename(file: Blob, explicitFilename?: string): string {
  if (explicitFilename?.trim()) {
    return explicitFilename.trim();
  }
  if (typeof File !== "undefined" && file instanceof File && file.name.trim()) {
    return file.name.trim();
  }
  return "attachment";
}

/**
 * Upload a file to the thread's protocol-neutral attachments endpoint
 * (`POST /v1/client/threads/:tid/attachments`) using the provider's
 * allowlist-confined `authorizedFetch`.
 */
export async function uploadThreadAttachment(
  provider: AttachmentProviderLike,
  file: Blob,
  options?: UploadThreadAttachmentOptions,
): Promise<ThreadAttachmentReceipt> {
  options?.signal?.throwIfAborted();
  if (!(file instanceof Blob)) {
    throw new Error("Attachment upload requires a Blob or File");
  }

  const url = await resolveAttachmentsEndpointUrl(provider, options?.signal);
  const form = new FormData();
  form.append("file", file, resolveFilename(file, options?.filename));

  const mountPath = options?.mountPath?.trim();
  if (mountPath) {
    form.append("mount_path", mountPath);
  }

  const headers = new Headers();
  const idempotencyKey = options?.idempotencyKey?.trim();
  if (idempotencyKey) {
    headers.set("Idempotency-Key", idempotencyKey);
  }

  const response = await provider.authorizedFetch(url, {
    method: "POST",
    body: form,
    headers,
    ...(options?.signal === undefined ? {} : { signal: options.signal }),
  });

  if (!response.ok) {
    if (response.body) {
      await response.body.cancel().catch(() => undefined);
    }
    throw new Error(`Attachment upload failed (HTTP ${response.status})`);
  }

  const payload: unknown = await response.json().catch(() => undefined);
  return validateReceipt(payload);
}

/**
 * Roll back a previously uploaded thread attachment
 * (`DELETE /v1/client/threads/:tid/attachments/:resourceId`) using the
 * provider's allowlist-confined `authorizedFetch`.
 */
export async function deleteThreadAttachment(
  provider: AttachmentProviderLike,
  resourceId: string,
  options?: DeleteThreadAttachmentOptions,
): Promise<void> {
  options?.signal?.throwIfAborted();
  const trimmedResourceId = resourceId.trim();
  if (!trimmedResourceId) {
    throw new Error("resourceId must not be empty");
  }

  const baseUrl = await resolveAttachmentsEndpointUrl(provider, options?.signal);
  const url = `${baseUrl.replace(/\/+$/, "")}/${encodeURIComponent(trimmedResourceId)}`;

  const response = await provider.authorizedFetch(url, {
    method: "DELETE",
    ...(options?.signal === undefined ? {} : { signal: options.signal }),
  });

  if (!response.ok) {
    if (response.body) {
      await response.body.cancel().catch(() => undefined);
    }
    throw new Error(`Attachment delete failed (HTTP ${response.status})`);
  }

  if (response.body) {
    await response.body.cancel().catch(() => undefined);
  }
}
