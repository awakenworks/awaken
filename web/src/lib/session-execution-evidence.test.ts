import { describe, expect, it } from "vitest";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { AgentsI18nProvider, text as uiText, useAgentsI18n, type AgentsLocale } from "../i18n";
import { activeSessionRun, currentToolApproval, executionEvidencePath, placementBlockerMessage, sessionRunDispatchPath, toolApprovalScope, verifySessionRunDispatch, type SessionExecutionEvidence, type SessionRunDispatchObservation, type CurrentRunRequest } from "./session-execution-evidence";

const base = "/v1/workspaces/exact/sessions/original";
const evidence: SessionExecutionEvidence = { session_id: "original", agent_id: "agent", model: "model", execution_model_ref: "model",
  runs: [{ run_id: "run-original", state: "Running", model_requests: [] }] };
const observation: SessionRunDispatchObservation = { session_id: "original", run_id: "run-original", phase: "admission_pending" };

describe("exact waiting-Run observation", () => {
  it("joins current review only through the original source and stable Awaiting occurrence", () => {
    // R1 exact Session + public Event or Message source -> current request;
    // R2 equal call/correlation but foreign Message/Thread/Event/Session ->
    // unavailable; R3 duplicate candidates -> refuse ambiguity. R4 a growing
    // prefix 17->22 retains the same draft scope; R5 later Awaiting reusing
    // call/correlation has a new cursor and cannot inherit an old response.
    const request: CurrentRunRequest = { thread_id:"original",run_id:"run-original",thread_version:17,awaiting_cursor:"7002",
      reason:"ToolPermission",deadline_ms:null,call_id:"same-call",correlation_id:"same-correlation",tool_id:"write",source_message_id:"message-original",review:{kind:"arguments",arguments_json:'{"path":"/exact"}'} };
    const current = { ...evidence, current_requests:[{tool_use_id:"public-event",request}] };
    expect(executionEvidencePath(base,true)).toContain("include_tool_review=true");
    expect(currentToolApproval(current,base,{toolUseId:"public-event"})).toEqual(request);
    expect(currentToolApproval(current,base,{messageId:"message-original",callId:"same-call",threadId:"original"})).toEqual(request);
    expect(currentToolApproval(current,base,{messageId:"message-previous",callId:"same-call",threadId:"original"})).toBeUndefined();
    expect(currentToolApproval(current,base,{messageId:"message-original",callId:"same-call",threadId:"other"})).toBeUndefined();
    // The Application Access Token may name a different external Thread UUID;
    // its original binding resolves to this Managed Session's primary Thread.
    // Comparing that UUID as Native identity would disable every legal preview.
    expect(currentToolApproval(current,base,{messageId:"message-original",callId:"same-call",threadId:"external-application-thread-uuid"})).toBeUndefined();
    expect(currentToolApproval(current,base,{toolUseId:"previous-event"})).toBeUndefined();
    expect(currentToolApproval({...current,session_id:"foreign"},base,{toolUseId:"public-event"})).toBeUndefined();
    expect(currentToolApproval({...current,current_requests:[...current.current_requests,...current.current_requests]},base,{toolUseId:"public-event"})).toBeUndefined();
    expect(toolApprovalScope({...request,thread_version:22})).toBe(toolApprovalScope(request));
    expect(toolApprovalScope({...request,awaiting_cursor:"7009"})).not.toBe(toolApprovalScope(request));
    expect(currentToolApproval({...current,current_requests:[{tool_use_id:"public-event",request:{...request,awaiting_cursor:"0"}}]},base,{toolUseId:"public-event"})).toBeUndefined();
    // ClientExecution is the producer's ExternalEvent and remains a custom
    // output submission, never permission confirmation. The same closed
    // selector/source fence is reused, with no cross-kind current proof.
    const custom = {...current,current_requests:[{tool_use_id:"public-event",request:{...request,reason:"ExternalEvent" as const}}]};
    expect(currentToolApproval(custom,base,{toolUseId:"public-event"})).toBeUndefined();
    expect(currentToolApproval(current,base,{toolUseId:"public-event"},"ExternalEvent")).toBeUndefined();
    expect(currentToolApproval(custom,base,{toolUseId:"public-event"},"ExternalEvent")?.reason).toBe("ExternalEvent");
    expect(currentToolApproval(custom,base,{toolUseId:"foreign-event"},"ExternalEvent")).toBeUndefined();
  });
  it("selects only one original Running primary Run", () => {
    // R1 exact Session + one canonical Running -> that id; R2 none, unknown,
    // ended, or multiple candidates -> unknown (no guessed ordering); R3 a
    // foreign Session -> no request. Mutable Agent/Worker state is not input.
    expect(activeSessionRun(evidence, base)).toBe("run-original");
    expect(activeSessionRun(undefined, base)).toBeUndefined();
    expect(activeSessionRun({ ...evidence, session_id: "foreign" }, base)).toBeUndefined();
    for (const state of ["running", "Awaiting", { Ended: "Complete" }, undefined]) {
      expect(activeSessionRun({ ...evidence, runs: [{ ...evidence.runs[0]!, state }] }, base)).toBeUndefined();
    }
    expect(activeSessionRun({ ...evidence, runs: [...evidence.runs, { ...evidence.runs[0]!, run_id: "another" }] }, base)).toBeUndefined();
  });

  it("reads an original active admission before a Runtime commit without inventing state", () => {
    // DT-PRECOMMIT U1 exact Root coordinate + no committed Run -> that same
    // diagnostic address, with runs still empty. U2 retired/legacy absence or
    // foreign Session -> unknown. U3 conflicting/multiple Runtime identities
    // -> unknown. U4 matching committed coordinate retains the original path.
    const pending = { ...evidence, primary_activity_run_id: "run-admitted", runs: [] };
    expect(activeSessionRun(pending, base)).toBe("run-admitted");
    expect(pending.runs).toEqual([]);
    expect(activeSessionRun({ ...pending, primary_activity_run_id: undefined }, base)).toBeUndefined();
    expect(activeSessionRun({ ...pending, session_id: "foreign" }, base)).toBeUndefined();
    expect(activeSessionRun({ ...evidence, primary_activity_run_id: "another" }, base)).toBeUndefined();
    expect(activeSessionRun({ ...evidence, primary_activity_run_id: "run-original" }, base)).toBe("run-original");
    expect(activeSessionRun({ ...evidence, primary_activity_run_id: "run-original", runs: [...evidence.runs, { ...evidence.runs[0]!, run_id: "another" }] }, base)).toBeUndefined();
  });

  it("retains original scope and rejects a foreign response before caching it", () => {
    // R4 reserved Run characters -> one encoded path segment under the same
    // Workspace/Session; R5 foreign Session or Run -> rejection, never a late
    // healthy observation for the current conversation. Query keys also retain
    // the exact Run identity, so a changed Run cannot display its predecessor.
    expect(sessionRunDispatchPath(base, "run/a?b")).toBe("/v1/workspaces/exact/awaken/sessions/original/runs/run%2Fa%3Fb/dispatch");
    expect(verifySessionRunDispatch(base, "run-original", observation)).toBe(observation);
    expect(() => verifySessionRunDispatch(base, "run-original", { ...observation, session_id: "foreign" })).toThrow("another Session or Run");
    expect(() => verifySessionRunDispatch(base, "run-original", { ...observation, run_id: "foreign" })).toThrow("another Session or Run");
  });

  it("explains owner blocker codes without inventing a healthy fallback", () => {
    // R6 current typed owner rejection -> actionable category only; R7 old or
    // unknown code -> explicitly not supplied, never 'ready' or completion.
    expect(placementBlockerMessage("environment_incompatible")).toContain("read-only input requirements");
    expect(placementBlockerMessage("capacity_unavailable")).toContain("capacity");
    expect(placementBlockerMessage("future-owner-code")).toBe("This deployment did not provide Worker compatibility details.");
    // R8 definition means the candidate's own recorded manifest fingerprint;
    // R9 LocalOnly requires the local execution path, never a promise that
    // registering an arbitrary local Worker can admit this original Run.
    expect(placementBlockerMessage("definition_unavailable")).toContain("its recorded fingerprint");
    expect(placementBlockerMessage("local_execution_required")).toContain("local execution path; the current candidate Worker is not eligible");
    expect(observation.readiness).toBeUndefined();
  });
  it.each([
    ["en", "The saved MCP access requirements for this Run are invalid. Review its execution configuration."],
    ["zh", "此 Run 冻结的 MCP 访问要求无效。请检查其执行配置。"],
    ["ja", "この Run に保存された MCP アクセス要件が無効です。実行設定を確認してください。"],
    ["ar", "متطلبات الوصول إلى MCP المحفوظة لهذا التشغيل غير صالحة. راجع إعدادات تنفيذه."],
  ] as const)("explains an invalid frozen Run MCP projection through the original %s catalog", async (locale: AgentsLocale, expected) => {
    // DT-MCP-DIAGNOSTIC C1 exact serialized owner code + C2 admitted locale ->
    // E1 one fixed Run-configuration explanation via the same map/uiText path
    // as WaitingRunDetails. It is neither a Worker fingerprint/protocol mismatch
    // nor missing credentials. C3 unknown or payload-suffixed code -> the
    // original unknown observation; no raw MCP data becomes a displayed reason.
    function Diagnostic() {
      return createElement("output", null, uiText(placementBlockerMessage("invalid_session_mcp_projection")));
    }
    // SSR does not run the provider's layout effect. Admit through the same
    // public locale command as LanguageSelect, so imperative uiText and React
    // rendering use the original shared store rather than a test translator.
    let setLocale!: ReturnType<typeof useAgentsI18n>["setLocale"];
    function LocaleCommand() { setLocale = useAgentsI18n().setLocale; return null; }
    renderToStaticMarkup(createElement(AgentsI18nProvider, { initialLocale: "en", children: createElement(LocaleCommand) }));
    try {
      expect(await setLocale(locale)).toBe(true);
      expect(renderToStaticMarkup(createElement(AgentsI18nProvider, { initialLocale: locale, children: createElement(Diagnostic) })))
        .toBe(`<output>${expected}</output>`);
    } finally { await setLocale("en"); }
    const unknown = placementBlockerMessage("invalid_session_mcp_projection: untrusted-source-payload");
    expect(unknown).toBe("This deployment did not provide Worker compatibility details.");
    expect(unknown).not.toContain("untrusted-source-payload");
    expect(placementBlockerMessage("invalid_session_mcp_projection")).not.toBe(placementBlockerMessage("definition_unavailable"));
    expect(placementBlockerMessage("protocol_incompatible")).toBe("A candidate Worker does not support the required execution protocol.");
    expect(placementBlockerMessage("credential_unavailable")).toBe("A candidate Worker does not have current verification for the required execution credentials.");
  });

});
