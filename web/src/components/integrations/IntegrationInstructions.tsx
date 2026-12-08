// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Read-only documentation, copying and downloading are projections
// @formal reason: of existing SDK templates; this component executes no examples.
import { Button, CopyButton } from "@awaken/ui";
import { text as uiText } from "../../i18n";
import { applicationAuthorizationExample, applicationStarterPrompt, appStarterDocsUrl, browserIntegrationExample, integrationEnvironment, integrationMarkdown, integrationPrompt, INTEGRATION_RECOVERY, PROTOCOL_CLIENT_DOCS, PROTOCOL_EXPECTED, type IntegrationGuideContext } from "../../lib/integration-guide";
import { sdkInstallCommand, sdkPackageSpec, sdkSupportSource } from "../../lib/sdk-examples";

function Code({value,label,copy,className=""}:{value:string;label:string;copy:string;className?:string}) {
  return <section className={className}>
    <div className="row" style={{justifyContent:"space-between",flexWrap:"wrap"}}>
      <h3>{uiText(label)}</h3><CopyButton value={value} label={uiText(copy)} copiedLabel={uiText("Copied")} />
    </div>
    <pre className="code-block" tabIndex={0} role="region" aria-label={uiText(label)}><code>{value}</code></pre>
  </section>;
}

export default function IntegrationInstructions({guide,example}:{guide:IntegrationGuideContext;example?:string}) {
  const appProtocol=guide.protocol==="ai-sdk"||guide.protocol==="ag-ui"?guide.protocol:undefined;
  const install=`mkdir awaken-${guide.protocol}\ncd awaken-${guide.protocol}\nnpm init -y\n${sdkInstallCommand(guide.protocol)}`;
  const prompt=integrationPrompt(guide);
  const appStarter=applicationStarterPrompt(guide.locale,guide.baseUrl);
  const support=sdkSupportSource(guide.protocol);
  function download() {
    if (!example) return;
    const url=URL.createObjectURL(new Blob([integrationMarkdown(guide)],{type:"text/markdown;charset=utf-8"}));
    const link=document.createElement("a");link.href=url;link.download=`awaken-${guide.protocol}-integration.md`;
    link.click();window.setTimeout(()=>URL.revokeObjectURL(url),0);
  }
  return <section className="integration-instructions">
    <div className="row" style={{justifyContent:"space-between",flexWrap:"wrap"}}>
      <h3>{uiText("Install and integrate")}</h3>
      <Button disabled={!example} onClick={download}>{uiText("Download integration guide")}</Button>
    </div>
    <section aria-label={uiText("Integration prompt")}>
      <div className="row" style={{justifyContent:"space-between",flexWrap:"wrap"}}>
        <h3>{uiText("Integration prompt")}</h3>
        {example ? <CopyButton value={prompt} label={uiText("Copy integration prompt")} copiedLabel={uiText("Copied")} /> : null}
      </div>
      <p className="hint">{uiText("Give this prompt and the downloaded guide to your coding Agent. It includes the selected protocol and public coordinates, never credentials.")}</p>
      <details><summary>{uiText("Preview integration prompt")}</summary><pre className="code-block" dir="ltr">{prompt}</pre></details>
    </section>
    <section aria-label={uiText("Application starter contract")}>
      <div className="row" style={{justifyContent:"space-between",flexWrap:"wrap"}}>
        <h3>{uiText("Application starter contract")}</h3>
        <div className="row" style={{flexWrap:"wrap"}}>
          <CopyButton value={appStarter} label={uiText("Copy app starter contract")} copiedLabel={uiText("Copied")} />
          <a className="ui-button" href={appStarterDocsUrl(guide.locale)} target="_blank" rel="noreferrer">{uiText("Open llms-app-starter.txt")}</a>
        </div>
      </div>
      <p className="hint">{uiText("Give this application-neutral contract (< 12 KB) to any coding Agent to scaffold a full application against Awaken without inventing endpoints or exposing keys.")}</p>
      <details><summary>{uiText("Preview application starter contract")}</summary><pre className="code-block" dir="ltr">{appStarter}</pre></details>
    </section>
    <p className="hint">{uiText("Use Node.js 22 or newer. Keep .env out of source control.")}</p>
    {["managed","ai-sdk","ag-ui"].includes(guide.protocol)?<p className="hint">{uiText("For Session protocols, publish an Agent, select its exact version and Environment, then copy the personalized guide.")}</p>:null}
    <Code value={install} label="Install dependencies" copy="Copy install command" />
    {support && <details><summary>support.mjs</summary>
      <p><code>support.mjs</code> + <code>integration.mjs</code></p>
      <Code value={support} label="support.mjs" copy="Copy code" />
    </details>}
    <p className="hint">{uiText("Fill the empty credential value with the Awaken credential described above. Provider keys are configured under Models, not in this application credential field.")}</p>
    <Code value={integrationEnvironment(guide)} label="Configure .env" copy="Copy environment template" />
    {appProtocol && <details className="integration-browser" open>
      <summary>{uiText("Add to an existing web application")}</summary>
      <p className="hint">{uiText("This guide includes a complete Node.js protocol check and a native browser client. Browser Session creation and token issuance stay on your existing backend.")}</p>
      <p className="hint">{uiText("Expose an authenticated POST /api/awaken-token using the backend function below. Resolve conversationId through your existing user permissions and persisted conversation mapping; never trust a Session id supplied by the browser.")}</p>
      <Code value={`npm install ${(appProtocol==="ai-sdk"?["ai","@ai-sdk/react"]:["@ag-ui/client"]).map(sdkPackageSpec).join(" ")}`}
        label="Browser dependencies" copy="Copy browser install command" />
      <Code value={browserIntegrationExample(appProtocol)} label="Protocol-native browser client" copy="Copy browser client" />
      <a href="https://github.com/awakenworks/awaken/tree/main/examples/application" target="_blank" rel="noreferrer">
        {uiText("Read {value0} documentation", { values: { value0: "examples/application" } })}
      </a>
      <details><summary>{uiText("Trusted backend authorization")}</summary>
        <Code value={applicationAuthorizationExample(appProtocol)} label="Backend token function" copy="Copy backend authorizer" />
      </details>
      <p className="hint">{uiText("Split the browser code at the filename comments. Serve /v1 protocol requests through your same-origin application proxy; forward the short-lived bearer and streaming response without buffering. Do not put a backend key in the proxy configuration.")}</p>
      <p className="hint">{uiText("The browser first loads committed history. Token renewal keeps the same binding. Stop waits for the protocol DELETE acknowledgment before aborting the local stream. After an uncertain write, inspect history rather than blindly resubmitting.")}</p>
    </details>}
    {example && <>
      <p className="hint">{uiText(guide.protocol==="mcp"?"Save this discovery example as integration.mjs. It lists exported tools without executing them.":"Save the following code as integration.mjs, then run the command below. A new test invocation creates new work; do not rerun it to recover an uncertain request.")}</p>
      <Code value="node --env-file=.env integration.mjs" label="Run command" copy="Copy run command" />
      <Code value={example} label="Runnable first-call example" copy="Copy example" className="protocol-example" />
      <h3>{uiText("Verify the result")}</h3><p>{uiText(PROTOCOL_EXPECTED[guide.protocol])}</p>
    </>}
    <details><summary>{uiText("Troubleshooting")}</summary>
      <dl>{INTEGRATION_RECOVERY.map(([cause,check,effect])=><div key={cause}><dt><strong>{cause}</strong> · {uiText(check)}</dt><dd>{uiText(effect)}</dd></div>)}</dl>
      <p>{uiText("If the table does not resolve the problem, record SDK versions, route, HTTP status, Session/thread ID and request ID. Do not include tokens, keys or private message content.")}</p>
      <h3>{uiText("Production checklist")}</h3>
      <p>{uiText("Persist the application conversation-to-Session relation, authorize every caller, retain original message/Run identities on retry, handle tool approvals explicitly, and archive only test Sessions you no longer need. MCP discovery is not tool execution; A2A cancellation follows the returned Task contract.")}</p>
    </details>
    <a href={PROTOCOL_CLIENT_DOCS[guide.protocol]} target="_blank" rel="noreferrer">{uiText("Official client documentation")}</a>
  </section>;
}
