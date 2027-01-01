import { describe, expect, it } from "vitest";
import type { ManagedModel, Session } from "./api/types";
import {
  dreamBaseModelId,
  eligibleDreamSessions,
  isDreamTerminal,
  isRemoteDreamModel,
  parseModelRef,
  readyDreamModels,
  selectPreferredDreamModel,
  toBaseModelId,
} from "./dreams";

describe("Dream UI decisions", () => {
  it("offers only supported models that are active in the workspace catalog", () => {
    const executable = [
      { id: "claude-sonnet-5", display_name: "Claude Sonnet 5" },
      { id: "provider/other", display_name: "other" },
    ] as ManagedModel[];
    expect(readyDreamModels(["claude-sonnet-5", "claude-opus-4-8"], executable))
      .toEqual(["claude-sonnet-5"]);
  });

  it("matches provider-qualified Anthropic model refs, preserves order, and excludes remote/prefix traps", () => {
    expect(dreamBaseModelId("claude-sonnet-4-6;provider=anthropic;api=anthropic_messages;endpoint=ws:1")).toBe("claude-sonnet-4-6");
    expect(dreamBaseModelId("  claude-sonnet-5  ")).toBe("claude-sonnet-5");
    expect(isRemoteDreamModel("claude-sonnet-5;executor=remote:partner-a2a")).toBe(true);
    expect(isRemoteDreamModel("claude-sonnet-5;provider=anthropic;api=anthropic_messages")).toBe(false);

    expect(readyDreamModels(["claude-sonnet-5"], undefined)).toEqual([]);
    expect(readyDreamModels(["claude-sonnet-5"], [])).toEqual([]);
    expect(readyDreamModels([], [{ id: "claude-sonnet-5", display_name: "Claude Sonnet 5" } as ManagedModel])).toEqual([]);

    const sonnet46A = "claude-sonnet-4-6;provider=anthropic;api=anthropic_messages;endpoint=workspace:1:ws:anthropic.a";
    const sonnet46B = "claude-sonnet-4-6;provider=anthropic;api=anthropic_messages;endpoint=workspace:2:ws:anthropic.b";
    const sonnet5 = "claude-sonnet-5;provider=anthropic;api=anthropic_messages;endpoint=workspace:1:ws:anthropic.a";
    const executable = [
      { id: sonnet46A, display_name: sonnet46A },
      { id: sonnet46A, display_name: sonnet46A },
      { id: sonnet46B, display_name: sonnet46B },
      { id: "claude-sonnet-5-preview;provider=anthropic;api=anthropic_messages", display_name: "preview" },
      { id: "claude-opus-4-8;executor=remote:partner", display_name: "remote" },
      { id: "deepseek-chat;provider=deepseek;api=open_ai_chat", display_name: "deepseek" },
      { id: sonnet5, display_name: sonnet5 },
    ] as ManagedModel[];

    expect(readyDreamModels(["claude-opus-4-8", "claude-sonnet-5", "claude-sonnet-4-6"], executable))
      .toEqual([sonnet5, sonnet46A, sonnet46B]);
  });

  it("parses ModelRef AST qualifiers, classifies executor kinds, and selects preferred branded BaseModelId", () => {
    const parsedNative = parseModelRef("claude-sonnet-5;provider=anthropic;api=anthropic_messages;endpoint=ep=1");
    expect(parsedNative.baseModelId).toBe(toBaseModelId("claude-sonnet-5"));
    expect(parsedNative.executorKind).toBe("native");
    expect(parsedNative.qualifiers.get("provider")).toBe("anthropic");
    expect(parsedNative.qualifiers.get("endpoint")).toBe("ep=1");

    const parsedAcp = parseModelRef("claude-sonnet-5;executor=acp:claude");
    expect(parsedAcp.executorKind).toBe("acp");
    expect(isRemoteDreamModel(parsedAcp.raw)).toBe(false);

    const parsedRemote = parseModelRef("claude-sonnet-5;EXECUTOR=Remote:partner-a2a");
    expect(parsedRemote.executorKind).toBe("remote");
    expect(isRemoteDreamModel(parsedRemote.raw)).toBe(true);

    const ready = readyDreamModels(
      ["claude-sonnet-4-6", "claude-sonnet-5"],
      [
        { id: "claude-sonnet-4-6;provider=anthropic;api=anthropic_messages", display_name: "4.6" },
        { id: "claude-sonnet-5;provider=anthropic;api=anthropic_messages", display_name: "5" },
      ] as ManagedModel[],
    );
    expect(selectPreferredDreamModel(ready, toBaseModelId("claude-sonnet-5")))
      .toBe("claude-sonnet-5;provider=anthropic;api=anthropic_messages");
    expect(selectPreferredDreamModel(ready, toBaseModelId("claude-opus-4-8")))
      .toBe("claude-sonnet-4-6;provider=anthropic;api=anthropic_messages");
  });

  /**
   * Cause/effect rule: running or rescheduling aggregate status, archival, or
   * Dream origin each makes a Session ineligible; only a non-active ordinary
   * Session can become immutable Dream input.
   */
  it("excludes active, archived, and Dream auxiliary sessions", () => {
    const session = (id: string, status = "idle", metadata = {}, archived_at: string | null = null) => ({
      id, status, metadata, archived_at,
    }) as Session;
    expect(eligibleDreamSessions([
      session("ready"),
      session("running", "running"),
      session("rescheduling", "rescheduling"),
      session("aux", "idle", { "awaken.session.origin": "dream" }),
      session("archived", "idle", {}, "now"),
    ]).map((item) => item.id)).toEqual(["ready"]);
  });

  it("allows archive only for terminal states", () => {
    expect(isDreamTerminal("pending")).toBe(false);
    expect(isDreamTerminal("running")).toBe(false);
    expect(isDreamTerminal("completed")).toBe(true);
    expect(isDreamTerminal("failed")).toBe(true);
    expect(isDreamTerminal("canceled")).toBe(true);
  });
});
