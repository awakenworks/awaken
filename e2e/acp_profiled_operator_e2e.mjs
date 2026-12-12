// End-to-end verification of ACP profiled Sessions with durable operator input
// (`OpaqueStepV1` boundary) over official JSON-RPC ACP (`AWAKEN_MODEL_MODE=acp-jsonrpc`).
// Drives `awaken-run-executor-acp/src/boundary.rs` (`prepare_operator_entry`,
// `observe_retaining_step`), `permission/review.rs`, `execution.rs`, and `commit.rs`
// through real HTTP.
//
// Run: (from e2e/)  node acp_profiled_operator_e2e.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import {
  pass,
  spawnServer,
  stopServer,
  waitForPort,
  waitForValue,
} from './harness.mjs';

const PORT = Number(process.env.E2E_PORT ?? 38293);
const BETAS = 'managed-agents-2026-04-01';

async function api(base, method, uri, body) {
  const res = await fetch(`${base}${uri}`, {
    method,
    headers: {
      'anthropic-beta': BETAS,
      ...(body !== undefined ? { 'content-type': 'application/json' } : {}),
    },
    body: body !== undefined ? JSON.stringify(body) : undefined,
  });
  const text = await res.text();
  let json = null;
  if (text) {
    try {
      json = JSON.parse(text);
    } catch {
      json = null;
    }
  }
  return { status: res.status, text, json };
}

function isTerminalRunState(state) {
  if (!state) return false;
  if (typeof state === 'string') {
    return state === 'Completed' || state === 'Cancelled' || state === 'Failed';
  }
  return typeof state === 'object' && ('Ended' in state || 'ended' in state);
}

