import { describe, expect, it } from "vitest";
import {
  formatAgentConfigTs,
  formatAgentSyncScript,
  formatCleanAgentJson,
  projectModelToManagedSelector,
  splitAgentCoreAndOverlay,
} from "./agent-config-as-code";
import type { AgentConfig } from "./api/types";

describe("agent-config-as-code", () => {
  it("projects all Console ModelSelection shapes into standard Managed Agents selectors", () => {
    expect(projectModelToManagedSelector(undefined)).toBe("auto");
    expect(projectModelToManagedSelector("claude-sonnet-4-6")).toBe("claude-sonnet-4-6");
    expect(projectModelToManagedSelector({ id: "gpt-4.1" } as unknown as AgentConfig["model"])).toBe("gpt-4.1");
    expect(projectModelToManagedSelector({ mode: "auto" })).toBe("auto");
    expect(projectModelToManagedSelector({ mode: "profile", profile_id: "fast" })).toBe("profile=fast");
    expect(projectModelToManagedSelector({ mode: "backend_default", backend_ref: "acp:codex" })).toBe("executor=acp:codex");
    expect(projectModelToManagedSelector({ mode: "backend_default", backend_ref: "native" })).toBe("native");
    expect(projectModelToManagedSelector({ mode: "backend_exact", backend_ref: "acp:claude", model_ref: "sonnet" })).toBe("sonnet;executor=acp:claude");
    expect(projectModelToManagedSelector({ mode: "backend_exact", backend_ref: "native", model_ref: "gpt-5" })).toBe("gpt-5");
    expect(projectModelToManagedSelector({
      mode: "pinned",
      model_ref: "claude-sonnet-4-6",
      provider_identity_ref: "anthropic-prod",
      backend_ref: "acp:claude",
    })).toBe("claude-sonnet-4-6;provider=anthropic-prod;executor=acp:claude");
    expect(projectModelToManagedSelector({
      mode: "target",
      target: {
        model_id: "gpt-5.4",
        provider_id: "openai-prod",
        api_dialect: "openai_responses",
        protocol_endpoint_id: "ep_1",
      },
      backend_ref: "acp:codex",
    })).toBe("gpt-5.4;provider=openai-prod;api=openai_responses;endpoint=ep_1;executor=acp:codex");
  });

  it("splits Anthropic Core from optional Awaken Overlay and reads GitOps metadata", () => {
    const pureCore = splitAgentCoreAndOverlay({
      id: "support-bot",
      name: "Support Bot",
      description: "Answers customer tickets",
      model: { mode: "target", backend_ref: "native", target: { model_id: "claude-sonnet-4-6", provider_id: "anthropic" } },
      system: "Be concise.",
      tools: [{ type: "agent_toolset_20260401" }] as unknown as AgentConfig["tools"],
      context_policy: { kind: "keep_all" },
    });

    expect(pureCore.id).toBe("support-bot");
    expect(pureCore.hasExtensions).toBe(false);
    expect(pureCore.isGitOpsManaged).toBe(false);
    expect(pureCore.core).toEqual({
      name: "Support Bot",
      description: "Answers customer tickets",
      model: "claude-sonnet-4-6;provider=anthropic",
      system: "Be concise.",
      tools: [{ type: "agent_toolset_20260401" }],
    });

    const withOverlay = splitAgentCoreAndOverlay({
      id: "pr-reviewer",
      name: "PR Reviewer",
      model: "claude-sonnet-4-6",
      metadata: { managed_by: "gitops", "git.commit": "abc123456789" },
      plugins: ["state_machine"],
      max_steps: 24,
      context_policy: { kind: "sliding_window", max_messages: 40 } as unknown as AgentConfig["context_policy"],
    });

    expect(withOverlay.hasExtensions).toBe(true);
    expect(withOverlay.isGitOpsManaged).toBe(true);
    expect(withOverlay.gitCommit).toBe("abc123456789");
    expect(withOverlay.extensions).toEqual({
      plugins: ["state_machine"],
      max_steps: 24,
      context_policy: { kind: "sliding_window", max_messages: 40 },
    });
  });

  it("formats agent.ts with escaped template literals and omits Extensions export when empty", () => {
    const coreOnlyTs = formatAgentConfigTs({
      config: {
        id: "triage-bot",
        name: "Triage Bot",
        model: "claude-sonnet-4-6",
        system: "Use `markdown` and escape ${vars}.",
      },
      publishedVersion: 3,
    });
    expect(coreOnlyTs).toContain("agents/triage-bot.agent.ts (baseline: published v3)");
    expect(coreOnlyTs).toContain("export const triageBotCore = {");
    expect(coreOnlyTs).toContain("system: `Use \\`markdown\\` and escape \\${vars}.`,");
    expect(coreOnlyTs).not.toContain("triageBotExtensions");

    const overlayTs = formatAgentConfigTs({
      config: {
        id: "pr-reviewer",
        name: "PR Reviewer",
        model: "claude-sonnet-4-6",
        max_steps: 30,
      },
    });
    expect(overlayTs).toContain("export const prReviewerCore = {");
    expect(overlayTs).toContain("export const prReviewerExtensions = {");
    expect(overlayTs).toContain("max_steps: 30,");
  });

  it("formats push.mjs using atomic /spec for Core+Overlay and official Anthropic SDK for pure Core", () => {
    const withExt = formatAgentSyncScript({
      config: {
        id: "pr-reviewer",
        name: "PR Reviewer",
        model: "claude-sonnet-4-6",
        plugins: ["state_machine"],
      },
      publishedVersion: 5,
      baseUrl: "https://agents.example.test",
    });
    expect(withExt).toContain("scripts/push-pr-reviewer.mjs");
    expect(withExt).toContain('process.argv.includes("--dry-run")');
    expect(withExt).toContain('process.argv.includes("--pull")');
    expect(withExt).toContain("/v1/awaken/agents/${encodeURIComponent(agentId)}/spec");
    expect(withExt).toContain('method: "PUT"');
    expect(withExt).toContain(": 5;");
    expect(withExt).toContain("extensions: prReviewerExtensions");

    const withoutExt = formatAgentSyncScript({
      config: {
        id: "simple-bot",
        name: "Simple Bot",
        model: "claude-sonnet-4-6",
      },
      noLogin: true,
    });
    expect(withoutExt).toContain('import Anthropic from "@anthropic-ai/sdk"');
    expect(withoutExt).toContain("client.beta.agents.update(agentId");
    expect(withoutExt).toContain('const apiKey = process.env.AWAKEN_API_KEY ?? "local-no-login";');
    expect(withoutExt).toContain("dry_run: true");
  });

  it("strips transient lifecycle/generation fields in clean JSON export", () => {
    const raw = formatCleanAgentJson({
      id: "clean-agent",
      name: "Clean Agent",
      model: "auto",
      generation: 12,
      disabled_at: null,
      archived_at: null,
    } as unknown as AgentConfig);
    const parsed = JSON.parse(raw) as Record<string, unknown>;
    expect(parsed.id).toBe("clean-agent");
    expect(parsed.name).toBe("Clean Agent");
    expect("generation" in parsed).toBe(false);
    expect("disabled_at" in parsed).toBe(false);
    expect("archived_at" in parsed).toBe(false);
  });

  it("detects when /spec is required for Auto/endpoint models or sandbox_stdio MCP and selects atomic push.mjs", () => {
    const autoSplit = splitAgentCoreAndOverlay({
      id: "auto-agent",
      name: "Auto Agent",
      model: { mode: "auto" },
    });
    expect(autoSplit.managedWireCompatibility.compatible).toBe(false);
    expect(autoSplit.managedWireCompatibility.reasons).toContain("model_selection_requires_spec");
    expect(autoSplit.requiresSpecEndpoint).toBe(true);

    const script = formatAgentSyncScript({
      config: { id: "auto-agent", name: "Auto Agent", model: { mode: "auto" } },
    });
    expect(script).toContain("/v1/awaken/agents/${encodeURIComponent(agentId)}/spec");
    expect(script).toContain('method: "PUT"');
    expect(script).not.toContain("client.beta.agents.update");

    // Target WITH protocol_endpoint_id requires /spec; target WITHOUT protocol_endpoint_id stays compatible.
    const endpointTarget = splitAgentCoreAndOverlay({
      id: "ep-agent",
      model: {
        mode: "target",
        backend_ref: "genai",
        target: { model_id: "gpt-4o", provider_id: "openai", protocol_endpoint_id: "ep_eu" },
      },
    });
    expect(endpointTarget.managedWireCompatibility.compatible).toBe(false);
    expect(endpointTarget.requiresSpecEndpoint).toBe(true);

    const plainTarget = splitAgentCoreAndOverlay({
      id: "plain-agent",
      model: {
        mode: "target",
        backend_ref: "genai",
        target: { model_id: "gpt-4o", provider_id: "openai" },
      },
      mcp_servers: [{ name: "remote", type: "url", url: "https://mcp.example" }] as unknown as AgentConfig["mcp_servers"],
    });
    expect(plainTarget.managedWireCompatibility.compatible).toBe(true);
    expect(plainTarget.requiresSpecEndpoint).toBe(false);

    // sandbox_stdio MCP triggers /spec requirement.
    const stdioSplit = splitAgentCoreAndOverlay({
      id: "stdio-agent",
      model: "gpt-4o",
      mcp_servers: [{ name: "local", type: "sandbox_stdio", command: "npx" }] as unknown as AgentConfig["mcp_servers"],
    });
    expect(stdioSplit.managedWireCompatibility.compatible).toBe(false);
    expect(stdioSplit.managedWireCompatibility.reasons).toContain("sandbox_stdio_mcp_requires_spec");

    // Server-supplied managed_wire_compatibility takes precedence and is stripped from clean JSON.
    const serverOverride = {
      id: "srv-agent",
      name: "Srv Agent",
      model: "gpt-4o",
      managed_wire_compatibility: {
        compatible: false,
        reasons: ["server_tool_ids_omitted_on_managed_wire"],
        spec_endpoint: "/v1/awaken/agents/srv-agent/spec",
      },
    } as unknown as AgentConfig;
    const overridden = splitAgentCoreAndOverlay(serverOverride);
    expect(overridden.managedWireCompatibility).toEqual({
      compatible: false,
      reasons: ["server_tool_ids_omitted_on_managed_wire"],
      specEndpoint: "/v1/awaken/agents/srv-agent/spec",
    });
    const clean = JSON.parse(formatCleanAgentJson(serverOverride)) as Record<string, unknown>;
    expect("managed_wire_compatibility" in clean).toBe(false);
  });
});
