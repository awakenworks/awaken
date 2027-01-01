// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Read-only live integration code projection synchronized with Sandbox interactions.
import { useMemo, useState } from "react";
import { Link } from "react-router";
import { ExternalLink } from "@awaken/ui/icons";
import { CopyButton, InlineNotice, SegmentedControl } from "@awaken/ui/core";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { useApp } from "../../lib/app-state";
import { DEFAULT_ENVIRONMENT_ID } from "../../lib/api/client";
import type { ProtocolHelpContext } from "../../lib/navigation/paths";
import { findMatchingLineNumbers } from "../../lib/code-highlight";
import {
  agentBackendBffCode,
  agentFrontendIntegrationCode,
  agentIntegrationAiPrompt,
  codeFocusForProtocolEvent,
  coordinateHighlightPatterns,
  type AgentIntegrationCapabilities,
  type AiSdkClientStyle,
} from "../../lib/agent-integration-code";
import { CodeBlock, Pill } from "../ui";
import type { PreviewProtocol, PreviewProtocolEvent } from "./ProtocolDebugger";

export interface SandboxLiveCodePaneProps {
  readonly protocol: PreviewProtocol;
  readonly agentName?: string | null;
  readonly integrationContext?: ProtocolHelpContext;
  readonly capabilities?: AgentIntegrationCapabilities;
  readonly awaitingApproval?: boolean;
  readonly samplePrompt?: string;
  readonly focusedEvent?: PreviewProtocolEvent | null;
  readonly guideHref: string;
}

const DEFAULT_CAPABILITIES: AgentIntegrationCapabilities = {
  hasToolApproval: false,
  hasResources: false,
  hasMcp: false,
  hasSubagents: false,
  hasStateMachine: false,
};

export default function SandboxLiveCodePane({
  protocol,
  agentName,
  integrationContext,
  capabilities = DEFAULT_CAPABILITIES,
  awaitingApproval = false,
  samplePrompt,
  focusedEvent,
  guideHref,
}: SandboxLiveCodePaneProps) {
  useTranslationUpdates();
  const app = useApp();
  const [tab, setTab] = useState<"frontend" | "backend">("frontend");
  const [sdkStyle, setSdkStyle] = useState<AiSdkClientStyle>("awaken");

  const effectiveCapabilities = useMemo<AgentIntegrationCapabilities>(
    () => ({
      ...capabilities,
      hasToolApproval: capabilities.hasToolApproval || awaitingApproval,
    }),
    [awaitingApproval, capabilities],
  );

  const baseUrl = (typeof window === "undefined" ? "" : window.location.origin).replace(/\/+$/, "");
  const context = useMemo(
    () => ({
      agentId: integrationContext?.agentId && integrationContext.agentId !== "new"
        ? integrationContext.agentId
        : undefined,
      agentVersion: integrationContext?.agentVersion,
      environmentId: integrationContext?.environmentId || DEFAULT_ENVIRONMENT_ID,
      workspaceId: app.workspaceId,
    }),
    [app.workspaceId, integrationContext?.agentId, integrationContext?.agentVersion, integrationContext?.environmentId],
  );

  const code = useMemo(() => {
    if (tab === "backend") {
      return agentBackendBffCode({ protocol, context, capabilities: effectiveCapabilities, baseUrl });
    }
    return agentFrontendIntegrationCode({
      protocol,
      sdkStyle,
      capabilities: effectiveCapabilities,
      samplePrompt,
      agentName,
    });
  }, [agentName, baseUrl, context, effectiveCapabilities, protocol, samplePrompt, sdkStyle, tab]);

  const eventFocus = useMemo(() => {
    if (focusedEvent) return codeFocusForProtocolEvent(focusedEvent);
    if (awaitingApproval) {
      return codeFocusForProtocolEvent({ protocol, direction: "response", type: "tool-approval-requested" });
    }
    return null;
  }, [awaitingApproval, focusedEvent, protocol]);

  const highlightLines = useMemo(() => {
    if (tab === "frontend" && eventFocus) {
      const matched = findMatchingLineNumbers(code, eventFocus.patterns);
      if (matched.length > 0) return matched;
    }
    return findMatchingLineNumbers(code, coordinateHighlightPatterns({ ...context, baseUrl }));
  }, [baseUrl, code, context, eventFocus, tab]);

  const highlightCaption = tab === "frontend" && eventFocus && highlightLines.length > 0
    ? uiText("Matched: {value0}", { values: { value0: uiText(eventFocus.label) } })
    : highlightLines.length > 0
      ? uiText("Pinned coordinates & keys")
      : undefined;

  const aiPrompt = useMemo(
    () => agentIntegrationAiPrompt({ protocol, context, capabilities: effectiveCapabilities, baseUrl, samplePrompt }),
    [baseUrl, context, effectiveCapabilities, protocol, samplePrompt],
  );

  return (
    <aside className="sandbox-live-code" aria-label={uiText("Live integration code")}>
      <div className="sandbox-live-code__head">
        <div className="sandbox-live-code__meta">
          <strong>{uiText("Live code")}</strong>
          <Pill tone="info">{protocol === "ai-sdk" ? "AI SDK" : "AG-UI"}</Pill>
          {context.agentVersion != null
            ? <Pill tone="ok">v{context.agentVersion}</Pill>
            : <Pill tone="warn">{uiText("draft")}</Pill>}
        </div>
        <div className="row" style={{ gap: 6, flexWrap: "wrap" }}>
          <CopyButton value={aiPrompt} label={uiText("Copy AI prompt")} copiedLabel={uiText("Copied")} />
          <Link className="protocol-help-link" target="_blank" rel="noreferrer" to={guideHref}>
            {uiText("Full guide")} <ExternalLink />
          </Link>
        </div>
      </div>

      {context.agentVersion == null ? (
        <InlineNotice tone="info">
          {uiText("Draft preview runs a temporary snapshot. Publish this Agent to lock an immutable version in production code.")}
        </InlineNotice>
      ) : null}

      <div className="row" style={{ justifyContent: "space-between", flexWrap: "wrap", gap: 6 }}>
        <SegmentedControl
          value={tab}
          onChange={(next) => setTab(next as "frontend" | "backend")}
          options={[
            { value: "frontend", label: uiText("Frontend") },
            { value: "backend", label: uiText("Backend BFF") },
          ]}
        />
        {protocol === "ai-sdk" && tab === "frontend" ? (
          <SegmentedControl
            value={sdkStyle}
            onChange={(next) => setSdkStyle(next as AiSdkClientStyle)}
            options={[
              { value: "awaken", label: "@awaken/ai-sdk-react" },
              { value: "native", label: "Native" },
            ]}
          />
        ) : null}
      </div>

      <CodeBlock
        code={code}
        language={tab === "frontend" ? "tsx" : "ts"}
        title={tab === "frontend"
          ? (protocol === "ai-sdk"
            ? (sdkStyle === "awaken" ? "@awaken/ai-sdk-react" : "@ai-sdk/react")
            : "@ag-ui/client")
          : "POST /api/awaken-token"}
        copyLabel={uiText("Copy code")}
        highlightLines={highlightLines}
        highlightCaption={highlightCaption}
      />
    </aside>
  );
}