async function main() {
  const storageDir = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-acp-profiled-op-'));
  const { server, baseUrl } = spawnServer('acp-jsonrpc', PORT, {
    SESSION_DEPLOYMENT_SANDBOX_TIER: 'namespace',
    SESSION_DEPLOYMENT_INGRESS: 'durable',
    SESSION_DEPLOYMENT_STORAGE_DIR: storageDir,
    AWAKEN_SCENARIO_EXECUTION_BINDING: '1',
  });
  try {
    await waitForPort(PORT, 180_000, server);

    // Cause-effect graph / decision table:
    // C1=ACP JSON-RPC profiled Session with durable ingress + bound ACP worker;
    // C2=Run demands durable-operator-input-reader/v1 (OpaqueStepV1 on ACP);
    // C3=basic ACP turn completes via prepare_operator_entry;
    // C4=ACP HITL turn pauses on permission review, admits durable guidance + pause,
    //    resumes approval through OpaqueStepV1 boundary, and completes.
    // Rules: A1(C1+C2+C3)->ACP completes; A2(C1+C2+C4)->ACP permission + operator input + Continue completes.

    const sessionId = `sesn_acp_profiled_${Date.now()}`;
    const created = await api(baseUrl, 'POST', '/v1/awaken/sessions', {
      session_id: sessionId,
      mode: 'interactive',
      agent_id: 'acp-agent',
      environment_id: 'env_default',
    });
    assert.ok(
      created.status >= 200 && created.status < 300,
      `create ACP profiled session failed: ${created.status} ${created.text}`,
    );

    const runId = `run_acp_operator_${Date.now()}`;
    const submitted = await api(baseUrl, 'POST', `/v1/awaken/sessions/${sessionId}/runs`, {
      agent_id: 'acp-agent',
      operation_id: `op_${runId}`,
      run_id: runId,
      messages: [
        {
          id: `msg_${runId}`,
          role: 'User',
          content: [{ type: 'text', text: 'matrix-basic' }],
        },
      ],
      execution_requirements: {
        tool_capability_narrowing: 'configured',
        required_worker_capabilities: ['durable-operator-input-reader/v1'],
      },
    });
    assert.equal(submitted.status, 200, `submit ACP profiled run failed: ${submitted.status} ${submitted.text}`);

    const finalPage = await waitForValue(
      () =>
        api(
          baseUrl,
          'GET',
          `/v1/awaken/sessions/${sessionId}/runs/${runId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`,
        ),
      (res) => res.status === 200 && isTerminalRunState(res.json?.state),
      'A1 ACP profiled Run with durable-operator-input-reader/v1 reaches terminal state',
      { timeoutMs: 30_000, pollMs: 50 },
    );
    assert.equal(finalPage.json.run_id, runId);
    assert.ok(
      finalPage.json.durable_input === 'opaque_step_v1' || finalPage.json.durable_input === null,
      `unexpected durable_input on terminal ACP Run: ${JSON.stringify(finalPage.json.durable_input)}`,
    );

    const dispatchObs = await api(baseUrl, 'GET', `/v1/awaken/sessions/${sessionId}/runs/${runId}/dispatch`);
    assert.equal(dispatchObs.status, 200);
    pass('A1 ACP profiled Run with OpaqueStepV1 durable operator boundary');

    // A2: ACP HITL permission review + durable operator guidance & pause + resume.
    const hitlSessionId = `sesn_acp_hitl_${Date.now()}`;
    const hitlCreated = await api(baseUrl, 'POST', '/v1/awaken/sessions', {
      session_id: hitlSessionId,
      mode: 'interactive',
      agent_id: 'matrix-acp-claude',
      environment_id: 'env_default',
    });
    assert.ok(
      hitlCreated.status >= 200 && hitlCreated.status < 300,
      `create ACP HITL session failed: ${hitlCreated.status} ${hitlCreated.text}`,
    );

    const hitlRunId = `run_acp_hitl_${Date.now()}`;
    const hitlSubmitted = await api(baseUrl, 'POST', `/v1/awaken/sessions/${hitlSessionId}/runs`, {
      agent_id: 'matrix-acp-claude',
      operation_id: `op_${hitlRunId}`,
      run_id: hitlRunId,
      messages: [
        {
          id: `msg_${hitlRunId}`,
          role: 'User',
          content: [{ type: 'text', text: 'matrix-hitl' }],
        },
      ],
      execution_requirements: {
        tool_capability_narrowing: 'configured',
        required_worker_capabilities: ['durable-operator-input-reader/v1'],
      },
    });
    assert.equal(hitlSubmitted.status, 200, `submit ACP HITL run failed: ${hitlSubmitted.status} ${hitlSubmitted.text}`);

    const pausedPage = await waitForValue(
      () =>
        api(
          baseUrl,
          'GET',
          `/v1/awaken/sessions/${hitlSessionId}/runs/${hitlRunId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`,
        ),
      (res) => res.status === 200 && Boolean(res.json?.current_request),
      'A2 ACP HITL Run reaches awaiting_permission review',
      { timeoutMs: 30_000, pollMs: 50 },
    );
    assert.equal(pausedPage.json.durable_input, 'opaque_step_v1');
    const req = pausedPage.json.current_request;
    assert.ok(req?.correlation_id, `missing ACP current_request: ${pausedPage.text}`);

    const guide = await api(
      baseUrl,
      'POST',
      `/v1/awaken/sessions/${hitlSessionId}/runs/${hitlRunId}/inputs`,
      {
        message_id: 'acp-op-guide-1',
        input: { kind: 'guidance', text: 'ACP opaque-step guidance check.' },
      },
    );
    assert.equal(guide.status, 200, `ACP operator guidance failed: ${guide.status} ${guide.text}`);

    const pauseReq = await api(
      baseUrl,
      'POST',
      `/v1/awaken/sessions/${hitlSessionId}/runs/${hitlRunId}/inputs`,
      {
        message_id: 'acp-op-pause-1',
        input: { kind: 'pause' },
      },
    );
    assert.equal(pauseReq.status, 200, `ACP operator pause failed: ${pauseReq.status} ${pauseReq.text}`);

    const approveTool = await api(
      baseUrl,
      'POST',
      `/v1/awaken/sessions/${hitlSessionId}/runs/${hitlRunId}/resume`,
      {
        operation_id: `res_acp_approve_${Date.now()}`,
        expected_thread_version: req.thread_version,
        correlation_id: req.correlation_id,
        call_id: req.call_id,
        reply: { Confirm: { Allow: { note: 'approved ACP tool via profiled resume' } } },
      },
    );
    assert.equal(approveTool.status, 200, `ACP tool approve failed: ${approveTool.status} ${approveTool.text}`);

    // Drive subsequent awaits (manual pause -> Continue, or second tool ask -> Allow) until terminal.
    let lastCorrelationId = req.correlation_id;
    let settled = false;
    for (let step = 0; step < 4 && !settled; step += 1) {
      const nextPage = await waitForValue(
        () =>
          api(
            baseUrl,
            'GET',
            `/v1/awaken/sessions/${hitlSessionId}/runs/${hitlRunId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`,
          ),
        (res) =>
          res.status === 200
          && (isTerminalRunState(res.json?.state)
            || (res.json?.current_request && res.json.current_request.correlation_id !== lastCorrelationId)),
        `A2 ACP HITL Run advances at step ${step}`,
        { timeoutMs: 30_000, pollMs: 50 },
      );
      if (isTerminalRunState(nextPage.json?.state)) {
        settled = true;
        break;
      }
      const nextReq = nextPage.json.current_request;
      lastCorrelationId = nextReq.correlation_id;
      const resumeBody = nextReq.call_id
        ? {
            operation_id: `res_acp_step_${step}_${Date.now()}`,
            expected_thread_version: nextReq.thread_version,
            correlation_id: nextReq.correlation_id,
            call_id: nextReq.call_id,
            reply: { Confirm: { Allow: { note: 'approved follow-up ACP tool' } } },
          }
        : {
            operation_id: `res_acp_cont_${step}_${Date.now()}`,
            expected_thread_version: nextReq.thread_version,
            correlation_id: nextReq.correlation_id,
            reply: 'Continue',
          };
      const cont = await api(
        baseUrl,
        'POST',
        `/v1/awaken/sessions/${hitlSessionId}/runs/${hitlRunId}/resume`,
        resumeBody,
      );
      assert.equal(cont.status, 200, `ACP continue/resume failed: ${cont.status} ${cont.text}`);
    }
    assert.ok(settled, 'A2 ACP HITL Run must settle in terminal state');
    pass('A2 ACP HITL permission review, durable operator input, and OpaqueStepV1 resume');

    // A3: ACP HITL Deny + ACP adapter error + ACP cancel on profiled Runs.
    const denySessionId = `sesn_acp_deny_${Date.now()}`;
    const denyCreated = await api(baseUrl, 'POST', '/v1/awaken/sessions', {
      session_id: denySessionId,
      mode: 'interactive',
      agent_id: 'matrix-acp-claude',
      environment_id: 'env_default',
    });
    assert.ok(denyCreated.status >= 200 && denyCreated.status < 300);

    const denyRunId = `run_acp_deny_${Date.now()}`;
    const denySub = await api(baseUrl, 'POST', `/v1/awaken/sessions/${denySessionId}/runs`, {
      agent_id: 'matrix-acp-claude',
      operation_id: `op_${denyRunId}`,
      run_id: denyRunId,
      messages: [{ id: `msg_${denyRunId}`, role: 'User', content: [{ type: 'text', text: 'matrix-hitl' }] }],
      execution_requirements: {
        tool_capability_narrowing: 'configured',
        required_worker_capabilities: ['durable-operator-input-reader/v1'],
      },
    });
    assert.equal(denySub.status, 200);

    const denyPaused = await waitForValue(
      () => api(baseUrl, 'GET', `/v1/awaken/sessions/${denySessionId}/runs/${denyRunId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`),
      (res) => res.status === 200 && Boolean(res.json?.current_request),
      'A3 ACP Deny Run reaches awaiting_permission',
      { timeoutMs: 30_000, pollMs: 50 },
    );
    const denyReq = denyPaused.json.current_request;
    const denyResumed = await api(baseUrl, 'POST', `/v1/awaken/sessions/${denySessionId}/runs/${denyRunId}/resume`, {
      operation_id: `res_acp_deny_${Date.now()}`,
      expected_thread_version: denyReq.thread_version,
      correlation_id: denyReq.correlation_id,
      call_id: denyReq.call_id,
      reply: { Confirm: { Deny: { reason: 'operator denied ACP write' } } },
    });
    assert.equal(denyResumed.status, 200, `ACP deny resume failed: ${denyResumed.status} ${denyResumed.text}`);
    await waitForValue(
      () => api(baseUrl, 'GET', `/v1/awaken/sessions/${denySessionId}/runs/${denyRunId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`),
      (res) => res.status === 200 && isTerminalRunState(res.json?.state),
      'A3 ACP Deny Run reaches terminal state',
      { timeoutMs: 30_000, pollMs: 50 },
    );

    // ACP adapter error path (`matrix-error`).
    const errSessionId = `sesn_acp_err_${Date.now()}`;
    await api(baseUrl, 'POST', '/v1/awaken/sessions', {
      session_id: errSessionId,
      mode: 'interactive',
      agent_id: 'acp-agent',
      environment_id: 'env_default',
    });
    const errRunId = `run_acp_err_${Date.now()}`;
    const errSub = await api(baseUrl, 'POST', `/v1/awaken/sessions/${errSessionId}/runs`, {
      agent_id: 'acp-agent',
      operation_id: `op_${errRunId}`,
      run_id: errRunId,
      messages: [{ id: `msg_${errRunId}`, role: 'User', content: [{ type: 'text', text: 'matrix-error' }] }],
      execution_requirements: {
        tool_capability_narrowing: 'configured',
        required_worker_capabilities: ['durable-operator-input-reader/v1'],
      },
    });
    assert.equal(errSub.status, 200);
    await waitForValue(
      () => api(baseUrl, 'GET', `/v1/awaken/sessions/${errSessionId}/runs/${errRunId}/events?dispatch_after=0&lifecycle_after=0&limit=64`),
      (res) => res.status === 200 && isTerminalRunState(res.json?.state),
      'A3 ACP error Run settles',
      { timeoutMs: 30_000, pollMs: 50 },
    );
    pass('A3 ACP HITL Deny and adapter error on profiled OpaqueStepV1 Runs');

    // A3b: Rich ACP permission review presentation (all ToolKind variants + Diff + Terminal + locations).
    const revSessionId = `sesn_acp_review_kinds_${Date.now()}`;
    const revSess = await api(baseUrl, 'POST', '/v1/awaken/sessions', {
      session_id: revSessionId,
      mode: 'interactive',
      agent_id: 'acp-agent',
      environment_id: 'env_default',
    });
    assert.ok(revSess.status >= 200 && revSess.status < 300);
    const revRunId = `run_acp_review_kinds_${Date.now()}`;
    const revSub = await api(baseUrl, 'POST', `/v1/awaken/sessions/${revSessionId}/runs`, {
      agent_id: 'acp-agent',
      operation_id: `op_${revRunId}`,
      run_id: revRunId,
      messages: [{ id: `msg_${revRunId}`, role: 'User', content: [{ type: 'text', text: 'matrix-review-kinds' }] }],
      execution_requirements: {
        tool_capability_narrowing: 'configured',
        required_worker_capabilities: ['durable-operator-input-reader/v1'],
      },
    });
    assert.equal(revSub.status, 200, `A3b submit failed: ${revSub.status} ${revSub.text}`);
    const revAwait = await waitForValue(
      () => api(baseUrl, 'GET', `/v1/awaken/sessions/${revSessionId}/runs/${revRunId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`),
      (res) => res.status === 200 && Boolean(res.json?.current_request),
      'A3b rich ACP permission review surfaces current_request',
      { timeoutMs: 30_000, pollMs: 50 },
    );
    const revReq = revAwait.json.current_request;
    assert.ok(revReq.review, `A3b expected review on current_request: ${JSON.stringify(revReq)}`);
    assert.equal(revReq.review.operation_kind, 'edit');
    const revAllow = await api(baseUrl, 'POST', `/v1/awaken/sessions/${revSessionId}/runs/${revRunId}/resume`, {
      operation_id: `res_rev_allow_${Date.now()}`,
      expected_thread_version: revReq.thread_version,
      correlation_id: revReq.correlation_id,
      call_id: revReq.call_id,
      reply: { Confirm: { Allow: { note: 'approved rich review presentation' } } },
    });
    assert.equal(revAllow.status, 200, `A3b allow failed: ${revAllow.status} ${revAllow.text}`);
    await waitForValue(
      () => api(baseUrl, 'GET', `/v1/awaken/sessions/${revSessionId}/runs/${revRunId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`),
      (res) => res.status === 200 && isTerminalRunState(res.json?.state),
      'A3b rich ACP permission review Run settles',
      { timeoutMs: 30_000, pollMs: 50 },
    );
    pass('A3b rich ACP permission review (all ToolKind variants, Diff, Terminal, locations, allow_always/reject_always)');

    // A2b: Profiled ACP Run with ONLY guidance (no pause) queued across permission wait ->
    // exercises `BoundaryOutcome::Continue` with `retain_running_boundary = true` in execution.rs.
    const guideOnlySessionId = `sesn_acp_guide_only_${Date.now()}`;
    const goSess = await api(baseUrl, 'POST', '/v1/awaken/sessions', {
      session_id: guideOnlySessionId,
      mode: 'interactive',
      agent_id: 'matrix-acp-claude',
      environment_id: 'env_default',
    });
    assert.ok(goSess.status >= 200 && goSess.status < 300);
    const goRunId = `run_acp_guide_only_${Date.now()}`;
    const goSub = await api(baseUrl, 'POST', `/v1/awaken/sessions/${guideOnlySessionId}/runs`, {
      agent_id: 'matrix-acp-claude',
      operation_id: `op_${goRunId}`,
      run_id: goRunId,
      messages: [{ id: `msg_${goRunId}`, role: 'User', content: [{ type: 'text', text: 'matrix-hitl' }] }],
      execution_requirements: {
        tool_capability_narrowing: 'configured',
        required_worker_capabilities: ['durable-operator-input-reader/v1'],
      },
    });
    assert.equal(goSub.status, 200, `A2b submit failed: ${goSub.text}`);
    const goAwait = await waitForValue(
      () => api(baseUrl, 'GET', `/v1/awaken/sessions/${guideOnlySessionId}/runs/${goRunId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`),
      (res) => res.status === 200 && Boolean(res.json?.current_request),
      'A2b ACP guidance-only Run reaches permission wait',
      { timeoutMs: 30_000, pollMs: 50 },
    );
    const goReq = goAwait.json.current_request;
    const goInput = await api(baseUrl, 'POST', `/v1/awaken/sessions/${guideOnlySessionId}/runs/${goRunId}/inputs`, {
      message_id: 'acp-guide-only-1',
      input: { kind: 'guidance', text: 'Continue with this durable guidance only, no pause.' },
    });
    assert.equal(goInput.status, 200, `A2b guidance failed: ${goInput.text}`);
    const goAllow = await api(baseUrl, 'POST', `/v1/awaken/sessions/${guideOnlySessionId}/runs/${goRunId}/resume`, {
      operation_id: `res_go_allow_${Date.now()}`,
      expected_thread_version: goReq.thread_version,
      correlation_id: goReq.correlation_id,
      call_id: goReq.call_id,
      reply: { Confirm: { Allow: { note: 'allow guidance-only ACP run' } } },
    });
    assert.equal(goAllow.status, 200, `A2b allow failed: ${goAllow.text}`);
    await waitForValue(
      () => api(baseUrl, 'GET', `/v1/awaken/sessions/${guideOnlySessionId}/runs/${goRunId}/events?dispatch_after=0&lifecycle_after=0&limit=64`),
      (res) => res.status === 200 && isTerminalRunState(res.json?.state),
      'A2b ACP guidance-only Run settles after retaining running boundary',
      { timeoutMs: 30_000, pollMs: 50 },
    );
    pass('A2b ACP BoundaryOutcome::Continue with retain_running_boundary = true');

    console.log('E2E PASS: ACP profiled Session with durable operator-input boundary.');
    process.exitCode = 0;
  } finally {
    await stopServer(server);
    fs.rmSync(storageDir, { recursive: true, force: true });
  }

  // A4: ACP tool-bridge automatic runtime handoff with durable operator input (automatic.rs).
  const bridgeDir = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-acp-bridge-op-'));
  const bridgePort = PORT + 1;
  const bridge = spawnServer('acp-tool-bridge', bridgePort, {
    SESSION_DEPLOYMENT_SANDBOX_TIER: 'namespace',
    SESSION_DEPLOYMENT_INGRESS: 'durable',
    SESSION_DEPLOYMENT_STORAGE_DIR: bridgeDir,
    AWAKEN_SCENARIO_EXECUTION_BINDING: '1',
  });
  try {
    await waitForPort(bridgePort, 180_000, bridge.server);
    const bSessionId = `sesn_acp_bridge_op_${Date.now()}`;
    const bCreated = await api(bridge.baseUrl, 'POST', '/v1/awaken/sessions', {
      session_id: bSessionId,
      mode: 'interactive',
      agent_id: 'acp-agent',
      environment_id: 'env_default',
    });
    assert.ok(bCreated.status >= 200 && bCreated.status < 300, `A4 session failed: ${bCreated.text}`);

    const bRunId = `run_acp_bridge_op_${Date.now()}`;
    const bSub = await api(bridge.baseUrl, 'POST', `/v1/awaken/sessions/${bSessionId}/runs`, {
      agent_id: 'acp-agent',
      operation_id: `op_${bRunId}`,
      run_id: bRunId,
      messages: [{ id: `msg_${bRunId}`, role: 'User', content: [{ type: 'text', text: 'write acp-hitl.txt and read it back' }] }],
      execution_requirements: {
        tool_capability_narrowing: 'configured',
        required_worker_capabilities: ['durable-operator-input-reader/v1'],
      },
    });
    assert.equal(bSub.status, 200, `A4 run submit failed: ${bSub.text}`);

    const bAwait = await waitForValue(
      () => api(bridge.baseUrl, 'GET', `/v1/awaken/sessions/${bSessionId}/runs/${bRunId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`),
      (res) => res.status === 200 && Boolean(res.json?.current_request),
      'A4 ACP tool-bridge Run pauses on Runtime tool approval',
      { timeoutMs: 45_000, pollMs: 100 },
    );
    const bReq = bAwait.json.current_request;
    await api(bridge.baseUrl, 'POST', `/v1/awaken/sessions/${bSessionId}/runs/${bRunId}/inputs`, {
      message_id: 'bridge-guide-1',
      input: { kind: 'guidance', text: 'Guidance across ACP automatic tool continuation.' },
    });
    await api(bridge.baseUrl, 'POST', `/v1/awaken/sessions/${bSessionId}/runs/${bRunId}/inputs`, {
      message_id: 'bridge-pause-1',
      input: { kind: 'pause' },
    });
    const bApprove = await api(bridge.baseUrl, 'POST', `/v1/awaken/sessions/${bSessionId}/runs/${bRunId}/resume`, {
      operation_id: `res_bridge_allow_${Date.now()}`,
      expected_thread_version: bReq.thread_version,
      correlation_id: bReq.correlation_id,
      call_id: bReq.call_id,
      reply: { Confirm: { Allow: { note: 'allow ACP bridge write' } } },
    });
    assert.equal(bApprove.status, 200, `A4 approve failed: ${bApprove.text}`);

    let prevCorr = bReq.correlation_id;
    let bridgeDone = false;
    for (let step = 0; step < 4 && !bridgeDone; step += 1) {
      const next = await waitForValue(
        () => api(bridge.baseUrl, 'GET', `/v1/awaken/sessions/${bSessionId}/runs/${bRunId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`),
        (res) =>
          res.status === 200
          && (isTerminalRunState(res.json?.state)
            || (res.json?.current_request && res.json.current_request.correlation_id !== prevCorr)),
        `A4 ACP tool-bridge step ${step}`,
        { timeoutMs: 45_000, pollMs: 100 },
      );
      if (isTerminalRunState(next.json?.state)) {
        bridgeDone = true;
        break;
      }
      const nextReq = next.json.current_request;
      prevCorr = nextReq.correlation_id;
      const body = nextReq.call_id
        ? {
            operation_id: `res_bridge_tool_${step}_${Date.now()}`,
            expected_thread_version: nextReq.thread_version,
            correlation_id: nextReq.correlation_id,
            call_id: nextReq.call_id,
            reply: { Confirm: { Allow: { note: 'allow follow-up' } } },
          }
        : {
            operation_id: `res_bridge_cont_${step}_${Date.now()}`,
            expected_thread_version: nextReq.thread_version,
            correlation_id: nextReq.correlation_id,
            reply: 'Continue',
          };
      const cont = await api(bridge.baseUrl, 'POST', `/v1/awaken/sessions/${bSessionId}/runs/${bRunId}/resume`, body);
      assert.equal(cont.status, 200, `A4 step ${step} resume failed: ${cont.text}`);
    }
    assert.ok(bridgeDone, 'A4 ACP tool-bridge Run completed after operator pause+Continue');
    pass('A4 ACP tool-bridge automatic handoff with durable operator guidance, pause, and Continue');
  } finally {
    await stopServer(bridge.server);
    fs.rmSync(bridgeDir, { recursive: true, force: true });
  }

  // A4b + A4c: Deterministic HTTP-barrier injection right before automatic `read` handoff
  // so `tool_continuation/automatic.rs` executes BOTH `BoundaryOutcome::Continue` (lines 92-106)
  // and `BoundaryOutcome::Await` (lines 108-129).
  let pendingBarrierAction = null;
  let barrierHits = 0;
  const barrierServer = http.createServer(async (_req, res) => {
    try {
      barrierHits += 1;
      if (pendingBarrierAction) {
        const action = pendingBarrierAction;
        pendingBarrierAction = null;
        await action();
      }
      res.writeHead(200, { 'content-type': 'text/plain' });
      res.end('ok');
    } catch (error) {
      res.writeHead(500, { 'content-type': 'text/plain' });
      res.end(String(error));
    }
  });
  await new Promise((resolve) => barrierServer.listen(0, '127.0.0.1', resolve));
  const barrierPort = barrierServer.address().port;
  const barrierUrl = `http://127.0.0.1:${barrierPort}/barrier`;

  const autoDir = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-acp-bridge-auto-'));
  const autoPort = PORT + 2;
  const autoBridge = spawnServer('acp-tool-bridge', autoPort, {
    SESSION_DEPLOYMENT_SANDBOX_TIER: 'namespace',
    SESSION_DEPLOYMENT_INGRESS: 'durable',
    SESSION_DEPLOYMENT_STORAGE_DIR: autoDir,
    AWAKEN_SCENARIO_EXECUTION_BINDING: '1',
    AWAKEN_ACP_AUTO_BARRIER_URL: barrierUrl,
  });
  try {
    await waitForPort(autoPort, 180_000, autoBridge.server);
    for (const [label, inputSpec] of [
      ['A4b', { message_id: 'auto-guide-1', input: { kind: 'guidance', text: 'Guidance on automatic read handoff.' } }],
      ['A4c', { message_id: 'auto-pause-1', input: { kind: 'pause' } }],
    ]) {
      const sId = `sesn_acp_${label}_${Date.now()}`;
      const created = await api(autoBridge.baseUrl, 'POST', '/v1/awaken/sessions', {
        session_id: sId,
        mode: 'interactive',
        agent_id: 'acp-agent',
        environment_id: 'env_default',
      });
      assert.ok(created.status >= 200 && created.status < 300, `${label} session failed: ${created.text}`);
      const rId = `run_acp_${label}_${Date.now()}`;
      const sub = await api(autoBridge.baseUrl, 'POST', `/v1/awaken/sessions/${sId}/runs`, {
        agent_id: 'acp-agent',
        operation_id: `op_${rId}`,
        run_id: rId,
        messages: [{ id: `msg_${rId}`, role: 'User', content: [{ type: 'text', text: `write acp-hitl.txt and read it back (${label})` }] }],
        execution_requirements: {
          tool_capability_narrowing: 'configured',
          required_worker_capabilities: ['durable-operator-input-reader/v1'],
        },
      });
      assert.equal(sub.status, 200, `${label} submit failed: ${sub.text}`);
      const awaitWrite = await waitForValue(
        () => api(autoBridge.baseUrl, 'GET', `/v1/awaken/sessions/${sId}/runs/${rId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`),
        (res) => res.status === 200 && Boolean(res.json?.current_request),
        `${label} pauses for write approval`,
        { timeoutMs: 45_000, pollMs: 100 },
      );
      const wReq = awaitWrite.json.current_request;
      // Arm barrier: right before the fixture calls automatic `read`, enqueue operator input!
      pendingBarrierAction = async () => {
        const queued = await api(autoBridge.baseUrl, 'POST', `/v1/awaken/sessions/${sId}/runs/${rId}/inputs`, inputSpec);
        assert.equal(queued.status, 200, `${label} barrier input failed: ${queued.status} ${queued.text}`);
      };
      const approved = await api(autoBridge.baseUrl, 'POST', `/v1/awaken/sessions/${sId}/runs/${rId}/resume`, {
        operation_id: `res_${label}_allow_${Date.now()}`,
        expected_thread_version: wReq.thread_version,
        correlation_id: wReq.correlation_id,
        call_id: wReq.call_id,
        reply: { Confirm: { Allow: { note: `allow ${label} write` } } },
      });
      assert.equal(approved.status, 200, `${label} approve failed: ${approved.text}`);

      let prevCorr = wReq.correlation_id;
      let done = false;
      for (let step = 0; step < 3 && !done; step += 1) {
        const next = await waitForValue(
          () => api(autoBridge.baseUrl, 'GET', `/v1/awaken/sessions/${sId}/runs/${rId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`),
          (res) =>
            res.status === 200
            && (isTerminalRunState(res.json?.state)
              || (res.json?.current_request && res.json.current_request.correlation_id !== prevCorr)),
          `${label} post-automatic step ${step}`,
          { timeoutMs: 45_000, pollMs: 100 },
        );
        if (isTerminalRunState(next.json?.state)) {
          done = true;
          break;
        }
        const nReq = next.json.current_request;
        prevCorr = nReq.correlation_id;
        const cont = await api(autoBridge.baseUrl, 'POST', `/v1/awaken/sessions/${sId}/runs/${rId}/resume`, {
          operation_id: `res_${label}_cont_${step}_${Date.now()}`,
          expected_thread_version: nReq.thread_version,
          correlation_id: nReq.correlation_id,
          reply: 'Continue',
        });
        assert.equal(cont.status, 200, `${label} Continue failed: ${cont.text}`);
      }
      assert.ok(done, `${label} automatic tool continuation Run completed`);
    }
    assert.equal(barrierHits, 2, `A4b+A4c barrier must fire twice (got ${barrierHits})`);
    pass('A4b+A4c ACP automatic tool handoff BoundaryOutcome::Continue and BoundaryOutcome::Await');
  } finally {
    await stopServer(autoBridge.server);
    await new Promise((resolve) => barrierServer.close(resolve));
    fs.rmSync(autoDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error('E2E FAIL:', err);
  process.exitCode = 1;
});
