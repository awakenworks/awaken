import {
  deleteThreadAttachment,
  uploadThreadAttachment,
  type ClientTokenProvider,
  type ThreadAttachmentDelivery,
  type ThreadAttachmentReceipt,
} from "@awaken/client-auth";
import type { FileUIPart } from "ai";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { formatAwakenFilePart } from "./messages.js";
import type { AwakenFileDataUIPart } from "./schemas.js";

export type AwakenAttachmentPart = AwakenFileDataUIPart | FileUIPart;

export type QueuedAttachmentStatus = "queued" | "uploading" | "ready" | "error";

export interface QueuedAttachment {
  readonly id: string;
  readonly file: File;
  readonly filename: string;
  readonly mediaType: string;
  readonly size: number;
  readonly status: QueuedAttachmentStatus;
  readonly error?: string;
  readonly receipt?: ThreadAttachmentReceipt;
  readonly dataUrl?: string;
  readonly delivery?: ThreadAttachmentDelivery;
}

export interface CustomAttachmentUploadOptions {
  readonly mountPath?: string;
  readonly idempotencyKey: string;
  readonly signal?: AbortSignal;
}

export interface TranscribeAudioOptions {
  readonly filename?: string;
  readonly language?: string;
  readonly signal?: AbortSignal;
}

export interface UseAwakenAttachmentsOptions {
  /** Optional `@awaken/client-auth` provider for `POST/DELETE /v1/client/threads/:tid/attachments`. */
  readonly provider?: ClientTokenProvider;
  /** Optional custom uploader (e.g. product BFF upload + mount). Overrides `provider` upload. */
  readonly upload?: (
    file: File,
    options: CustomAttachmentUploadOptions,
  ) => Promise<ThreadAttachmentReceipt>;
  /** Optional custom rollback deleter paired with `upload`. */
  readonly rollback?: (
    resourceId: string,
    options?: { readonly signal?: AbortSignal },
  ) => Promise<void>;
  /** Optional accept rules (exact MIME, `type/*`, or `.ext`). */
  readonly accept?: readonly string[];
  /** Maximum file size in bytes (default: 25 MiB). */
  readonly maxFileSizeBytes?: number;
  /** Maximum concurrent queued files (default: 10). */
  readonly maxFiles?: number;
  /**
   * Maximum size in bytes for native base64 `FileUIPart` image fallback when no
   * attachment upload endpoint is available (default: 4 MiB).
   */
  readonly inlineImageMaxBytes?: number;
  /** Optional dictation transcriber converting recorded audio blobs to composer text. */
  readonly transcribe?: (
    blob: Blob,
    options?: TranscribeAudioOptions,
  ) => Promise<string>;
  /** Optional callback invoked whenever dictation transcription returns text. */
  readonly onTranscribed?: (text: string) => void;
  /** Optional error callback for validation, upload, or transcription failures. */
  readonly onError?: (error: Error) => void;
}

export interface PreparedAttachmentsBatch {
  readonly parts: readonly AwakenAttachmentPart[];
  readonly receipts: readonly ThreadAttachmentReceipt[];
  readonly rollback: () => Promise<void>;
}

export interface UseAwakenAttachmentsResult {
  readonly items: readonly QueuedAttachment[];
  readonly isUploading: boolean;
  readonly isTranscribing: boolean;
  readonly transcriptionError: Error | undefined;
  /** Whether a server upload path is available (custom uploader or granted `endpoints.attachments`). */
  readonly hasUploadEndpoint: boolean;
  /** Enqueue files after MIME / size / count validation. Returns the added queue items. */
  readonly enqueue: (files: FileList | readonly File[]) => readonly QueuedAttachment[];
  /** Remove an item from the queue and roll back its server resource if already uploaded. */
  readonly remove: (id: string) => Promise<void>;
  /** Upload/prepare all queued items into ready AI SDK parts without clearing the queue. */
  readonly prepareForSend: (options?: {
    readonly signal?: AbortSignal;
  }) => Promise<PreparedAttachmentsBatch>;
  /**
   * Prepare attachments, invoke `send(parts)`, clear queue on success, and
   * automatically roll back uploaded server attachments if `send` throws.
   */
  readonly sendWithAttachments: <T>(
    send: (parts: readonly AwakenAttachmentPart[]) => Promise<T>,
    options?: { readonly signal?: AbortSignal },
  ) => Promise<T>;
  /** Clear queued items (optionally rolling back already-uploaded receipts, default: `false`). */
  readonly clear: (options?: { readonly rollback?: boolean }) => Promise<void>;
  /** Dictation helper: transcribe an audio blob via `options.transcribe`. */
  readonly transcribe: (
    blob: Blob,
    options?: TranscribeAudioOptions,
  ) => Promise<string>;
}

