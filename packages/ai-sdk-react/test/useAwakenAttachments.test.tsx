import { createClientTokenProvider } from "@awaken/client-auth";
import { act } from "react";
import { describe, expect, it, vi } from "vitest";
import {
  matchesAcceptList,
  useAwakenAttachments,
  type AwakenAttachmentPart,
} from "../src/index.js";
import { renderHook, waitFor } from "./helpers/react-harness.js";

function makeProvider(options: {
  readonly grantAttachments: boolean;
  readonly onDelete?: (url: string) => void;
}) {
  const clockMs = Date.parse("2030-01-01T00:00:00Z");
  let seq = 0;

  return createClientTokenProvider({
    tokenEndpoint: "https://app.test/api/token",
    awakenBaseUrl: "https://awaken.test",
    externalThreadId: "chat_att",
    now: () => clockMs,
    fetch: async (url, init) => {
      const href = String(url);
      if (href === "https://app.test/api/token") {
        return new Response(
          JSON.stringify({
            access_token: "aat_att_1", // awaken-allow(secret): synthetic unit test token
            expires_at: new Date(clockMs + 300_000).toISOString(),
            external_thread_id: "chat_att",
            protocols: ["ai-sdk"],
            operations: options.grantAttachments
              ? ["thread.run", "thread.messages.read", "thread.attachments.upload"]
              : ["thread.run", "thread.messages.read"],
            endpoints: {
              ai_sdk: "/v1/ai-sdk/threads/chat_att/runs",
              ...(options.grantAttachments
                ? { attachments: "/v1/client/threads/chat_att/attachments" }
                : {}),
            },
          }),
          { status: 200 },
        );
      }
      if (init?.method === "POST") {
        seq += 1;
        const form = init.body as FormData;
        const file = form.get("file") as File;
        const delivery = file.type.startsWith("image/")
          ? "image"
          : file.type === "application/pdf"
            ? "document"
            : "mounted";
        return new Response(
          JSON.stringify({
            file_id: `file_${String(seq).padStart(32, "0")}`,
            resource_id: `res_${seq}`,
            mount_path: `/mnt/session/uploads/${file.name}`,
            media_type: file.type || "application/octet-stream",
            filename: file.name,
            delivery,
          }),
          { status: 201, headers: { "content-type": "application/json" } },
        );
      }
      if (init?.method === "DELETE") {
        options.onDelete?.(href);
        return new Response(null, { status: 204 });
      }
      return new Response("unexpected", { status: 405 });
    },
  });
}

