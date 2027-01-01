import { describe, expect, it } from "vitest";
import {
  agentBackendBffCode,
  agentFrontendIntegrationCode,
  agentIntegrationAiPrompt,
  buildSanitizedCurlFromEvent,
  codeFocusForProtocolEvent,
  detectAgentIntegrationCapabilities,
} from "./agent-integration-code";
import type { AgentConfig, InputBinding } from "./api/types";

describe("agent-aware integration code generation", () => {
  it("detects tool approvals, attachments, MCP, multi-agent, and state machines", () => {
    const config = {
      tools: [
        {
          type: "agent_toolset_20260401",
          default_config: { permission_policy: { type: "always_ask" } },
        },
      ],
      mcp_servers: [{ name: "linear", type: "url", url: "https://mcp.example" }],
      multiagent: { agents: [{ id: "helper" }] },
      plugins: ["state_machine"],
    } as unknown as AgentConfig;
    const resources = [{ kind: "file", file_id: "file_1" }] as unknown as InputBinding[];

    expect(detectAgentIntegrationCapabilities(config, resources)).toEqual({
      hasToolApproval: true,
      hasResources: true,
      hasMcp: true,
      hasSubagents: true,
      hasStateMachine: true,
    });

    expect(detectAgentIntegrationCapabilities({ tools: [] }, [])).toEqual({
      hasToolApproval: false,
      hasResources: false,
      hasMcp: false,
      hasSubagents: false,
      hasStateMachine: false,
    });
  });

  it("tailors React frontend code for @awaken/ai-sdk-react, native AI SDK, and AG-UI based on capabilities", () => {
    const withApproval = {
      hasToolApproval: true,
      hasResources: true,
      hasMcp: false,
      hasSubagents: false,
      hasStateMachine: false,
    };
    const minimal = {
      hasToolApproval: false,
      hasResources: false,
      hasMcp: false,
      hasSubagents: false,
      hasStateMachine: false,
    };

    const awakenRich = agentFrontendIntegrationCode({
      protocol: "ai-sdk",
      sdkStyle: "awaken",
      capabilities: withApproval,
      samplePrompt: "Audit PR #42",
    });
    expect(awakenRich).toContain("useAwakenChat");
    expect(awakenRich).toContain("useAwakenAttachments");
    expect(awakenRich).toContain("onToolApprovalResponse={chat.addToolApprovalResponse}");
    expect(awakenRich).toContain('"Audit PR #42"');

    const awakenSlim = agentFrontendIntegrationCode({
      protocol: "ai-sdk",
      sdkStyle: "awaken",
      capabilities: minimal,
    });
    expect(awakenSlim).not.toContain("useAwakenAttachments");
    expect(awakenSlim).not.toContain("onToolApprovalResponse");

    const nativeApproval = agentFrontendIntegrationCode({
      protocol: "ai-sdk",
      sdkStyle: "native",
      capabilities: withApproval,
    });
    expect(nativeApproval).toContain("lastAssistantMessageIsCompleteWithApprovalResponses");
    expect(nativeApproval).toContain("addToolApprovalResponse");

    const agUiApproval = agentFrontendIntegrationCode({
      protocol: "ag-ui",
      capabilities: withApproval,
    });
    expect(agUiApproval).toContain("HttpAgent");
    expect(agUiApproval).toContain("respondToToolApproval");
  });

  it("pins immutable published versions and resource operations in BFF code and AI prompts", () => {
    const caps = {
      hasToolApproval: true,
      hasResources: true,
      hasMcp: true,
      hasSubagents: false,
      hasStateMachine: false,
    };
    const bffSdk = agentBackendBffCode({
      protocol: "ai-sdk",
      context: { agentId: "pr-reviewer", agentVersion: 4, environmentId: "env_prod" },
      capabilities: caps,
      baseUrl: "https://agents.example.test",
    });
    expect(bffSdk).toContain("createClientTokenHandler");
    expect(bffSdk).toContain('{ id: "pr-reviewer", version: 4 }');
    expect(bffSdk).toContain('environmentId: "env_prod"');
    expect(bffSdk).toContain("thread.attachments.upload");
    expect(bffSdk).toContain("https://agents.example.test");

    const bffRaw = agentBackendBffCode({
      protocol: "ai-sdk",
      context: { agentId: "pr-reviewer", agentVersion: 4, environmentId: "env_prod" },
      capabilities: caps,
      baseUrl: "https://agents.example.test",
      bffStyle: "raw-fetch",
    });
    expect(bffRaw).toContain('{ id: "pr-reviewer", type: "agent", version: 4 }');
    expect(bffRaw).toContain('environment_id: "env_prod"');
    expect(bffRaw).toContain("thread.attachments.upload");

    const prompt = agentIntegrationAiPrompt({
      protocol: "ai-sdk",
      context: { agentId: "pr-reviewer", agentVersion: 4, environmentId: "env_prod" },
      capabilities: caps,
      baseUrl: "https://agents.example.test",
      samplePrompt: "Review checkout diff",
    });
    expect(prompt).toContain("Published Version: v4 (pinned immutable)");
    expect(prompt).toContain("addToolApprovalResponse");
    expect(prompt).toContain("thread.attachments.upload");
    expect(prompt).toContain("useAwakenAttachments");
    expect(prompt).toContain('"Review checkout diff"');

    const bffLatest = agentBackendBffCode({
      protocol: "ai-sdk",
      context: { agentId: "pr-reviewer", agentVersion: 4, environmentId: "env_prod" },
      capabilities: caps,
      baseUrl: "https://agents.example.test",
      versionPinMode: "latest",
    });
    expect(bffLatest).toContain('agent: "pr-reviewer"');
    expect(bffLatest).not.toContain("version: 4");

    const promptLatest = agentIntegrationAiPrompt({
      protocol: "ai-sdk",
      context: { agentId: "pr-reviewer", agentVersion: 4, environmentId: "env_prod" },
      capabilities: caps,
      baseUrl: "https://agents.example.test",
      versionPinMode: "latest",
    });
    expect(promptLatest).toContain("Published Version: follow latest published (currently v4)");
  });

  it("maps live wire events to SDK handler sections and exports token-redacted cURL", () => {
    expect(codeFocusForProtocolEvent({ protocol: "ai-sdk", direction: "request", type: "POST_RUN" })?.section).toBe("send");
    expect(codeFocusForProtocolEvent({ protocol: "ai-sdk", direction: "response", type: "tool-approval-requested" })?.section).toBe("approval");
    expect(codeFocusForProtocolEvent({ protocol: "ag-ui", direction: "response", type: "TEXT_MESSAGE_CONTENT" })?.section).toBe("stream");

    const curl = buildSanitizedCurlFromEvent(
      { id: 1, protocol: "ai-sdk", direction: "request", type: "POST_RUN", payload: { messages: [] } },
      "https://agents.example.test/",
      { threadId: "thr_1", agentId: "reviewer" },
    );
    expect(curl).toContain('POST "https://agents.example.test/v1/ai-sdk/threads/thr_1/runs"');
    expect(curl).toContain("Bearer $AWAKEN_APP_TOKEN");
    expect(curl).not.toContain("aat_");
  });
});
