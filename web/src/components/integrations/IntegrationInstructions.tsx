// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Read-only documentation, copying and downloading are projections
// @formal reason: of existing SDK templates; this component executes no examples.
import { Button, CopyButton } from "@awaken/ui/core";
import { text as uiText } from "../../i18n";
import { AgentTermHelp } from "../glassbox/AgentTermHelp";
import { CodeBlock } from "../ui";
import { findMatchingLineNumbers, type CodeLanguage } from "../../lib/code-highlight";
import { coordinateHighlightPatterns } from "../../lib/agent-integration-code";
import { applicationAuthorizationExample, applicationStarterPrompt, appStarterDocsUrl, browserIntegrationExample, clientSessionCurlExample, integrationEnvironment, integrationMarkdown, integrationPrompt, INTEGRATION_RECOVERY, PROTOCOL_CLIENT_DOCS, PROTOCOL_EXPECTED, type IntegrationGuideContext } from "../../lib/integration-guide";
import { sdkInstallCommand, sdkPackageSpec, sdkSupportSource } from "../../lib/sdk-examples";

function Code({
  value,
  label,
  copy,
  language = "js",
  highlightPatterns,
  className = "",
  helpTerm,
}: {
  value: string;
  label: string;
  copy: string;
  language?: CodeLanguage;
  highlightPatterns?: readonly (string | RegExp)[];
  className?: string;
  helpTerm?: "client_sessions" | "llm_gateway";
}) {
  const highlightLines = highlightPatterns ? findMatchingLineNumbers(value, highlightPatterns) : [];
  return (
    <section className={className}>
      <div className="row" style={{ justifyContent: "space-between", flexWrap: "wrap", marginBottom: 6 }}>
        <h3 className="row" style={{ gap: 6 }}>{uiText(label)}{helpTerm ? <AgentTermHelp termKey={helpTerm} /> : null}</h3>
      </div>
      <CodeBlock
        code={value}
        language={language}
        ariaLabel={uiText(label)}
        copyLabel={uiText(copy)}
        highlightLines={highlightLines}
        highlightCaption={highlightLines.length > 0 ? uiText("Pinned coordinates & keys") : undefined}
      />
    </section>
  );
}

