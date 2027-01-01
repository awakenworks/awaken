import { createRequire } from "node:module";
import { randomUUID } from "node:crypto";
import { describe, expect, it } from "vitest";
import ts from "typescript";
import { translate } from "@awaken/ui/i18n";
import { AGENTS_LOCALES } from "../i18n";
import en from "../locales/en";
import zh from "../locales/zh";
import ja from "../locales/ja";
import ar from "../locales/ar";
import { HttpAgent } from "@ag-ui/client";
import canonicalChat from "@awaken/application-example/Chat.tsx?raw";
import canonicalAccess from "@awaken/application-example/browser-access.ts?raw";
import { PROTOCOLS } from "./protocol-guide";
import { applicationAuthorizationExample, applicationStarterPrompt, appStarterDocsUrl, browserConnectionOptions, browserIntegrationFiles, browserIntegrationExample, clientSessionCurlExample, integrationEnvironment, integrationMarkdown, integrationPrompt, llmsIndexDocument, protocolContractDocument, protocolExample, rustEmbeddedContractDocument, type IntegrationGuideContext } from "./integration-guide";
import { a2aClientExample, mcpClientExample, sdkInstallCommand, sdkPackageSpec, sdkSupportSource } from "./sdk-examples";

const require=createRequire(new URL("../../../e2e/package.json",import.meta.url));
const a2a=require("@a2a-js/sdk/client");
const {Client}=require("@modelcontextprotocol/sdk/client/index.js");
const {StreamableHTTPClientTransport}=require("@modelcontextprotocol/sdk/client/streamableHttp.js");
const AsyncFunction=Object.getPrototypeOf(async()=>{}).constructor;
const strip=(source:string)=>source.replace(/^import .*;\n/gm,"").replace(/^export /gm,"");
// Evaluate the actual shared TypeScript module through the existing TS owner,
// not a handwritten browser implementation or a second HTTP/token fixture.
async function browserConnector(fetch: typeof globalThis.fetch) {
  const source = ts.transpileModule(canonicalAccess, { compilerOptions: {
    target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.ESNext,
  } }).outputText;
  return new AsyncFunction("fetch", "location", strip(source) + "\nreturn connectAwaken;")(fetch, { origin: "https://app.example.test" });
}
const context=(protocol:IntegrationGuideContext["protocol"]):IntegrationGuideContext=>({
  protocol,locale:"en",baseUrl:"https://agents.example.test",workspaceId:"team space",agentId:'reviewer "one"',agentVersion:7,environmentId:"env/test",
  credential:protocol==="mcp"?"Dedicated MCP bearer token":"Application access token",backendCredential:"Workspace service API key",authorizationSteps:["Use your existing backend authority."],
});

