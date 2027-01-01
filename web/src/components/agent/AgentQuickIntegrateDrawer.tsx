// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Read-only in-place integration & Config-as-Code drawer for an authored Agent; never issues keys or mutates state.
import { useMemo, useState } from "react";
import { Link } from "react-router";
import { Download, ExternalLink } from "@awaken/ui/icons";
import { Button, CopyButton, Drawer, InlineNotice, SegmentedControl } from "@awaken/ui/core";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { useApp } from "../../lib/app-state";
import type { AgentConfig, InputBinding } from "../../lib/api/types";
import { DEFAULT_ENVIRONMENT_ID } from "../../lib/api/client";
import { useConfigCapabilities } from "../../lib/useConfigCapabilities";
import { useSuiteNavigation, suiteHubUrl } from "../../lib/suite-navigation";
import { protocolHelpPath } from "../../lib/navigation/paths";
import { clientSessionCurlExample, integrationEnvironment } from "../../lib/integration-guide";
import { sdkInstallCommand, sdkPackageSpec, managedSdkExample } from "../../lib/sdk-examples";
import { findMatchingLineNumbers, type CodeLanguage } from "../../lib/code-highlight";
import {
  agentBackendBffCode,
  agentFrontendIntegrationCode,
  agentIntegrationAiPrompt,
  coordinateHighlightPatterns,
  detectAgentIntegrationCapabilities,
  type AgentVersionPinMode,
  type AiSdkClientStyle,
  type BffClientStyle,
} from "../../lib/agent-integration-code";
import {
  formatAgentConfigTs,
  formatAgentSyncScript,
  formatCleanAgentJson,
  splitAgentCoreAndOverlay,
} from "../../lib/agent-config-as-code";
import { CodeBlock, Pill } from "../ui";

type QuickProtocol = "ai-sdk" | "ag-ui" | "managed";
type QuickTab = "frontend" | "backend" | "setup" | "config";
type ConfigCodeFormat = "ts" | "sync" | "json";

export interface AgentQuickIntegrateDrawerProps {
  readonly open: boolean;
  readonly onClose: () => void;
  readonly agentId: string;
  readonly agentName?: string | null;
  readonly publishedVersion?: number;
  readonly dirty?: boolean;
  readonly environmentId?: string;
  readonly config?: Partial<AgentConfig> | null;
  readonly resources?: readonly InputBinding[];
  readonly samplePrompt?: string;
  readonly onPublish?: () => void;
}

export function quickIntegrateFullGuidePath(
  workspaceId: string,
  protocol: QuickProtocol,
  options: {
    readonly agentId?: string;
    readonly agentVersion?: number;
    readonly environmentId?: string;
  },
): string {
  const normalizedAgentId = options.agentId && options.agentId !== "new" ? options.agentId : undefined;
  return protocolHelpPath(workspaceId, protocol, {
    agentId: normalizedAgentId,
    agentVersion: options.agentVersion,
    environmentId: options.environmentId?.trim() || undefined,
  });
}

function downloadTextFile(filename: string, content: string, mime = "text/plain;charset=utf-8") {
  const url = URL.createObjectURL(new Blob([content], { type: mime }));
  const link = document.createElement("a");
  link.href = url;
  link.download = filename;
  link.click();
  window.setTimeout(() => URL.revokeObjectURL(url), 0);
}