describe("useAwakenAttachments", () => {
  it("matchesAcceptList validates exact MIME, wildcard MIME, and extensions", () => {
    expect(matchesAcceptList({ name: "a.png", type: "image/png" }, ["image/*"])).toBe(true);
    expect(matchesAcceptList({ name: "a.csv", type: "text/csv" }, [".csv"])).toBe(true);
    expect(
      matchesAcceptList({ name: "a.exe", type: "application/octet-stream" }, [
        "image/*",
        "application/pdf",
      ]),
    ).toBe(false);
  });

  it("uploads via @awaken/client-auth, emits data-awaken-file parts, and rolls back automatically on send failure", async () => {
    const deletedUrls: string[] = [];
    const provider = makeProvider({
      grantAttachments: true,
      onDelete: (url) => deletedUrls.push(url),
    });

    const hook = await renderHook(() =>
      useAwakenAttachments({
        provider,
        accept: ["image/*", ".csv"],
        maxFileSizeBytes: 1024,
      }),
    );

    await waitFor(() => {
      expect(hook.result.current.hasUploadEndpoint).toBe(true);
    });

    const csvFile = new File(["a,b\n1,2\n"], "metrics.csv", { type: "text/csv" });
    const badFile = new File(["x".repeat(2048)], "huge.csv", { type: "text/csv" });

    act(() => {
      hook.result.current.enqueue([badFile]);
    });
    expect(hook.result.current.items[0]?.status).toBe("error");
    await act(async () => {
      await hook.result.current.remove(hook.result.current.items[0]!.id);
    });

    act(() => {
      hook.result.current.enqueue([csvFile]);
    });
    expect(hook.result.current.items).toHaveLength(1);

    // Failure during send must roll back the uploaded attachment via DELETE and keep item queued for retry
    let capturedParts: readonly AwakenAttachmentPart[] = [];
    await act(async () => {
      await expect(
        hook.result.current.sendWithAttachments(async (parts) => {
          capturedParts = parts;
          throw new Error("network down");
        }),
      ).rejects.toThrow(/network down/);
    });

    expect(capturedParts).toEqual([
      {
        type: "data-awaken-file",
        data: {
          object: "awaken.file_reference",
          fileRef: "file_00000000000000000000000000000001",
          kind: "mounted",
          mountPath: "/mnt/session/uploads/metrics.csv",
          filename: "metrics.csv",
        },
      },
    ]);
    expect(deletedUrls).toEqual([
      "https://awaken.test/v1/client/threads/chat_att/attachments/res_1",
    ]);
    expect(hook.result.current.items).toHaveLength(1);
    expect(hook.result.current.items[0]?.status).toBe("queued");

    // Retrying send succeeds and clears queue
    await act(async () => {
      const res = await hook.result.current.sendWithAttachments(async (parts) => {
        expect(parts).toHaveLength(1);
        return "sent-ok";
      });
      expect(res).toBe("sent-ok");
    });
    expect(hook.result.current.items).toHaveLength(0);

    await hook.unmount();
  });

  it("falls back to base64 FileUIPart for small images when no upload endpoint is granted and rejects non-images", async () => {
    const provider = makeProvider({ grantAttachments: false });
    const hook = await renderHook(() =>
      useAwakenAttachments({
        provider,
        inlineImageMaxBytes: 512,
      }),
    );

    const png = new File([new Uint8Array([137, 80, 78, 71])], "tiny.png", {
      type: "image/png",
    });
    act(() => {
      hook.result.current.enqueue([png]);
    });

    let emitted: readonly AwakenAttachmentPart[] = [];
    await act(async () => {
      await hook.result.current.sendWithAttachments(async (parts) => {
        emitted = parts;
      });
    });

    expect(emitted).toHaveLength(1);
    expect(emitted[0]).toMatchObject({
      type: "file",
      mediaType: "image/png",
      filename: "tiny.png",
    });
    expect(
      (emitted[0] as { url: string }).url.startsWith("data:image/png;base64,"),
    ).toBe(true);

    // Non-image file without an attachment endpoint fails cleanly
    const csv = new File(["a,b"], "sheet.csv", { type: "text/csv" });
    act(() => {
      hook.result.current.enqueue([csv]);
    });
    await act(async () => {
      await expect(hook.result.current.prepareForSend()).rejects.toThrow(
        /No attachment upload endpoint/,
      );
    });

    await hook.unmount();
  });

  it("supports optional dictation mode via transcribe(blob)", async () => {
    const onTranscribed = vi.fn();
    const hook = await renderHook(() =>
      useAwakenAttachments({
        transcribe: async (blob, opts) => {
          expect(blob.size).toBeGreaterThan(0);
          expect(opts?.language).toBe("en");
          return "Create a nightly deployment";
        },
        onTranscribed,
      }),
    );

    const audio = new Blob(["fake-webm"], { type: "audio/webm" });
    let text = "";
    await act(async () => {
      text = await hook.result.current.transcribe(audio, { language: "en" });
    });

    expect(text).toBe("Create a nightly deployment");
    expect(onTranscribed).toHaveBeenCalledWith("Create a nightly deployment");
    expect(hook.result.current.isTranscribing).toBe(false);
    expect(hook.result.current.transcriptionError).toBeUndefined();

    await hook.unmount();
  });
});