describe("one protocol guide and coding-prompt projection",()=>{
  it.each(["en","zh","ja","ar"] as const)("%s static export uses the same fully loaded catalog and a valid Markdown table",locale=>{
    // DT-EXPORT L1 static renderer has no mounted/lazy locale provider ->
    // explicit shared translator over the original full catalogs, not English
    // fallback or another dictionary. L2 table header/delimiter are adjacent;
    // blank lines cannot turn an actionable table into unformatted pipe text.
    const t=(key:string)=>translate({locale,defaultLocale:"en",locales:AGENTS_LOCALES,catalogs:{en,zh,ja,ar}},key);
    const md=integrationMarkdown({...context("ai-sdk"),locale,translate:t});
    expect(md).toContain(`| ${t("Symptom")} | ${t("Check")} | ${t("Action")} |\n|---|---|---|\n| 401 |`);
    if(locale!=="en"){expect(t("Check")).not.toBe("Check");expect(t("Action")).not.toBe("Action");}
  });
  it.each(PROTOCOLS)("$id synchronizes installation, code, credentials and downloaded context",method=>{
    // DT-DOC D1 protocol x quoted exact coordinates -> the original matching
    // SDK, install and run commands in both page data and Markdown. D2 only
    // application protocols get a native browser/authorizer section; MCP's
    // .env never asks for a provider/service key. No function performs I/O.
    // D3 every task-bearing generator, including A2A, renders through the
    // same task-expression owner. A retired declaration reference must fail
    // this table; the installed-SDK A2A cases below also execute its output.
    const guide=context(method.id),md=integrationMarkdown(guide),prompt=integrationPrompt(guide);
    expect(md).toContain(sdkInstallCommand(method.id));
    expect(md).toContain("node --env-file=.env integration.mjs");
    expect(md).toContain(protocolExample(method.id,guide));
    expect(md).toContain("Troubleshooting");
    expect(md).not.toContain("/v1/awaken/client-tokens");
    expect(prompt).not.toContain("/v1/awaken/client-tokens");
    expect(prompt).toContain(`"protocol": "${method.id}"`);
    if(["managed","ai-sdk","ag-ui"].includes(method.id)) {
      expect(prompt).toContain('"agent_version": 7');expect(prompt).toContain("version=7#protocol-");
      expect(md).toContain('"version":7');
    } else expect(prompt).not.toContain('"agent_version"');
    expect(md.includes("createAwakenAuthorizer")).toBe(["ai-sdk","ag-ui"].includes(method.id));
    if(method.id==="mcp") {
      expect(integrationEnvironment(guide)).toContain("AWAKEN_MCP_TOKEN=");
      expect(integrationEnvironment(guide)).not.toContain("AWAKEN_API_KEY");
      expect(protocolExample(method.id,guide)).not.toContain("sessions.create");
    }
  });

  it("derives installed application packages from their existing dependency owners",()=>{
    // D3 dependency declarations -> one installation source, not latest SDK
    // defaults. The separately qualified A2A/MCP compatibility lines stay on
    // their installed major/minor; unsupported names refuse instead of guessing.
    expect(sdkPackageSpec("@anthropic-ai/sdk")).toMatch(/^@anthropic-ai\/sdk@1\.25\.0$/);
    expect(sdkPackageSpec("ai")).toBe("ai@^7.0.36");
    expect(sdkPackageSpec("@ai-sdk/react")).toBe("@ai-sdk/react@^4.0.39");
    expect(sdkPackageSpec("@a2a-js/sdk")).toBe("@a2a-js/sdk@0.3");
    expect(sdkPackageSpec("@modelcontextprotocol/sdk")).toBe("@modelcontextprotocol/sdk@1");
    expect(()=>sdkPackageSpec("unreviewed-client")).toThrow();
  });

  it.each(PROTOCOLS)("$id carries its exact canonical companion source without another setup",method=>{
    // DT-BUNDLE S1 Managed example imports the original support module ->
    // page copy, downloaded bundle and standalone coding prompt include that
    // same real source. S2 AI SDK / AG-UI (native /v1/awaken/client-sessions)
    // and A2A/MCP/LLM Gateway -> zero support.mjs dependency.
    const guide=context(method.id),support=sdkSupportSource(method.id);
    const md=integrationMarkdown(guide),prompt=integrationPrompt(guide);
    if(method.id==="managed") {
      expect(support).toBeTruthy();
      expect(support).toContain("export async function openManagedSession");
      expect(md).toContain(`### support.mjs\n\n\`\`\`js\n\n${support}`);
      expect(prompt).toContain('"path": "support.mjs"');
      expect(prompt).toContain(JSON.stringify(support));
      expect(protocolExample(method.id,guide)).toContain("./support.mjs");
      expect(protocolExample(method.id,guide)).not.toContain("new Anthropic");
    } else {
      expect(support).toBeUndefined();
      expect(md).not.toContain("### support.mjs");
      expect(prompt).not.toContain('"support_files"');
    }
    expect(md).not.toContain("npm install @awaken/application-example");
  });

  it("projects one actual AI chat and its access dependency instead of parallel controllers", () => {
    // F1 Main Chat remains the executable UI controller; the guide carries its
    // exact source and actual dependency. F2 token/history/Stop move to that
    // dependency, not a second Chat or browser grant. F3 no service-key or low
    // level authority fields enter either browser file. Production.test.mjs
    // owns observable SDK/DOM/reconnect/Stop behavior, not these source checks.
    const browser = browserIntegrationExample("ai-sdk");
    expect(browser).toContain(canonicalChat);
    expect(browser).toContain(canonicalAccess);
    expect(canonicalChat).toContain("DefaultChatTransport");
    expect(canonicalChat).toContain("id: threadId");
    expect(canonicalAccess).toContain("Bearer ${grant.access_token}");
    expect(canonicalAccess).toContain("/api/connection");
    expect(canonicalAccess).toContain("/messages");
    expect(canonicalAccess).toContain("response.status !== 202");
    expect(canonicalAccess).toContain("receipt.thread_id");
    expect(canonicalChat).toContain("prepareReconnectToStreamRequest");
    expect(canonicalChat).toContain("await chat.stop()");
    expect(canonicalChat).toContain("inspect tools and approvals in Console");
    expect(canonicalChat).toContain('data-testid="status"');
    expect(canonicalChat).toContain("scopeBlocked || access !== owned");
    expect(canonicalChat).toContain("!isError && !isDisconnect && !isAbort");
    expect(canonicalChat).toContain("finishReason !== undefined");
    expect(canonicalChat).not.toContain("JSON.parse");
    expect(browser).not.toContain("AwakenChat");
    for (const field of ["AWAKEN_API_KEY", "authority_id", "application_scope", "actor_key", "thread_namespace"]) {
      expect(browser).not.toContain(field);
    }
  });

  it("a generic prompt requires publication and does not carry secret-valued extra inputs",()=>{
    // D4 missing publication/Environment -> explicit prerequisite, never a
    // runnable-draft claim. D5 arbitrary extra credential fields -> absent;
    // only public integration coordinates are serialized into the coding task.
    const guide={...context("ai-sdk"),agentVersion:undefined,environmentId:undefined,serviceKey:"inert-secret-must-not-appear"};
    const prompt=integrationPrompt(guide);
    expect(prompt).toContain("Before implementation");
    expect(prompt).not.toContain(guide.serviceKey);
    expect(prompt).not.toContain('"agent_version"');
  });

  for(const protocol of ["ai-sdk","ag-ui"] as const) {
    it.each([false,true])(`${protocol} backend authorizer resolves caller access before mint (allowed=%s)`,async allowed=>{
      // DT-AUTH A1 denied caller -> zero issuance HTTP. A2 allowed caller +
      // exact existing relation -> one narrow token via canonical
      // /v1/awaken/sessions/:id/tokens (with optional readOnly narrowing and
      // allowed_origin pinning), never Session creation or browser-supplied ids.
      const requests:{url:string;body:Record<string,unknown>}[]=[];
      const run=new AsyncFunction("fetch",strip(applicationAuthorizationExample(protocol))+"\nreturn createAwakenAuthorizer;");
      const create=await run(async(url:string|URL,init:RequestInit)=>{
        requests.push({url:new URL(String(url)).pathname,body:JSON.parse(String(init.body))});
        return Response.json({
          access_token:"inert-short-token", // awaken-allow(secret): controlled short-token fixture
          expires_at:"2099-01-01T00:00:00Z",
          session_id:"session-exact",
          external_thread_id:"thread-exact",
          allowed_origin:"https://app.example.test",
          endpoints:{ai_sdk:"/v1/ai-sdk/threads/thread-exact/runs",ag_ui:"/v1/ag-ui"},
        });
      });
      const authorize=create({baseURL:"https://agents.example.test",serviceKey:"inert-backend-key",resolveAuthorizedConversation:async(caller:string,id:string)=>{
        expect(caller).toBe("authenticated-user");expect(id).toBe("conversation-owned");
        return allowed?{sessionId:"session-exact",threadId:"thread-exact",agentId:"reviewer"}:undefined;
      }});
      if(!allowed)await expect(authorize("authenticated-user","conversation-owned")).rejects.toThrow("denied");
      else {
        const grant=await authorize("authenticated-user","conversation-owned",{allowedOrigin:"https://app.example.test"});
        expect(requests).toEqual([{
          url:"/v1/awaken/sessions/session-exact/tokens",
          body:{external_thread_id:"thread-exact",protocols:[protocol],operations:["thread.run","thread.messages.read"],expires_in_seconds:300,allowed_origin:"https://app.example.test"},
        }]);
        expect(grant).toMatchObject({session_id:"session-exact",thread_id:"thread-exact",agent_id:"reviewer",allowed_origin:"https://app.example.test"});
        expect(JSON.stringify(grant)).not.toContain("backend-key");
      }
      expect(requests).toHaveLength(allowed?1:0);
    });

    it(`${protocol} browser connector supports public hosted HTTPS data-plane and refuses insecure/foreign destinations`, async () => {
      // DT-HOSTED-BROWSER: H1 same-origin BFF token endpoint + cross-origin HTTPS
      // public data-plane protocolBase -> readMessages, runUrl, reconnectUrl, and
      // DELETE stop all target the hosted data-plane origin with credentials:'omit';
      // H2 non-loopback HTTP cross-origin protocolBase and foreign/control-plane
      // destinations fail closed with 0 I/O.
      const seen: { url: string; method: string; credentials?: RequestCredentials }[] = [];
      const connect = await browserConnector(async (input, init = {}) => {
        const href = input instanceof Request ? input.url : String(input);
        const method = init.method ?? (input instanceof Request ? input.method : "GET");
        seen.push({ url: href, method, credentials: init.credentials });
        if (href === "https://app.example.test/api/awaken-token") {
          return Response.json({
            access_token: "inert-hosted-token", // awaken-allow(secret): controlled hosted fixture
            expires_at: "2099-01-01T00:00:00Z",
            thread_id: "thr_hosted_1",
            agent_id: "reviewer",
          });
        }
        if (method === "DELETE") {
          return Response.json({ id: "stop_hosted", thread_id: "session-hosted" }, { status: 202 });
        }
        return Response.json({ items: [{ id: "m1" }] });
      });

      const access = await connect({
        protocol,
        authorizationUrl: "/api/awaken-token",
        protocolBase: `https://client.awaken.example/v1/${protocol}`,
        conversationId: "conv_hosted",
      });
      expect(access.runUrl).toBe(`https://client.awaken.example/v1/${protocol}/threads/thr_hosted_1/runs`);
      expect(access.messages).toEqual([{ id: "m1" }]);
      if (protocol === "ai-sdk") {
        expect(access.reconnectUrl("m1")).toBe("https://client.awaken.example/v1/ai-sdk/threads/thr_hosted_1/stream?after=m1");
      }
      await access.stop();
      expect(seen.map(s => `${s.method} ${s.url}`)).toEqual([
        "POST https://app.example.test/api/awaken-token",
        `GET https://client.awaken.example/v1/${protocol}/threads/thr_hosted_1/messages`,
        `DELETE https://client.awaken.example/v1/${protocol}/threads/thr_hosted_1/runs`,
      ]);
      expect(seen[1].credentials).toBe("omit");
      expect(seen[2].credentials).toBe("omit");

      // Foreign origin and control-plane paths must be refused with 0 I/O
      const countBefore = seen.length;
      await expect(access.request("https://evil.example/v1/ai-sdk/threads/thr_hosted_1/runs")).rejects.toThrow("Unexpected protocol destination");
      await expect(access.request("https://client.awaken.example/v1/sessions")).rejects.toThrow("Unexpected protocol destination");
      expect(seen).toHaveLength(countBefore);

      // Insecure remote HTTP protocolBase must fail closed before calling BFF
      await expect(connect({
        protocol,
        authorizationUrl: "/api/awaken-token",
        protocolBase: `http://client.awaken.example/v1/${protocol}`,
        conversationId: "conv_hosted",
      })).rejects.toThrow("Unexpected authorization or protocol destination");
      expect(seen).toHaveLength(countBefore);
    });

    it.each([200,401,403,503])(`${protocol} browser history and Stop preserve binding on HTTP %s`,async status=>{
      // DT-BROWSER B1 first protocol request 200 -> one authorization; B2 401
      // -> one renewal of the same conversation and exact request; B3 403/503
      // -> error/no retry. B4 202 with a receipt acknowledges Stop; failed
      // Stop leaves the browser attached. B5 foreign destination -> zero IO.
      // B6 reconnect URL retains the original Thread and committed cursor.
      let authorizations=0,protocolReads=0,stopStatus=202;
      const requests:string[]=[];
      const fetch=async(input:RequestInfo|URL,init:RequestInit={})=>{
        const path=new URL(String(input),"https://app.example.test").pathname;requests.push(path);
        if(path==="/api/awaken-token") {
          authorizations++;expect(JSON.parse(String(init.body))).toEqual({conversationId:"conversation-owned"});
          return Response.json({access_token:`inert-token-${authorizations}`,expires_at:"2099-01-01T00:00:00Z",thread_id:"thread-exact",agent_id:"reviewer"}); // awaken-allow(secret): controlled protocol credential
        }
        expect(init.credentials).toBe("omit");
        expect(new Headers(init.headers).get("Authorization")).toMatch(/^Bearer inert-token-/);
        if(init.method==="DELETE")return stopStatus===202
          ? Response.json({id:"stop-owned",thread_id:"session-exact"},{status:202})
          : new Response(null,{status:stopStatus});
        protocolReads++;
        return protocolReads===1&&status!==200?new Response(null,{status}):Response.json({items:[]});
      };
      const connect = await browserConnector(fetch);
      const execution = connect({ ...browserConnectionOptions(protocol), conversationId: "conversation-owned" });
      if(status===403||status===503) {await expect(execution).rejects.toThrow("History unavailable");expect(authorizations).toBe(1);expect(protocolReads).toBe(1);return;}
      const access=await execution;
      expect(authorizations).toBe(status===401?2:1);
      expect(access.threadId).toBe("thread-exact");
      if(protocol==="ai-sdk") {
        const reconnect = new URL(access.reconnectUrl("message/7"));
        expect(reconnect.pathname).toBe("/v1/ai-sdk/threads/thread-exact/stream");
        expect(reconnect.searchParams.get("after")).toBe("message/7");
      }
      const before=requests.length;
      await expect(access.request("https://other.example.test/steal")).rejects.toThrow("Unexpected protocol destination");expect(requests).toHaveLength(before);
      await expect(access.request("https://app.example.test/unrelated/private")).rejects.toThrow("Unexpected protocol destination");
      expect(requests).toHaveLength(before);
      await access.stop();stopStatus=503;await expect(access.stop()).rejects.toThrow("Stop refused");
    });

    it(`${protocol} renews the original HTTP request and refuses a changed binding`, async () => {
      // B2 POST401 -> same method/bytes, new narrow bearer, one renewal. B3
      // renewal changing the existing thread -> no retry to the other binding.
      // Both use the real common file; neither condition creates a Session.
      for (const changed of [false, true]) {
        let grants = 0, posts = 0;
        const sent: { method: string; body: string; authorization: string | null }[] = [];
        const connect = await browserConnector(async (input, init) => {
          const request = new Request(input, init);
          if (request.url.endsWith("/api/awaken-token")) return Response.json({
            access_token: `inert-token-${++grants}`, expires_at: "2099-01-01T00:00:00Z", // awaken-allow(secret): controlled narrow credential
            thread_id: changed && grants > 1 ? "foreign-thread" : "thread-exact", agent_id: "reviewer",
          });
          if (request.method === "GET") return Response.json({ items: [] });
          sent.push({ method: request.method, body: await request.text(), authorization: request.headers.get("Authorization") });
          return new Response(null, { status: ++posts === 1 ? 401 : 202 });
        });
        const access = await connect({ ...browserConnectionOptions(protocol), conversationId: "conversation-owned" });
        const body = JSON.stringify({ message: { id: "original-message", text: "do not replace" } });
        const submission = access.request(new Request(access.runUrl, { method: "POST", body }));
        if (changed) {
          await expect(submission).rejects.toThrow("binding changed");
          expect(sent).toHaveLength(1);
        } else {
          expect((await submission).status).toBe(202);
          expect(sent).toEqual([
            { method: "POST", body, authorization: "Bearer inert-token-1" },
            { method: "POST", body, authorization: "Bearer inert-token-2" },
          ]);
        }
        expect(grants).toBe(2);
      }
    });

    it(`${protocol} browser file boundaries contain valid native client syntax`,()=>{
      // D6 each documented filename -> independently parseable module; AI uses
      // useChat/DefaultChatTransport, AG uses HttpAgent, not a Managed wrapper.
      const files = browserIntegrationFiles(protocol);
      expect(files).toHaveLength(2);
      expect(files[0]).toEqual({ path: "src/browser-access.ts", content: canonicalAccess });
      for (const file of files) {
        const result = ts.transpileModule(file.content, { fileName: file.path, reportDiagnostics: true,
          compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.ESNext, jsx: ts.JsxEmit.ReactJSX } });
        expect(result.diagnostics?.filter(d => d.category === ts.DiagnosticCategory.Error)).toEqual([]);
      }
      expect(files[1].content).toContain(protocol === "ai-sdk" ? "from '@ai-sdk/react'" : 'from "@ag-ui/client"');
      expect(files[1].content).not.toContain("serviceKey");
      if (protocol === "ai-sdk") expect(files[1]).toEqual({ path: "src/Chat.tsx", content: canonicalChat });
      const markdown = integrationMarkdown(context(protocol)), prompt = integrationPrompt(context(protocol));
      for (const file of files) {
        expect(markdown).toContain(file.content);
        expect(prompt).toContain(JSON.stringify(file.content));
        expect(prompt).toContain(JSON.stringify(file.path));
      }
      expect(prompt).toContain('"browser_connection_options"');
    });
  }
});