const DEFAULT_MAX_FILE_SIZE_BYTES = 25 * 1024 * 1024;
const DEFAULT_MAX_FILES = 10;
const DEFAULT_INLINE_IMAGE_MAX_BYTES = 4 * 1024 * 1024;

let attachmentSeq = 0;
function nextAttachmentId(): string {
  attachmentSeq += 1;
  return `att_${Date.now().toString(36)}_${attachmentSeq}`;
}

/** Check whether a File matches a list of accept patterns (`image/*`, `.csv`, `application/pdf`). */
export function matchesAcceptList(
  file: Pick<File, "name" | "type">,
  accept?: readonly string[],
): boolean {
  if (!accept || accept.length === 0) return true;
  const mime = (file.type || "").toLowerCase();
  const filename = (file.name || "").toLowerCase();
  return accept.some((rawRule) => {
    const rule = rawRule.trim().toLowerCase();
    if (!rule || rule === "*" || rule === "*/*") return true;
    if (rule.startsWith(".")) {
      return filename.endsWith(rule);
    }
    if (rule.endsWith("/*")) {
      const prefix = rule.slice(0, -1);
      return mime.startsWith(prefix);
    }
    return mime === rule;
  });
}

async function blobToDataUrl(blob: Blob): Promise<string> {
  if (typeof FileReader !== "undefined") {
    return new Promise<string>((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => {
        if (typeof reader.result === "string") {
          resolve(reader.result);
        } else {
          reject(new Error("Failed to read file as base64 data URL"));
        }
      };
      reader.onerror = () => {
        reject(reader.error ?? new Error("Failed to read file as base64 data URL"));
      };
      reader.readAsDataURL(blob);
    });
  }
  const buffer = await blob.arrayBuffer();
  const bytes = new Uint8Array(buffer);
  let binary = "";
  for (const byte of bytes) {
    binary += String.fromCharCode(byte);
  }
  const base64 = globalThis.btoa(binary);
  const mime = blob.type || "application/octet-stream";
  return `data:${mime};base64,${base64}`;
}

function itemToPart(item: QueuedAttachment): AwakenAttachmentPart | undefined {
  if (item.receipt) {
    return formatAwakenFilePart(item.receipt);
  }
  if (item.dataUrl) {
    return {
      type: "file",
      mediaType: item.mediaType || "application/octet-stream",
      filename: item.filename,
      url: item.dataUrl,
    };
  }
  return undefined;
}

/**
 * Orchestrates multimodal file/image/audio attachments for Awaken AI SDK chats:
 * - Validates MIME types, file size, and queue limits
 * - Uploads via `@awaken/client-auth` `uploadThreadAttachment` (or custom uploader)
 * - Rolls back uploaded resources via `deleteThreadAttachment` on removal or send failure
 * - Falls back to native base64 `FileUIPart` for small images when no upload endpoint exists
 * - Supports optional audio dictation via `transcribe(blob)`
 */