export default function IntegrationInstructions({guide,example}:{guide:IntegrationGuideContext;example?:string}) {
  const appProtocol=guide.protocol==="ai-sdk"||guide.protocol==="ag-ui"?guide.protocol:undefined;
  const install=`mkdir awaken-${guide.protocol}\ncd awaken-${guide.protocol}\nnpm init -y\n${sdkInstallCommand(guide.protocol)}`;
  const prompt=integrationPrompt(guide);
  const appStarter=applicationStarterPrompt(guide.locale,guide.baseUrl,guide.protocol);
  const support=sdkSupportSource(guide.protocol);
  const coordPatterns=coordinateHighlightPatterns(guide);
  function download() {
    if (!example) return;
    const url=URL.createObjectURL(new Blob([integrationMarkdown(guide)],{type:"text/markdown;charset=utf-8"}));
    const link=document.createElement("a");link.href=url;link.download=`awaken-${guide.protocol}-integration.md`;
    link.click();window.setTimeout(()=>URL.revokeObjectURL(url),0);
  }
  return <section className="integration-instructions">
    <div className="row" style={{justifyContent:"space-between",flexWrap:"wrap",gap:"8px"}}>
      <h3>{uiText("Install and integrate")}</h3>
      <div className="row" style={{flexWrap:"wrap",gap:"8px"}}>
        {example ? <CopyButton value={prompt} label={uiText("Copy integration prompt")} copiedLabel={uiText("Copied")} /> : null}
        <CopyButton value={appStarter} label={uiText("Copy app starter contract")} copiedLabel={uiText("Copied")} />
        <Button disabled={!example} onClick={download}>{uiText("Download integration guide")}</Button>
      </div>
    </div>
    {example && <div className="integration-code-first">
      <Code value={example} label="Runnable first-call example" copy="Copy example" language="js" highlightPatterns={coordPatterns} className="protocol-example"
        helpTerm={guide.protocol === "llm-gateway" ? "llm_gateway" : undefined} />
      <div className="integration-setup-grid">
        <Code value={install} label="Install dependencies" copy="Copy install command" language="bash" />
        <Code value={integrationEnvironment(guide)} label="Configure .env" copy="Copy environment template" language="dotenv" highlightPatterns={coordPatterns} />
      </div>
      <Code value="node --env-file=.env integration.mjs" label="Run command" copy="Copy run command" language="bash" />
      <p className="hint">{uiText(guide.protocol==="mcp"?"Save this discovery example as integration.mjs. It lists exported tools without executing them.":"Save the following code as integration.mjs, then run the command below. A new test invocation creates new work; do not rerun it to recover an uncertain request.")}</p>
      <h3>{uiText("Verify the result")}</h3><p>{uiText(PROTOCOL_EXPECTED[guide.protocol])}</p>
    </div>}
    {!example && <div className="integration-setup-grid">
      <Code value={install} label="Install dependencies" copy="Copy install command" language="bash" />
      <Code value={integrationEnvironment(guide)} label="Configure .env" copy="Copy environment template" language="dotenv" highlightPatterns={coordPatterns} />
    </div>}
    {["managed","ai-sdk","ag-ui"].includes(guide.protocol) ? <Code value={clientSessionCurlExample(guide)} label="Create client session command" copy="Copy session command" language="bash" highlightPatterns={coordPatterns} helpTerm="client_sessions" /> : null}
    {support && <details><summary>support.mjs</summary>
      <p><code>support.mjs</code> + <code>integration.mjs</code></p>
      <Code value={support} label="support.mjs" copy="Copy code" language="js" />
    </details>}
    {appProtocol && <details className="integration-browser" open>
      <summary>{uiText("Add to an existing web application")}</summary>
      <p className="hint">{uiText("Frontend/Backend integration split: your backend owns end-user login, RBAC/ACL, and conversation_id -> session_id mapping (Awaken stays blind to your users/tenants), creates standard Sessions via POST /v1/sessions, and mints 300s browser aat_* tokens via POST /v1/awaken/sessions/:id/tokens.")}</p>
      <p className="hint">{uiText("Expose an authenticated POST /api/awaken-token using the backend function below. Resolve conversationId through your existing user permissions and persisted conversation mapping; never trust a Session id supplied by the browser.")}</p>
      <Code value={`npm install ${(appProtocol==="ai-sdk"?["ai","@ai-sdk/react"]:["@ag-ui/client"]).map(sdkPackageSpec).join(" ")}`}
        label="Browser dependencies" copy="Copy browser install command" language="bash" />
      <Code value={browserIntegrationExample(appProtocol)} label="Protocol-native browser client" copy="Copy browser client" language="tsx" />
      <a href="https://github.com/awakenworks/awaken/tree/main/examples/application" target="_blank" rel="noreferrer">
        {uiText("Read {value0} documentation", { values: { value0: "examples/application" } })}
      </a>
      <details open><summary>{uiText("Trusted backend authorization")}</summary>
        <Code value={applicationAuthorizationExample(appProtocol)} label="Backend token function" copy="Copy backend authorizer" language="ts" />
      </details>
      <p className="hint">{uiText("Split the browser code at the filename comments. For public hosted Awaken deployments, configure browser_origins and client_base_url, pass allowed_origin when minting aat_*, and point protocolBase directly at Awaken's data-plane URL (zero SSE proxy code in your BFF). For private internal deployments, serve /v1 protocol requests through a narrow same-origin proxy forwarding only Bearer aat_* without buffering. Never put a backend key in browser code or proxy config.")}</p>
      <p className="hint">{uiText("The browser first loads committed history. Token renewal keeps the same binding. Stop waits for the protocol DELETE acknowledgment before aborting the local stream. After an uncertain write, inspect history rather than blindly resubmitting.")}</p>
    </details>}
    <details className="integration-prompts-disclosure">
      <summary>{uiText("AI coding prompts & guide")}</summary>
      <section aria-label={uiText("Integration prompt")}>
        <p className="hint">{uiText("Give this prompt and the downloaded guide to your coding Agent. It includes the selected protocol and public coordinates, never credentials.")}</p>
        <details><summary>{uiText("Preview integration prompt")}</summary><CodeBlock code={prompt} language="markdown" ariaLabel={uiText("Integration prompt")} /></details>
      </section>
      <section aria-label={uiText("Application starter contract")}>
        <div className="row" style={{justifyContent:"space-between",flexWrap:"wrap",gap:"8px"}}>
          <p className="hint">{uiText("Give this application-neutral contract (< 12 KB) to any coding Agent to scaffold a full application against Awaken without inventing endpoints or exposing keys.")}</p>
          <a className="ui-button" href={appStarterDocsUrl(guide.locale)} target="_blank" rel="noreferrer">{uiText("Open llms-app-starter.txt")}</a>
        </div>
        <details><summary>{uiText("Preview application starter contract")}</summary><CodeBlock code={appStarter} language="markdown" ariaLabel={uiText("Application starter contract")} /></details>
      </section>
      <p className="hint">{uiText("Use Node.js 22 or newer. Keep .env out of source control.")}</p>
      {["managed","ai-sdk","ag-ui"].includes(guide.protocol)?<p className="hint">{uiText("For Session protocols, publish an Agent, select its exact version and Environment, then copy the personalized guide.")}</p>:null}
      <p className="hint">{uiText("Fill the empty credential value with the Awaken credential described above. Provider keys are configured under Models, not in this application credential field.")}</p>
    </details>
    <details><summary>{uiText("Troubleshooting")}</summary>
      <dl>{INTEGRATION_RECOVERY.map(([cause,check,effect])=><div key={cause}><dt><strong>{cause}</strong> · {uiText(check)}</dt><dd>{uiText(effect)}</dd></div>)}</dl>
      <p>{uiText("If the table does not resolve the problem, record SDK versions, route, HTTP status, Session/thread ID and request ID. Do not include tokens, keys or private message content.")}</p>
      <h3>{uiText("Production checklist")}</h3>
      <p>{uiText("Persist the application conversation-to-Session relation, authorize every caller, retain original message/Run identities on retry, handle tool approvals explicitly, and archive only test Sessions you no longer need. MCP discovery is not tool execution; A2A cancellation follows the returned Task contract.")}</p>
    </details>
    <a href={PROTOCOL_CLIENT_DOCS[guide.protocol]} target="_blank" rel="noreferrer">{uiText("Official client documentation")}</a>
  </section>;
}