it.each([false,true])("the copied A2A example executes the installed SDK without leaking to a foreign card (foreign=%s)",async foreign=>{
  // DT-A2A C1 same-origin card -> original SDK discovery+one send. C2 card
  // advertises another origin -> refuse before forwarding the service key.
  const calls:string[]=[];
  const fetch=async(request:Request)=>{
    const path=new URL(request.url).pathname;calls.push(request.url);
    expect(request.headers.get("Authorization")).toBe("Bearer inert-backend-key");
    if(path.endsWith("agent-card.json"))return Response.json({protocolVersion:"0.3.0",name:"Fixture",description:"Controlled peer",version:"1",url:foreign?"https://other.example.test/rpc":"https://agents.example.test/v1/a2a",capabilities:{streaming:true},defaultInputModes:["text"],defaultOutputModes:["text"],skills:[]});
    const body=await request.json();
    return Response.json({jsonrpc:"2.0",id:body.id,result:{kind:"message",role:"agent",messageId:"answer",contextId:body.params.message.contextId,parts:[{kind:"text",text:"Controlled A2A answer"}]}});
  };
  const run=new AsyncFunction("randomUUID","ClientFactory","ClientFactoryOptions","DefaultAgentCardResolver","JsonRpcTransportFactory","fetch","process","console",strip(a2aClientExample()));
  const logs:unknown[]=[];
  const execution=run(randomUUID,a2a.ClientFactory,a2a.ClientFactoryOptions,a2a.DefaultAgentCardResolver,a2a.JsonRpcTransportFactory,fetch,{env:{AWAKEN_BASE_URL:"https://agents.example.test",AWAKEN_API_KEY:"inert-backend-key"}},{log:(...values:unknown[])=>logs.push(values)}); // awaken-allow(secret): inert installed-SDK fixture
  if(foreign)await expect(execution).rejects.toThrow("different origin");else{await execution;expect(JSON.stringify(logs)).toContain("Controlled A2A answer");}
  expect(calls).toHaveLength(foreign?1:2);expect(calls.every(url=>new URL(url).origin==="https://agents.example.test")).toBe(true);
});