export function useAwakenAttachments(
  options: UseAwakenAttachmentsOptions = {},
): UseAwakenAttachmentsResult {
  const {
    provider,
    upload,
    rollback: customRollback,
    accept,
    maxFileSizeBytes = DEFAULT_MAX_FILE_SIZE_BYTES,
    maxFiles = DEFAULT_MAX_FILES,
    inlineImageMaxBytes = DEFAULT_INLINE_IMAGE_MAX_BYTES,
    transcribe: transcribeFn,
    onTranscribed,
    onError,
  } = options;

  const [items, setItems] = useState<readonly QueuedAttachment[]>([]);
  const [providerHasAttachments, setProviderHasAttachments] = useState(false);
  const [isTranscribing, setIsTranscribing] = useState(false);
  const [transcriptionError, setTranscriptionError] = useState<
    Error | undefined
  >(undefined);

  const itemsRef = useRef(items);
  const onErrorRef = useRef(onError);
  const onTranscribedRef = useRef(onTranscribed);
  useLayoutEffect(() => {
    itemsRef.current = items;
    onErrorRef.current = onError;
    onTranscribedRef.current = onTranscribed;
  });

  useEffect(() => {
    if (!provider || upload) {
      setProviderHasAttachments(false);
      return;
    }
    let cancelled = false;
    void provider
      .getGrant()
      .then((grant) => {
        if (!cancelled) {
          setProviderHasAttachments(Boolean(grant.endpoints.attachments));
        }
      })
      .catch(() => {
        if (!cancelled) {
          setProviderHasAttachments(false);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [provider, upload]);

  const hasUploadEndpoint = Boolean(upload) || providerHasAttachments;

  const rollbackResource = useCallback(
    async (resourceId: string, signal?: AbortSignal): Promise<void> => {
      if (customRollback) {
        await customRollback(
          resourceId,
          signal === undefined ? undefined : { signal },
        );
        return;
      }
      if (provider) {
        await deleteThreadAttachment(
          provider,
          resourceId,
          signal === undefined ? undefined : { signal },
        );
      }
    },
    [customRollback, provider],
  );

  const enqueue = useCallback(
    (incoming: FileList | readonly File[]): readonly QueuedAttachment[] => {
      const files = Array.from(incoming);
      const added: QueuedAttachment[] = [];
      let currentCount = itemsRef.current.length;

      for (const file of files) {
        const id = nextAttachmentId();
        const mediaType = file.type || "application/octet-stream";
        let error: string | undefined;

        if (currentCount >= maxFiles) {
          error = `Maximum of ${maxFiles} attachments exceeded`;
        } else if (!matchesAcceptList(file, accept)) {
          error = `Unsupported file type: ${file.type || file.name}`;
        } else if (file.size > maxFileSizeBytes) {
          error = `File exceeds maximum size of ${maxFileSizeBytes} bytes`;
        }

        if (error) {
          const failedItem: QueuedAttachment = {
            id,
            file,
            filename: file.name || "attachment",
            mediaType,
            size: file.size,
            status: "error",
            error,
          };
          added.push(failedItem);
          onErrorRef.current?.(new Error(error));
        } else {
          currentCount += 1;
          added.push({
            id,
            file,
            filename: file.name || "attachment",
            mediaType,
            size: file.size,
            status: "queued",
          });
        }
      }

      if (added.length > 0) {
        const next = [...itemsRef.current, ...added];
        itemsRef.current = next;
        setItems(next);
      }
      return added;
    },
    [accept, maxFileSizeBytes, maxFiles],
  );

  const updateItem = useCallback(
    (
      id: string,
      updater: (item: QueuedAttachment) => QueuedAttachment,
    ): void => {
      const next = itemsRef.current.map((item) =>
        item.id === id ? updater(item) : item,
      );
      itemsRef.current = next;
      setItems(next);
    },
    [],
  );

  const remove = useCallback(
    async (id: string): Promise<void> => {
      const target = itemsRef.current.find((item) => item.id === id);
      const next = itemsRef.current.filter((item) => item.id !== id);
      itemsRef.current = next;
      setItems(next);
      if (target?.receipt) {
        await rollbackResource(target.receipt.resource_id).catch(() => undefined);
      }
    },
    [rollbackResource],
  );

  const clear = useCallback(
    async (clearOptions?: { readonly rollback?: boolean }): Promise<void> => {
      const snapshot = itemsRef.current;
      itemsRef.current = [];
      setItems([]);
      if (clearOptions?.rollback) {
        await Promise.all(
          snapshot
            .filter((item) => item.receipt !== undefined)
            .map((item) =>
              rollbackResource(item.receipt!.resource_id).catch(() => undefined),
            ),
        );
      }
    },
    [rollbackResource],
  );

  const prepareForSend = useCallback(
    async (prepareOptions?: {
      readonly signal?: AbortSignal;
    }): Promise<PreparedAttachmentsBatch> => {
      const signal = prepareOptions?.signal;
      const snapshot = itemsRef.current;
      const invalid = snapshot.find((item) => item.status === "error");
      if (invalid) {
        throw new Error(invalid.error ?? `Attachment "${invalid.filename}" is invalid`);
      }

      let serverUploadAvailable = Boolean(upload);
      if (!serverUploadAvailable && provider) {
        const grant = await provider.getGrant(
          signal === undefined ? undefined : { signal },
        );
        serverUploadAvailable = Boolean(grant.endpoints.attachments);
        setProviderHasAttachments(serverUploadAvailable);
      }

      const parts: AwakenAttachmentPart[] = [];
      const newlyUploadedReceipts: ThreadAttachmentReceipt[] = [];
      const allReceipts: ThreadAttachmentReceipt[] = [];

      const rollbackNewlyUploaded = async (): Promise<void> => {
        await Promise.all(
          newlyUploadedReceipts.map((receipt) =>
            rollbackResource(receipt.resource_id).catch(() => undefined),
          ),
        );
      };

      try {
        for (const item of snapshot) {
          signal?.throwIfAborted();

          const existingPart = itemToPart(item);
          if (item.status === "ready" && existingPart) {
            parts.push(existingPart);
            if (item.receipt) {
              allReceipts.push(item.receipt);
            }
            continue;
          }

          updateItem(item.id, (current) => ({
            ...current,
            status: "uploading",
          }));

          if (serverUploadAvailable) {
            const receipt = upload
              ? await upload(item.file, {
                  idempotencyKey: item.id,
                  ...(signal === undefined ? {} : { signal }),
                })
              : await uploadThreadAttachment(provider!, item.file, {
                  idempotencyKey: item.id,
                  ...(signal === undefined ? {} : { signal }),
                });
            newlyUploadedReceipts.push(receipt);
            allReceipts.push(receipt);
            updateItem(item.id, (current) => ({
              ...current,
              status: "ready",
              receipt,
              delivery: receipt.delivery,
            }));
            parts.push(formatAwakenFilePart(receipt));
          } else {
            const isInlineImage =
              item.mediaType.startsWith("image/") &&
              item.size <= inlineImageMaxBytes;
            if (!isInlineImage) {
              const reason = item.mediaType.startsWith("image/")
                ? `Image exceeds inline fallback limit of ${inlineImageMaxBytes} bytes and no attachment upload endpoint is configured`
                : `No attachment upload endpoint is configured for "${item.filename}"`;
              updateItem(item.id, (current) => ({
                ...current,
                status: "error",
                error: reason,
              }));
              throw new Error(reason);
            }
            const dataUrl = await blobToDataUrl(item.file);
            updateItem(item.id, (current) => ({
              ...current,
              status: "ready",
              dataUrl,
              delivery: "image",
            }));
            parts.push({
              type: "file",
              mediaType: item.mediaType,
              filename: item.filename,
              url: dataUrl,
            });
          }
        }
      } catch (err: unknown) {
        await rollbackNewlyUploaded();
        const error = err instanceof Error ? err : new Error(String(err));
        onErrorRef.current?.(error);
        throw error;
      }

      const rollbackBatch = async (): Promise<void> => {
        await Promise.all(
          allReceipts.map((receipt) =>
            rollbackResource(receipt.resource_id).catch(() => undefined),
          ),
        );
        // Reset uploaded items back to queued so the user can retry cleanly.
        const rolledIds = new Set(allReceipts.map((r) => r.resource_id));
        const next = itemsRef.current.map((item) => {
          if (!item.receipt || !rolledIds.has(item.receipt.resource_id)) {
            return item;
          }
          return {
            id: item.id,
            file: item.file,
            filename: item.filename,
            mediaType: item.mediaType,
            size: item.size,
            status: "queued" as const,
          };
        });
        itemsRef.current = next;
        setItems(next);
      };

      return {
        parts,
        receipts: allReceipts,
        rollback: rollbackBatch,
      };
    },
    [inlineImageMaxBytes, provider, rollbackResource, updateItem, upload],
  );

  const sendWithAttachments = useCallback(
    async <T,>(
      send: (parts: readonly AwakenAttachmentPart[]) => Promise<T>,
      sendOptions?: { readonly signal?: AbortSignal },
    ): Promise<T> => {
      const batch = await prepareForSend(sendOptions);
      try {
        const result = await send(batch.parts);
        await clear({ rollback: false });
        return result;
      } catch (err: unknown) {
        await batch.rollback();
        throw err;
      }
    },
    [clear, prepareForSend],
  );

  const transcribe = useCallback(
    async (
      blob: Blob,
      transcribeOptions?: TranscribeAudioOptions,
    ): Promise<string> => {
      if (!transcribeFn) {
        throw new Error("Transcription handler is not configured");
      }
      setIsTranscribing(true);
      setTranscriptionError(undefined);
      try {
        const text = await transcribeFn(blob, transcribeOptions);
        onTranscribedRef.current?.(text);
        return text;
      } catch (err: unknown) {
        const error = err instanceof Error ? err : new Error(String(err));
        setTranscriptionError(error);
        onErrorRef.current?.(error);
        throw error;
      } finally {
        setIsTranscribing(false);
      }
    },
    [transcribeFn],
  );

  const isUploading = useMemo(
    () => items.some((item) => item.status === "uploading"),
    [items],
  );

  return {
    items,
    isUploading,
    isTranscribing,
    transcriptionError,
    hasUploadEndpoint,
    enqueue,
    remove,
    prepareForSend,
    sendWithAttachments,
    clear,
    transcribe,
  };
}