export default function AgentQuickIntegrateDrawer({
  open,
  onClose,
  agentId,
  agentName,
  publishedVersion,
  dirty = false,
  environmentId,
  config,
  resources = [],
  samplePrompt,
  onPublish,
}: AgentQuickIntegrateDrawerProps) {
  useTranslationUpdates();
  const app = useApp();
  const configCapabilities = useConfigCapabilities();
  const suiteNav = useSuiteNavigation();
  const [protocol, setProtocol] = useState<QuickProtocol>("ai-sdk");
  const [tab, setTab] = useState<QuickTab>("frontend");
  const [sdkStyle, setSdkStyle] = useState<AiSdkClientStyle>("awaken");
  const [bffStyle, setBffStyle] = useState<BffClientStyle>("server-sdk");
  const [versionPinMode, setVersionPinMode] = useState<AgentVersionPinMode>("pinned");
  const [configFormat, setConfigFormat] = useState<ConfigCodeFormat>("ts");

  const resolvedEnv = environmentId?.trim() || DEFAULT_ENVIRONMENT_ID;
  const baseUrl = (typeof window === "undefined" ? "" : window.location.origin).replace(/\/+$/, "");
  const hosted = Boolean(suiteHubUrl(suiteNav.data, suiteNav.isError)) || configCapabilities.data?.identity.mode === "awaken-cloud";
  const noLogin = configCapabilities.data?.identity.mode === "no-login" && !hosted;

  const capabilities = useMemo(
    () => detectAgentIntegrationCapabilities(config, resources),
    [config, resources],
  );
  const splitConfig = useMemo(
    () => splitAgentCoreAndOverlay(config, agentId && agentId !== "new" ? agentId : "my-agent"),
    [agentId, config],
  );

  const context = useMemo(
    () => ({
      agentId: agentId && agentId !== "new" ? agentId : undefined,
      agentVersion: publishedVersion,
      environmentId: resolvedEnv,
      workspaceId: app.workspaceId,
      noLogin,
    }),
    [agentId, app.workspaceId, noLogin, publishedVersion, resolvedEnv],
  );

  const effectiveVersionContext = useMemo(
    () => ({
      ...context,
      agentVersion: versionPinMode === "pinned" ? publishedVersion : undefined,
    }),
    [context, publishedVersion, versionPinMode],
  );

  const highlightPatterns = useMemo(
    () => coordinateHighlightPatterns({ ...effectiveVersionContext, baseUrl }),
    [baseUrl, effectiveVersionContext],
  );

  const fullGuidePath = quickIntegrateFullGuidePath(app.workspaceId, protocol, {
    agentId: context.agentId,
    agentVersion: publishedVersion,
    environmentId,
  });

  const codeView = useMemo((): { title: string; language: CodeLanguage; code: string; filename?: string } => {
    if (tab === "config") {
      if (configFormat === "ts") {
        return {
          title: `agents/${splitConfig.id}.agent.ts`,
          language: "ts",
          code: formatAgentConfigTs({ config, fallbackId: splitConfig.id, publishedVersion }),
          filename: `${splitConfig.id}.agent.ts`,
        };
      }
      if (configFormat === "sync") {
        return {
          title: `scripts/push-${splitConfig.id}.mjs`,
          language: "js",
          code: formatAgentSyncScript({ config, fallbackId: splitConfig.id, publishedVersion, baseUrl, noLogin }),
          filename: `push-${splitConfig.id}.mjs`,
        };
      }
      return {
        title: `agents/${splitConfig.id}.agent.json`,
        language: "json",
        code: formatCleanAgentJson(config, splitConfig.id),
        filename: `${splitConfig.id}.agent.json`,
      };
    }

    if (protocol === "managed") {
      if (tab === "setup") {
        const envText = integrationEnvironment({
          ...effectiveVersionContext,
          protocol: "managed",
          baseUrl,
          locale: app.locale,
          credential: "",
          authorizationSteps: [],
        });
        return {
          title: uiText("Install & .env"),
          language: "bash",
          code: `# 1. Install SDK\n${sdkInstallCommand("managed")}\n\n# 2. Save .env (backend only)\n${envText}\n\n# 3. Create Session via cURL\n${clientSessionCurlExample({ ...effectiveVersionContext, protocol: "managed", baseUrl })}`,
        };
      }
      return {
        title: uiText("Managed Agents SDK (Backend)"),
        language: "js",
        code: managedSdkExample(effectiveVersionContext),
      };
    }

    if (tab === "frontend") {
      return {
        title: protocol === "ai-sdk"
          ? uiText(sdkStyle === "awaken" ? "React client (@awaken/ai-sdk-react)" : "React client (Native AI SDK)")
          : uiText("Browser client (AG-UI)"),
        language: "tsx",
        code: agentFrontendIntegrationCode({
          protocol,
          sdkStyle,
          capabilities,
          samplePrompt,
          agentName,
        }),
      };
    }

    if (tab === "backend") {
      return {
        title: uiText(bffStyle === "server-sdk" ? "Backend BFF (@awaken/server)" : "Backend BFF (raw fetch)"),
        language: "ts",
        code: agentBackendBffCode({ protocol, context, capabilities, baseUrl, versionPinMode, bffStyle }),
      };
    }

    const browserDeps = protocol === "ai-sdk"
      ? sdkStyle === "awaken"
        ? "npm install @awaken/ai-sdk-react @awaken/client-auth ai @ai-sdk/react"
        : `npm install ${["ai", "@ai-sdk/react"].map(sdkPackageSpec).join(" ")}`
      : `npm install ${sdkPackageSpec("@ag-ui/client")}`;
    const serverDeps = bffStyle === "server-sdk" ? "\nnpm install @awaken/server" : "";
    const envText = integrationEnvironment({
      ...effectiveVersionContext,
      protocol,
      baseUrl,
      locale: app.locale,
      credential: "",
      authorizationSteps: [],
    });
    return {
      title: uiText("Install & .env"),
      language: "bash",
      code: `# 1. Install packages\n${browserDeps}${serverDeps}\n\n# 2. Backend .env (never commit or ship to browser)\n${envText}`,
    };
  }, [agentName, app.locale, baseUrl, bffStyle, capabilities, config, configFormat, context, effectiveVersionContext, noLogin, protocol, publishedVersion, samplePrompt, sdkStyle, splitConfig.id, tab, versionPinMode]);

  const highlightedLines = useMemo(
    () => (tab === "config" ? [] : findMatchingLineNumbers(codeView.code, highlightPatterns)),
    [codeView.code, highlightPatterns, tab],
  );

  const aiPrompt = useMemo(
    () => agentIntegrationAiPrompt({
      protocol: protocol === "managed" ? "ai-sdk" : protocol,
      context,
      capabilities,
      baseUrl,
      samplePrompt,
      versionPinMode,
    }),
    [baseUrl, capabilities, context, protocol, samplePrompt, versionPinMode],
  );

  const capabilityBadges = [
    capabilities.hasToolApproval ? uiText("Tool approval") : null,
    capabilities.hasResources ? uiText("Attachments") : null,
    capabilities.hasMcp ? "MCP" : null,
    capabilities.hasSubagents ? uiText("Multi-agent") : null,
    capabilities.hasStateMachine ? uiText("State machine") : null,
  ].filter(Boolean) as string[];

  return (
    <Drawer
      open={open}
      onOpenChange={(next) => { if (!next) onClose(); }}
      size="lg"
      title={publishedVersion != null
        ? uiText("Integrate {value0} · v{value1}", { values: { value0: agentName?.trim() || agentId, value1: publishedVersion } })
        : uiText("Integrate {value0}", { values: { value0: agentName?.trim() || uiText("Agent") } })}
      description={uiText("Tailored integration code and portable Agent spec export (Core + Overlay).")}
      closeLabel={uiText("Close")}
      footer={
        <div className="row" style={{ justifyContent: "space-between", width: "100%", flexWrap: "wrap", gap: 8 }}>
          <div className="row" style={{ gap: 8, flexWrap: "wrap" }}>
            <CopyButton
              value={aiPrompt}
              label={uiText("Copy AI coding prompt")}
              copiedLabel={uiText("Copied")}
            />
            {codeView.filename ? (
              <Button
                size="sm"
                variant="secondary"
                onClick={() => downloadTextFile(codeView.filename!, codeView.code)}
              >
                <Download size={14} /> {uiText("Download {value0}", { values: { value0: codeView.filename } })}
              </Button>
            ) : null}
          </div>
          <Link className="ui-button" data-variant="ghost" to={fullGuidePath} onClick={onClose}>
            {uiText("Open full protocol guide")} <ExternalLink />
          </Link>
        </div>
      }
    >
      <div className="quick-integrate-drawer">
        {publishedVersion == null ? (
          <InlineNotice
            tone="warning"
            actions={onPublish ? (
              <Button size="sm" variant="primary" onClick={() => { onClose(); onPublish(); }}>
                {uiText("Publish")}
              </Button>
            ) : undefined}
          >
            {uiText("This Agent is not published yet. Publish v1 to lock an immutable version before shipping to production.")}
          </InlineNotice>
        ) : dirty && tab !== "config" ? (
          <InlineNotice tone="info">
            {uiText("Runtime code targets published v{value0}. Switch to Export as Code to export your current draft.", { values: { value0: publishedVersion } })}
          </InlineNotice>
        ) : null}

        <div className="quick-integrate-drawer__caps">
          {publishedVersion != null ? <Pill tone="ok">v{publishedVersion}</Pill> : <Pill tone="warn">{uiText("draft")}</Pill>}
          <Pill tone="neutral">{resolvedEnv}</Pill>
          <Pill tone="neutral">{uiText("Anthropic Core")}</Pill>
          {splitConfig.hasExtensions ? <Pill tone="info">{uiText("Awaken Overlay")}</Pill> : null}
          {!splitConfig.managedWireCompatibility.compatible ? (
            <Pill tone="warn">{uiText("Lossless /spec required")}</Pill>
          ) : null}
          {splitConfig.gitCommit ? (
            <Pill tone="ok">{`Commit · ${splitConfig.gitCommit.slice(0, 7)}`}</Pill>
          ) : null}
          {capabilityBadges.map((label) => (
            <Pill key={label} tone="info">{label}</Pill>
          ))}
        </div>

        <SegmentedControl
          value={protocol === "managed" && tab === "frontend" ? "backend" : tab}
          onChange={(next) => setTab(next as QuickTab)}
          options={protocol === "managed"
            ? [
                { value: "backend", label: uiText("1. Backend SDK") },
                { value: "setup", label: uiText("2. Install & cURL") },
                { value: "config", label: uiText("3. Export as Code") },
              ]
            : [
                { value: "frontend", label: uiText("1. Frontend") },
                { value: "backend", label: uiText("2. Backend BFF") },
                { value: "setup", label: uiText("3. Install & .env") },
                { value: "config", label: uiText("4. Export as Code") },
              ]}
        />

        {tab === "config" ? (
          <>
            <SegmentedControl
              value={configFormat}
              onChange={(next) => setConfigFormat(next as ConfigCodeFormat)}
              options={[
                { value: "ts", label: "agent.ts (Core + Overlay)" },
                { value: "sync", label: "push.mjs (CI Push / Pull)" },
                { value: "json", label: "Clean JSON" },
              ]}
            />
            <InlineNotice tone={splitConfig.managedWireCompatibility.compatible ? "info" : "warning"}>
              {uiText(
                !splitConfig.managedWireCompatibility.compatible
                  ? "This Agent uses Console-native model or stdio MCP settings that cannot be projected losslessly onto standard /v1/agents/{id}. Use PUT /v1/awaken/agents/:id/spec (pre-selected in push.mjs)."
                  : splitConfig.hasExtensions
                    ? "Push from your own repository/CI via atomic PUT /v1/awaken/agents/:id/spec (single version, --dry-run validation, no-op if unchanged)."
                    : "100% standard Anthropic Managed Agents Core schema — commit to your repo and push via @anthropic-ai/sdk or dry-run via /spec.",
              )}
            </InlineNotice>
          </>
        ) : (
          <div className="row" style={{ justifyContent: "space-between", flexWrap: "wrap", gap: 8 }}>
            <SegmentedControl
              value={protocol}
              onChange={(next) => {
                const p = next as QuickProtocol;
                setProtocol(p);
                if (p === "managed" && tab === "frontend") setTab("backend");
              }}
              options={[
                { value: "ai-sdk", label: "Vercel AI SDK" },
                { value: "ag-ui", label: "AG-UI" },
                { value: "managed", label: "Managed SDK" },
              ]}
            />
            <div className="row" style={{ gap: 8, flexWrap: "wrap" }}>
              {protocol === "ai-sdk" && tab === "frontend" ? (
                <SegmentedControl
                  value={sdkStyle}
                  onChange={(next) => setSdkStyle(next as AiSdkClientStyle)}
                  options={[
                    { value: "awaken", label: "@awaken/ai-sdk-react" },
                    { value: "native", label: "Native AI SDK" },
                  ]}
                />
              ) : null}
              {protocol !== "managed" && tab === "backend" ? (
                <SegmentedControl
                  value={bffStyle}
                  onChange={(next) => setBffStyle(next as BffClientStyle)}
                  options={[
                    { value: "server-sdk", label: "@awaken/server" },
                    { value: "raw-fetch", label: "Raw fetch" },
                  ]}
                />
              ) : null}
              {publishedVersion != null && tab !== "frontend" ? (
                <SegmentedControl
                  value={versionPinMode}
                  onChange={(next) => setVersionPinMode(next as AgentVersionPinMode)}
                  options={[
                    { value: "pinned", label: uiText("Pin v{value0}", { values: { value0: publishedVersion } }) },
                    { value: "latest", label: uiText("Follow latest") },
                  ]}
                />
              ) : null}
            </div>
          </div>
        )}

        <CodeBlock
          code={codeView.code}
          language={codeView.language}
          title={codeView.title}
          copyLabel={uiText("Copy code")}
          highlightLines={highlightedLines}
          highlightCaption={highlightedLines.length > 0 ? uiText("Pinned coordinates & keys") : undefined}
        />
      </div>
    </Drawer>
  );
}