it("the copied MCP example initializes and lists through the installed SDK without executing tools",async()=>{
  // DT-MCP explicit URL+dedicated token -> initialize/initialized/tools-list
  // and close. No tools/call, Managed Session or service credential is sent.
  const methods:string[]=[];
  class Transport extends StreamableHTTPClientTransport {
    constructor(url:URL,options:object) {super(url,{...options,fetch:async(input:RequestInfo|URL,init?:RequestInit)=>{
      const request=new Request(input,init);
      expect(request.headers.get("Authorization")).toBe("Bearer inert-dedicated-mcp");
      const body=await request.json();methods.push(body.method);
      if(body.id===undefined)return new Response(null,{status:202});
      const result=body.method==="initialize"?{protocolVersion:"2025-11-25",capabilities:{tools:{}},serverInfo:{name:"fixture",version:"1"}}:{tools:[{name:"reviewed-read",inputSchema:{type:"object"}}]};
      return Response.json({jsonrpc:"2.0",id:body.id,result});
    }});}
  }
  const logs:unknown[]=[];
  await new AsyncFunction("Client","StreamableHTTPClientTransport","process","console",strip(mcpClientExample()))(Client,Transport,{env:{AWAKEN_BASE_URL:"https://agents.example.test",AWAKEN_MCP_TOKEN:"inert-dedicated-mcp"}},{log:(value:unknown)=>logs.push(value)}); // awaken-allow(secret): inert dedicated MCP transport fixture
  expect(methods).toEqual(["initialize","notifications/initialized","tools/list"]);expect(logs).toContainEqual(["reviewed-read"]);
});

it("the documented AG-UI retry reads history and resends the exact original SDK Run",async()=>{
  // DT-RETRY R1 uncertain 503 -> keep the original SDK message/Run snapshot;
  // R2 new input while uncertain -> refuse with zero network calls;
  // R3 explicit retry -> read authoritative history first, then the installed
  // SDK emits the same body/Run id, never another message or new Session.
  const bodies:Record<string,unknown>[]=[],events:string[]=[];
  const access={agentId:"reviewer",agentUrl:"https://app.example.test/v1/ag-ui/agents/reviewer",threadId:"thread-exact",messages:[],
    readMessages:async()=>{events.push("read-history");return [];},stop:async()=>{},
    request:async(_input:string,init:RequestInit)=>{
      const body=JSON.parse(String(init.body));bodies.push(body);events.push("run");
      if(bodies.length===1)return new Response("Controlled unconfirmed write",{status:503});
      return new Response([
        {type:"RUN_STARTED",threadId:body.threadId,runId:body.runId},
        {type:"RUN_FINISHED",threadId:body.threadId,runId:body.runId},
      ].map(value=>`data: ${JSON.stringify(value)}\n\n`).join(""),{headers:{"content-type":"text/event-stream"}});
    },
  };
  const native = browserIntegrationFiles("ag-ui").find(file => file.path === "src/chat.js")!.content;
  const open=await new AsyncFunction("HttpAgent","connectAwaken","crypto",strip(native)+"\nreturn openConversation;")(HttpAgent,async()=>access,{randomUUID});
  const conversation=await open("conversation-owned",()=>{});
  await expect(conversation.send("Original request")).rejects.toThrow();
  await expect(conversation.send("New draft must not replace it")).rejects.toThrow("original request");
  expect(bodies).toHaveLength(1);
  await conversation.retryOriginal();
  expect(bodies).toHaveLength(2);expect(bodies[1]).toEqual(bodies[0]);
  expect(events).toEqual(["run","read-history","run"]);
});

describe("application-neutral starter contract", () => {
  it.each(["en", "zh", "ja", "ar"] as const)("exports compact, canonical, application-neutral contract for %s", (locale) => {
    expect(appStarterDocsUrl(locale)).toBe(
      locale === "zh"
        ? "https://awakenworks.com/zh/llms-app-starter.txt"
        : "https://awakenworks.com/llms-app-starter.txt",
    );
    const prompt = applicationStarterPrompt(locale, "https://agents.example.test///");
    expect(prompt).toContain("https://agents.example.test");
    expect(prompt).not.toContain("https://agents.example.test///");
    expect(prompt).toContain("/v1/awaken/sessions/:id/*");
    expect(prompt).toContain("/v1/awaken/agents/:id/extensions");
    expect(prompt).toContain("allowed_origin");
    expect(prompt).toContain("browser_origins");
    expect(prompt).toContain("/v1/sessions");
    expect(prompt).toContain("/v1/ai-sdk/threads");
    expect(prompt).toContain("SKILL.md");
    expect(prompt).toContain("user.tool_confirmation");
    expect(prompt).toContain("DefaultChatTransport");
    expect(prompt).toContain("res.on('close')");
    expect(Buffer.byteLength(prompt, "utf8")).toBeLessThan(24_576);
    expect(prompt).not.toMatch(/豆包|WorkBuddy|Claude Design/i);

    const aiSdkBundle = applicationStarterPrompt(locale, "https://agents.example.test", "ai-sdk");
    expect(aiSdkBundle).toContain("lastAssistantMessageIsCompleteWithApprovalResponses");
    expect(aiSdkBundle).not.toContain("new HttpAgent");
    const agUiBundle = applicationStarterPrompt(locale, "https://agents.example.test", "ag-ui");
    expect(agUiBundle).toContain("new HttpAgent");
    expect(agUiBundle).not.toContain("lastAssistantMessageIsCompleteWithApprovalResponses");

    const gatewayBundle = applicationStarterPrompt(locale, "https://agents.example.test", "llm-gateway");
    expect(gatewayBundle).toContain("POST /v1/messages");
    expect(gatewayBundle).toContain("POST /v1/responses");
    expect(gatewayBundle).toContain("GET /v1/config/catalog");
    expect(gatewayBundle).toContain("/v1/awaken/sessions/:id/*");
  });

  it("stays single-source with docs/llms.txt for LLM Gateway and Track B Rust Embedded SDK", () => {
    const index = llmsIndexDocument();
    expect(index).toContain("protocols/api-surface.md");
    expect(index).toContain("protocols/llm-gateway.md");
    expect(index).toContain("guides/rust-embedded-agent.md");
    expect(index).not.toContain("/v1/awaken/client-tokens");

    const gateway = protocolContractDocument("en", "llm-gateway");
    expect(gateway).toContain("POST /v1/messages");
    expect(gateway).toContain("POST /v1/chat/completions");
    expect(gateway).toContain("POST /v1/responses");

    const rustDoc = rustEmbeddedContractDocument();
    expect(rustDoc).toContain("awaken-runtime");
    expect(rustDoc).toContain("awaken-provider-genai");
    expect(rustDoc).toContain("MemoryCommitCoordinator");
    expect(rustDoc).toContain("FsCommitCoordinator");
    expect(rustDoc).not.toContain("/v1/awaken/client-tokens");
  });

  it("exports UI-selected session configuration as canonical user-blind session + token curl commands without secrets", () => {
    const cmd = clientSessionCurlExample({
      baseUrl: "https://agents.example.test///",
      agentId: "doc-reviewer",
      agentVersion: 3,
      environmentId: "env_default",
      protocol: "ai-sdk",
      readOnly: true,
    });
    expect(cmd).toContain('POST "https://agents.example.test/v1/sessions"');
    expect(cmd).toContain('POST "https://agents.example.test/v1/awaken/sessions/$SESSION_ID/tokens"');
    expect(cmd).toContain("Bearer $AWAKEN_API_KEY");
    expect(cmd).toContain('"id": "doc-reviewer"');
    expect(cmd).toContain('"version": 3');
    expect(cmd).toContain('"thread.messages.read"');
    expect(cmd).not.toContain('"thread.run"');
    expect(cmd).toContain('"allowed_origin": "https://app.example.com"');
    expect(cmd).toContain('"expires_in_seconds": 300');
    expect(cmd).not.toContain("/v1/awaken/client-sessions");
    expect(cmd).not.toContain("owner");
  });
});
