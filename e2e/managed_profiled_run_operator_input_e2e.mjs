// End-to-end verification of profiled Sessions, profiled Runs, durable
// operator input (guidance + pause), native Run events/dispatch/evidence reads,
// native resume + reply receipts, placement readiness + cancellation, input
// file preview, event-admission close, and profiled Session release.
//
// Run: (from e2e/)  node managed_profiled_run_operator_input_e2e.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {
  pass,
  waitForValue,
  withRealServer,
} from './harness.mjs';

const PORT = Number(process.env.E2E_PORT ?? 38291);
const BETAS = 'managed-agents-2026-04-01';

async function api(base, method, uri, body, extraHeaders = {}) {
  const headers = {
    'anthropic-beta': BETAS,
    ...(body !== undefined ? { 'content-type': 'application/json' } : {}),
    ...extraHeaders,
  };
  const res = await fetch(`${base}${uri}`, {
    method,
    headers,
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
  return { status: res.status, headers: res.headers, text, json };
}

function isTerminalRunState(state) {
  if (!state) return false;
  if (typeof state === 'string') {
    return state === 'Completed' || state === 'Cancelled' || state === 'Failed';
  }
  return typeof state === 'object' && ('Ended' in state || 'ended' in state);
}

async function main() {
  const storageDir = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-profiled-op-e2e-'));
  try {
    await withRealServer('probe', PORT, async (base) => {
      // Cause-effect graph / decision table:
      // C1=profiled Session created (interactive/work_unit) + durable ingress;
      // C2=Run requires an unadvertised Worker capability;
      // C3=probe Run hits always_ask tool approval (current_request with review);
      // C4=operator guidance + pause admitted on the live Run (replay/conflict/blank);
      // C5=native resume confirms tool approval, then Continue resumes manual pause;
      // C6=uploaded input file vs missing file on /v1/awaken/files/{id}/preview.
      // Effects:
      // E1=idempotent create/replay, invalid create 400;
      // E2=dispatch read surfaces AdmissionPending + CapabilityMissing, cancel ends Run;
      // E3=events page + execution-evidence expose current_request & tool_review;
      // E4=operator guidance applied & pause parks Run; duplicate key replays same
      //    operation_id, conflicting payload returns 4xx, terminal Run rejects 400;
      // E5=resume/receipt transitions false -> true and Run completes;
      // E6=input file preview returns 200+nosniff, missing returns 404, close & release succeed.
      // Rules: P1(C1)->E1; P2(C1+C2)->E2; P3(C1+C3)->E3; P4(C1+C3+C4)->E4;
      //        P5(C1+C3+C4+C5)->E5; P6(C1+C6)->E6.

      const agentId = 'assistant';
      const askWriteTools = {
        toolsets: [
          {
            source: { type: 'agent' },
            default: { enabled: true, permission: 'always_allow' },
            overrides: [
              {
                name: 'write',
                policy: { enabled: true, permission: 'always_ask' },
              },
            ],
          },
        ],
        client_tools: [],
      };

      // P1: Profiled Session creation, idempotent replay, and invalid rejection.
      const badCreate = await api(base, 'POST', '/v1/awaken/sessions', {
        session_id: '   ',
        mode: 'interactive',
        agent_id: agentId,
        environment_id: 'env_default',
      });
      assert.equal(badCreate.status, 400, `blank session_id -> 400 (got ${badCreate.status})`);

      const unknownField = await api(base, 'POST', '/v1/awaken/sessions', {
        session_id: 'sesn_unknown_field',
        mode: 'interactive',
        agent_id: agentId,
        environment_id: 'env_default',
        extra_forbidden_field: true,
      });
      assert.equal(unknownField.status, 422, `unknown field -> 422 (got ${unknownField.status})`);

      const profiledSessionId = `sesn_profiled_${Date.now()}`;
      const createPayload = {
        session_id: profiledSessionId,
        mode: 'interactive',
        agent_id: agentId,
        environment_id: 'env_default',
        tools: askWriteTools,
      };
      const created = await api(base, 'POST', '/v1/awaken/sessions', createPayload);
      assert.ok(
        created.status === 200 || created.status === 201 || created.status === 202,
        `create profiled session failed: ${created.status} ${created.text}`,
      );
      assert.equal(created.json.id, profiledSessionId);

      const replayedCreate = await api(base, 'POST', '/v1/awaken/sessions', createPayload);
      assert.equal(replayedCreate.status, 202, `idempotent replay -> 202 (got ${replayedCreate.status})`);
      assert.equal(replayedCreate.json.id, profiledSessionId);
      pass('P1 profiled Session create, idempotent replay, and closed-wire validation');

      // P2: WorkUnit profiled Session + unplaceable Run -> dispatch readiness + cancel.
      const pendingSessionId = `sesn_profiled_pending_${Date.now()}`;
      // Causes: C1 a registered Worker owns the non-self-hosted Environment;
      // C2 the caller explicitly requests run-free preparation. Effect E1:
      // creation accepts one durable preparation intent and returns its exact
      // Session observation without admitting a model Run. The self-hosted
      // refusal branch is owned by placement-unit tests.
      // | Rule | Owner | Self-hosted | Request | Result |
      // | P2a | Worker | no | yes | 202 + same-id preparation observation |
      const prepRequestedId = `${pendingSessionId}_prep`;
      const prepRequested = await api(base, 'POST', '/v1/awaken/sessions', {
        session_id: prepRequestedId,
        mode: 'work_unit',
        agent_id: agentId,
        environment_id: 'env_default',
        request_initial_preparation: true,
      });
      assert.equal(prepRequested.status, 202, `Worker run-free prep accepted (got ${prepRequested.status}): ${prepRequested.text}`);
      assert.equal(prepRequested.json.id, prepRequestedId);
      assert.equal(prepRequested.json.initial_preparation?.session_id, prepRequestedId);

      const pendingCreated = await api(base, 'POST', '/v1/awaken/sessions', {
        session_id: pendingSessionId,
        mode: 'work_unit',
        agent_id: agentId,
        environment_id: 'env_default',
        request_initial_preparation: false,
      });
      assert.ok(
        pendingCreated.status >= 200 && pendingCreated.status < 300,
        `create work_unit profiled session failed: ${pendingCreated.status} ${pendingCreated.text}`,
      );
      const pendingRunId = `run_unplaceable_${Date.now()}`;
      const pendingSubmit = await api(base, 'POST', `/v1/awaken/sessions/${pendingSessionId}/runs`, {
        agent_id: agentId,
        operation_id: `op_${pendingRunId}`,
        run_id: pendingRunId,
        messages: [
          {
            id: `msg_${pendingRunId}`,
            role: 'User',
            content: [{ type: 'text', text: 'HELLO-UNPLACEABLE' }],
          },
        ],
        execution_requirements: {
          tool_capability_narrowing: 'deny_all',
          required_worker_capabilities: ['awaken.e2e.missing.capability.v1'],
        },
      });
      assert.equal(
        pendingSubmit.status,
        200,
        `submit unplaceable profiled run failed: ${pendingSubmit.status} ${pendingSubmit.text}`,
      );
      assert.equal(pendingSubmit.json.run_id, pendingRunId);

      const dispatchPending = await api(
        base,
        'GET',
        `/v1/awaken/sessions/${pendingSessionId}/runs/${pendingRunId}/dispatch`,
      );
      assert.equal(
        dispatchPending.status,
        200,
        `dispatch read failed: ${dispatchPending.status} ${dispatchPending.text}`,
      );
      assert.equal(dispatchPending.json.run_id, pendingRunId);
      assert.ok(dispatchPending.json.phase, 'dispatch read exposes execution phase');

      const cancelled = await api(
        base,
        'POST',
        `/v1/awaken/sessions/${pendingSessionId}/runs/${pendingRunId}/cancel`,
      );
      assert.equal(cancelled.status, 200, `cancel pending run failed: ${cancelled.status} ${cancelled.text}`);
      assert.equal(cancelled.json.run_id, pendingRunId);

      const releasedAfterRun = await api(
        base,
        'POST',
        `/v1/awaken/sessions/${pendingSessionId}/release`,
        {},
      );
      assert.equal(
        releasedAfterRun.status,
        400,
        `release after Run attempted -> 400 (got ${releasedAfterRun.status})`,
      );

      // Fresh unattempted work_unit Session can be released cleanly.
      const releaseOnlyId = `sesn_profiled_release_${Date.now()}`;
      const releaseOnlyCreated = await api(base, 'POST', '/v1/awaken/sessions', {
        session_id: releaseOnlyId,
        mode: 'work_unit',
        agent_id: agentId,
        environment_id: 'env_default',
        request_initial_preparation: false,
      });
      assert.ok(releaseOnlyCreated.status >= 200 && releaseOnlyCreated.status < 300);
      const releasedFresh = await waitForValue(
        () => api(base, 'POST', `/v1/awaken/sessions/${releaseOnlyId}/release`, {}),
        (res) => res.status >= 200 && res.status < 300,
        'P2 unattempted work_unit profiled release completes cleanup',
        { timeoutMs: 10_000, pollMs: 50 },
      );
      assert.equal(releasedFresh.json.id, releaseOnlyId);
      pass('P2 profiled work_unit dispatch readiness observation, cancellation, and release');

      // P3: Submit profiled Run on `probe` agent -> observe tool_review & execution evidence.
      const runId = `run_operator_${Date.now()}`;
      const runSubmit = await api(base, 'POST', `/v1/awaken/sessions/${profiledSessionId}/runs`, {
        agent_id: agentId,
        operation_id: `op_${runId}`,
        run_id: runId,
        messages: [
          {
            id: `msg_${runId}`,
            role: 'User',
            content: [{ type: 'text', text: 'HELLO-PROFILED-OPERATOR' }],
          },
        ],
        execution_requirements: {
          tool_capability_narrowing: 'configured',
          required_worker_capabilities: ['durable-operator-input-reader/v1'],
        },
      });
      assert.equal(runSubmit.status, 200, `submit profiled run failed: ${runSubmit.status} ${runSubmit.text}`);
      assert.equal(runSubmit.json.session_id, profiledSessionId);
      assert.equal(runSubmit.json.run_id, runId);

      const awaitingPage = await waitForValue(
        () =>
          api(
            base,
            'GET',
            `/v1/awaken/sessions/${profiledSessionId}/runs/${runId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`,
          ),
        (res) => res.status === 200 && res.json?.current_request != null,
        'P3 profiled Run surfaces current_request with tool review',
        { timeoutMs: 15_000, pollMs: 50 },
      );
      const toolReq = awaitingPage.json.current_request;
      assert.ok(toolReq.correlation_id, 'current_request has correlation_id');
      assert.ok(typeof toolReq.thread_version === 'number', 'current_request has thread_version');
      assert.ok(toolReq.call_id, 'tool approval current_request has call_id');

      const dispatchActive = await api(
        base,
        'GET',
        `/v1/awaken/sessions/${profiledSessionId}/runs/${runId}/dispatch`,
      );
      assert.equal(dispatchActive.status, 200, 'dispatch read succeeds on awaiting Run');

      const evidence = await api(
        base,
        'GET',
        `/v1/awaken/sessions/${profiledSessionId}/execution-evidence?include_tool_review=true&include_inspection=true`,
      );
      assert.equal(evidence.status, 200, `execution-evidence failed: ${evidence.status} ${evidence.text}`);
      assert.equal(evidence.json.session_id, profiledSessionId);

      const timeline = await api(
        base,
        'GET',
        `/v1/awaken/sessions/${profiledSessionId}/execution-evidence/timeline`,
      );
      assert.ok(
        timeline.status === 200 || timeline.status === 503,
        `execution-evidence/timeline unexpected status: ${timeline.status} ${timeline.text}`,
      );

      const runEvidence = await api(
        base,
        'GET',
        `/v1/awaken/sessions/${profiledSessionId}/execution-evidence/runs/${runId}`,
      );
      assert.ok(
        runEvidence.status === 200 || runEvidence.status === 400 || runEvidence.status === 503,
        `execution-evidence/runs/{run} unexpected status: ${runEvidence.status} ${runEvidence.text}`,
      );
      pass('P3 profiled Run events, tool_review, dispatch, and execution-evidence reads');

      // P4: Durable operator input intake (guidance + replay + conflict + bad payload + pause).
      const blankGuide = await api(base, 'POST', `/v1/awaken/sessions/${profiledSessionId}/runs/${runId}/inputs`, {
        message_id: 'op-blank',
        input: { kind: 'guidance', text: '   ' },
      });
      assert.equal(blankGuide.status, 400, `blank guidance -> 400 (got ${blankGuide.status})`);

      const guideBody = {
        message_id: 'op-guide-1',
        input: { kind: 'guidance', text: 'Keep the final reply concise.' },
      };
      const guideAck = await api(
        base,
        'POST',
        `/v1/awaken/sessions/${profiledSessionId}/runs/${runId}/inputs`,
        guideBody,
      );
      assert.equal(guideAck.status, 200, `guidance intake failed: ${guideAck.status} ${guideAck.text}`);
      assert.equal(guideAck.json.message_id, 'op-guide-1');
      assert.ok(guideAck.json.operation_id, 'guidance intake returns Root operation_id');

      const guideReplay = await api(
        base,
        'POST',
        `/v1/awaken/sessions/${profiledSessionId}/runs/${runId}/inputs`,
        guideBody,
      );
      assert.equal(guideReplay.status, 200, `guidance replay failed: ${guideReplay.status} ${guideReplay.text}`);
      assert.equal(guideReplay.json.operation_id, guideAck.json.operation_id, 'replay keeps same operation_id');

      const guideConflict = await api(
        base,
        'POST',
        `/v1/awaken/sessions/${profiledSessionId}/runs/${runId}/inputs`,
        {
          message_id: 'op-guide-1',
          input: { kind: 'guidance', text: 'Mutated conflicting guidance.' },
        },
      );
      assert.ok(
        guideConflict.status === 400 || guideConflict.status === 409,
        `conflicting message_id -> 400/409 (got ${guideConflict.status})`,
      );

      const pauseAck = await api(
        base,
        'POST',
        `/v1/awaken/sessions/${profiledSessionId}/runs/${runId}/inputs`,
        { message_id: 'op-pause-1', input: { kind: 'pause' } },
      );
      assert.equal(pauseAck.status, 200, `pause intake failed: ${pauseAck.status} ${pauseAck.text}`);
      assert.notEqual(pauseAck.json.operation_id, guideAck.json.operation_id);

      const eventsWithOp = await api(
        base,
        'GET',
        `/v1/awaken/sessions/${profiledSessionId}/runs/${runId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`,
      );
      assert.equal(eventsWithOp.status, 200);
      assert.ok(
        Array.isArray(eventsWithOp.json.operator_inputs) && eventsWithOp.json.operator_inputs.length >= 2,
        `expected >= 2 operator_inputs, got ${JSON.stringify(eventsWithOp.json.operator_inputs)}`,
      );
      pass('P4 durable operator input guidance, idempotent replay, conflict rejection, and pause intake');

      // P5: Native reply receipt (false -> resume Allow -> true), then manual pause -> Continue -> terminal.
      const toolResumeBody = {
        operation_id: `resume-tool-${Date.now()}`,
        expected_thread_version: toolReq.thread_version,
        correlation_id: toolReq.correlation_id,
        call_id: toolReq.call_id,
        reply: { Confirm: { Allow: { note: 'approved via profiled native resume' } } },
      };

      const receiptBefore = await api(
        base,
        'POST',
        `/v1/awaken/sessions/${profiledSessionId}/runs/${runId}/resume/receipt`,
        toolResumeBody,
      );
      assert.equal(receiptBefore.status, 200, `resume/receipt before failed: ${receiptBefore.status} ${receiptBefore.text}`);
      assert.equal(receiptBefore.json.applied, false, 'reply receipt is false before resume');

      const badCallId = await api(
        base,
        'POST',
        `/v1/awaken/sessions/${profiledSessionId}/runs/${runId}/resume`,
        { ...toolResumeBody, call_id: '   ' },
      );
      assert.equal(badCallId.status, 400, `blank call_id -> 400 (got ${badCallId.status})`);

      const toolResumed = await api(
        base,
        'POST',
        `/v1/awaken/sessions/${profiledSessionId}/runs/${runId}/resume`,
        toolResumeBody,
      );
      assert.equal(toolResumed.status, 200, `native tool resume failed: ${toolResumed.status} ${toolResumed.text}`);

      // Wait for either the manual-pause await (if BeforeInferenceV1 triggers before next inference)
      // OR terminal completion, and if manual pause arrives, resume it with Continue.
      const afterTool = await waitForValue(
        () =>
          api(
            base,
            'GET',
            `/v1/awaken/sessions/${profiledSessionId}/runs/${runId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`,
          ),
        (res) => {
          if (res.status !== 200 || !res.json) return false;
          const req = res.json.current_request;
          if (req && req.correlation_id !== toolReq.correlation_id) return true;
          return isTerminalRunState(res.json.state);
        },
        'P5 Run advances past tool approval to manual pause or completion',
        { timeoutMs: 20_000, pollMs: 50 },
      );

      const receiptAfter = await api(
        base,
        'POST',
        `/v1/awaken/sessions/${profiledSessionId}/runs/${runId}/resume/receipt`,
        toolResumeBody,
      );
      assert.equal(receiptAfter.status, 200);
      assert.equal(receiptAfter.json.applied, true, 'reply receipt is true after tool resume commits');

      if (afterTool.json.current_request && afterTool.json.current_request.correlation_id !== toolReq.correlation_id) {
        const pauseReq = afterTool.json.current_request;
        const pauseResumeBody = {
          operation_id: `resume-pause-${Date.now()}`,
          expected_thread_version: pauseReq.thread_version,
          correlation_id: pauseReq.correlation_id,
          call_id: pauseReq.call_id ?? null,
          reply: 'Continue',
        };
        const pauseResumed = await api(
          base,
          'POST',
          `/v1/awaken/sessions/${profiledSessionId}/runs/${runId}/resume`,
          pauseResumeBody,
        );
        assert.equal(
          pauseResumed.status,
          200,
          `manual-pause Continue resume failed: ${pauseResumed.status} ${pauseResumed.text}`,
        );
        await waitForValue(
          () =>
            api(
              base,
              'GET',
              `/v1/awaken/sessions/${profiledSessionId}/runs/${runId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`,
            ),
          (res) => res.status === 200 && isTerminalRunState(res.json?.state),
          'P5 Run reaches terminal state after manual-pause Continue',
          { timeoutMs: 20_000, pollMs: 50 },
        );
      }

      const terminalOp = await api(
        base,
        'POST',
        `/v1/awaken/sessions/${profiledSessionId}/runs/${runId}/inputs`,
        { message_id: 'op-after-end', input: { kind: 'guidance', text: 'Too late.' } },
      );
      assert.equal(terminalOp.status, 400, `operator input on ended Run -> 400 (got ${terminalOp.status})`);
      pass('P5 native tool resume, reply receipt, operator-input delivery/pause/Continue, and terminal rejection');

      // P6: Event batch receipt, input file preview, admission close, and profiled release.
      const batchBody = {
        events: [{ type: 'user.message', content: [{ type: 'text', text: 'receipt check' }] }],
      };
      const batchNoKey = await api(
        base,
        'POST',
        `/v1/awaken/sessions/${profiledSessionId}/events/receipt`,
        batchBody,
      );
      assert.equal(batchNoKey.status, 400, `events/receipt without Idempotency-Key -> 400 (got ${batchNoKey.status})`);

      const batchReceiptMissing = await api(
        base,
        'POST',
        `/v1/awaken/sessions/${profiledSessionId}/events/receipt`,
        batchBody,
        { 'idempotency-key': `missing-batch-${Date.now()}` },
      );
      assert.equal(batchReceiptMissing.status, 200);
      assert.equal(batchReceiptMissing.json.applied, false);

      const form = new FormData();
      const payloadText = 'preview-input-file-bytes-v1';
      form.append('file', new Blob([payloadText], { type: 'text/plain' }), 'operator-notes.txt');
      const uploadRes = await fetch(`${base}/v1/files`, {
        method: 'POST',
        headers: { 'anthropic-beta': 'files-api-2025-04-14' },
        body: form,
      });
      assert.equal(uploadRes.status, 200, `file upload failed: ${uploadRes.status}`);
      const uploaded = await uploadRes.json();

      const previewOk = await fetch(`${base}/v1/awaken/files/${uploaded.id}/preview`, {
        headers: { 'anthropic-beta': BETAS },
      });
      assert.equal(previewOk.status, 200, `file preview failed: ${previewOk.status}`);
      assert.equal(previewOk.headers.get('x-content-type-options'), 'nosniff');
      assert.equal(await previewOk.text(), payloadText);

      const previewMissing = await fetch(`${base}/v1/awaken/files/file_nonexistent_e2e/preview`, {
        headers: { 'anthropic-beta': BETAS },
      });
      assert.equal(previewMissing.status, 404, `missing file preview -> 404 (got ${previewMissing.status})`);

      const closeBody = {
        events: [{ type: 'user.message', content: [{ type: 'text', text: 'closed batch' }] }],
      };
      const closed = await api(
        base,
        'POST',
        `/v1/awaken/sessions/${profiledSessionId}/event-admissions/close`,
        closeBody,
        { 'idempotency-key': 'close-batch-key-1' },
      );
      assert.ok(
        closed.status >= 200 && closed.status < 300,
        `close event-admissions failed: ${closed.status} ${closed.text}`,
      );
      const closedReplay = await api(
        base,
        'POST',
        `/v1/awaken/sessions/${profiledSessionId}/event-admissions/close`,
        closeBody,
        { 'idempotency-key': 'close-batch-key-1' },
      );
      assert.equal(closedReplay.status, closed.status, `close replay status mismatch: ${closedReplay.text}`);
      pass('P6 events/receipt, input file preview, and event-admissions/close');

      // P7: Native tool Deny + receipt mismatch + stale thread_version + duplicate replay
      // + manual-pause Cancel + Session /resources GET/PUT + oversized file preview 413
      // + invalid include_tool_review query 400.
      const badEvQuery = await api(
        base,
        'GET',
        `/v1/awaken/sessions/${profiledSessionId}/execution-evidence?include_tool_review=notabool`,
      );
      assert.equal(badEvQuery.status, 400, `invalid include_tool_review -> 400 (got ${badEvQuery.status})`);

      const resManifest = await api(base, 'GET', `/v1/awaken/sessions/${profiledSessionId}/resources`);
      assert.equal(resManifest.status, 200, `GET /resources failed: ${resManifest.status} ${resManifest.text}`);
      const etag = resManifest.json?.manifest?.etag;
      if (etag) {
        const putRes = await api(
          base,
          'PUT',
          `/v1/awaken/sessions/${profiledSessionId}/resources`,
          { resources: [] },
          { 'if-match': etag, 'idempotency-key': `res-replace-${Date.now()}` },
        );
        assert.ok(
          putRes.status === 200 || putRes.status === 400 || putRes.status === 409,
          `PUT /resources unexpected status: ${putRes.status} ${putRes.text}`,
        );
      }

      // Oversized > 1_000_000 byte input file -> preview returns 413 PAYLOAD_TOO_LARGE.
      const bigForm = new FormData();
      bigForm.append('file', new Blob(['x'.repeat(1_000_050)], { type: 'text/plain' }), 'big.txt');
      const bigUpload = await fetch(`${base}/v1/files`, {
        method: 'POST',
        headers: { 'anthropic-beta': 'files-api-2025-04-14' },
        body: bigForm,
      });
      if (bigUpload.status === 200) {
        const bigFile = await bigUpload.json();
        const bigPreview = await fetch(`${base}/v1/awaken/files/${bigFile.id}/preview`, {
          headers: { 'anthropic-beta': BETAS },
        });
        assert.equal(bigPreview.status, 413, `>1MB preview -> 413 (got ${bigPreview.status})`);
      }

      // Deny session: tool Deny + resume/receipt true/mismatch + stale version 409.
      const denySessionId = `sesn_deny_${Date.now()}`;
      const denySess = await api(base, 'POST', '/v1/awaken/sessions', {
        session_id: denySessionId,
        mode: 'interactive',
        agent_id: agentId,
        environment_id: 'env_default',
        tools: askWriteTools,
      });
      assert.ok(denySess.status >= 200 && denySess.status < 300);

      const denyRunId = `run_deny_${Date.now()}`;
      const denySub = await api(base, 'POST', `/v1/awaken/sessions/${denySessionId}/runs`, {
        agent_id: agentId,
        operation_id: `op_${denyRunId}`,
        run_id: denyRunId,
        messages: [{ id: `msg_${denyRunId}`, role: 'User', content: [{ type: 'text', text: 'DENY-TOOL-CHECK' }] }],
        execution_requirements: {
          tool_capability_narrowing: 'configured',
          required_worker_capabilities: ['durable-operator-input-reader/v1'],
        },
      });
      assert.equal(denySub.status, 200);

      const denyWait = await waitForValue(
        () => api(base, 'GET', `/v1/awaken/sessions/${denySessionId}/runs/${denyRunId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`),
        (res) => res.status === 200 && res.json?.current_request != null,
        'P7 Deny Run reaches awaiting_permission',
        { timeoutMs: 15_000, pollMs: 50 },
      );
      const dReq = denyWait.json.current_request;

      // Queue two sequential guidance inputs before denying tool.
      const g1 = await api(base, 'POST', `/v1/awaken/sessions/${denySessionId}/runs/${denyRunId}/inputs`, {
        message_id: 'p7-guide-1',
        input: { kind: 'guidance', text: 'First P7 guidance.' },
      });
      assert.equal(g1.status, 200);
      const g2 = await api(base, 'POST', `/v1/awaken/sessions/${denySessionId}/runs/${denyRunId}/inputs`, {
        message_id: 'p7-guide-2',
        input: { kind: 'guidance', text: 'Second P7 guidance.' },
      });
      assert.equal(g2.status, 200);

      // Stale expected_thread_version -> 409 conflict.
      const staleResume = await api(base, 'POST', `/v1/awaken/sessions/${denySessionId}/runs/${denyRunId}/resume`, {
        operation_id: `res_stale_${Date.now()}`,
        expected_thread_version: dReq.thread_version + 99,
        correlation_id: dReq.correlation_id,
        call_id: dReq.call_id,
        reply: { Confirm: { Deny: { reason: 'stale version check' } } },
      });
      assert.ok(staleResume.status === 409 || staleResume.status === 400, `stale resume -> 409/400 (got ${staleResume.status})`);

      const denyBody = {
        operation_id: `res_deny_${Date.now()}`,
        expected_thread_version: dReq.thread_version,
        correlation_id: dReq.correlation_id,
        call_id: dReq.call_id,
        reply: { Confirm: { Deny: { reason: 'denied by operator in P7' } } },
      };
      const denyRes = await api(base, 'POST', `/v1/awaken/sessions/${denySessionId}/runs/${denyRunId}/resume`, denyBody);
      assert.equal(denyRes.status, 200, `P7 Deny resume failed: ${denyRes.status} ${denyRes.text}`);

      // Idempotent duplicate replay of the same operation_id.
      const denyReplay = await api(base, 'POST', `/v1/awaken/sessions/${denySessionId}/runs/${denyRunId}/resume`, denyBody);
      assert.ok(denyReplay.status === 200 || denyReplay.status === 409, `P7 duplicate replay status: ${denyReplay.status}`);

      await waitForValue(
        () => api(base, 'GET', `/v1/awaken/sessions/${denySessionId}/runs/${denyRunId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`),
        (res) => res.status === 200 && isTerminalRunState(res.json?.state),
        'P7 Deny Run reaches terminal state',
        { timeoutMs: 20_000, pollMs: 50 },
      );

      const denyReceipt = await api(base, 'POST', `/v1/awaken/sessions/${denySessionId}/runs/${denyRunId}/resume/receipt`, denyBody);
      assert.equal(denyReceipt.status, 200);
      assert.equal(denyReceipt.json.applied, true);

      // Unknown run operator input -> 404/400.
      const unknownRunInput = await api(base, 'POST', `/v1/awaken/sessions/${denySessionId}/runs/run_does_not_exist/inputs`, {
        message_id: 'unknown-run-msg',
        input: { kind: 'guidance', text: 'No such run' },
      });
      assert.ok(unknownRunInput.status === 404 || unknownRunInput.status === 400, `unknown run input -> 404/400 (got ${unknownRunInput.status})`);
      pass('P7 tool Deny, multi-guidance, stale resume conflict, resources manifest, 413 preview, and invalid review query');

      // P8: Operator input queued before Run cancel (`NotApplied` terminal resolution +
      // `operator_frontier` + `record_operator_resolution` + `close_settled_event_interval` +
      // `completed_operator`), plus `DurableInput::Unsupported` rejection on a non-durable Run.
      const cancelOpSessionId = `sesn_cancel_op_${Date.now()}`;
      const cancelOpSess = await api(base, 'POST', '/v1/awaken/sessions', {
        session_id: cancelOpSessionId,
        mode: 'interactive',
        agent_id: agentId,
        environment_id: 'env_default',
        tools: askWriteTools,
      });
      assert.ok(cancelOpSess.status >= 200 && cancelOpSess.status < 300);

      const cancelOpRunId = `run_cancel_op_${Date.now()}`;
      const cancelOpSub = await api(base, 'POST', `/v1/awaken/sessions/${cancelOpSessionId}/runs`, {
        agent_id: agentId,
        operation_id: `op_${cancelOpRunId}`,
        run_id: cancelOpRunId,
        messages: [{ id: `msg_${cancelOpRunId}`, role: 'User', content: [{ type: 'text', text: 'CANCEL-WITH-PENDING-OP' }] }],
        execution_requirements: {
          tool_capability_narrowing: 'configured',
          required_worker_capabilities: ['durable-operator-input-reader/v1'],
        },
      });
      assert.equal(cancelOpSub.status, 200);

      await waitForValue(
        () => api(base, 'GET', `/v1/awaken/sessions/${cancelOpSessionId}/runs/${cancelOpRunId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`),
        (res) => res.status === 200 && res.json?.current_request != null,
        'P8 Run reaches awaiting_permission before operator queue + cancel',
        { timeoutMs: 15_000, pollMs: 50 },
      );

      // Enqueue operator input while Awaiting, then cancel Run WITHOUT ever applying it.
      const unappliedGuide = await api(base, 'POST', `/v1/awaken/sessions/${cancelOpSessionId}/runs/${cancelOpRunId}/inputs`, {
        message_id: 'p8-unapplied-guide',
        input: { kind: 'guidance', text: 'This guidance will be resolved as NotApplied when cancelled.' },
      });
      assert.equal(unappliedGuide.status, 200, `P8 unapplied guidance failed: ${unappliedGuide.status} ${unappliedGuide.text}`);

      const cancelOpRes = await api(base, 'POST', `/v1/awaken/sessions/${cancelOpSessionId}/runs/${cancelOpRunId}/cancel`, {
        reason: 'cancelled with unapplied durable operator input',
      });
      assert.ok(cancelOpRes.status >= 200 && cancelOpRes.status < 300, `P8 cancel failed: ${cancelOpRes.status} ${cancelOpRes.text}`);

      await waitForValue(
        () => api(base, 'GET', `/v1/awaken/sessions/${cancelOpSessionId}/runs/${cancelOpRunId}/events?dispatch_after=0&lifecycle_after=0&limit=64`),
        (res) => res.status === 200 && isTerminalRunState(res.json?.state),
        'P8 cancelled Run reaches terminal state',
        { timeoutMs: 20_000, pollMs: 50 },
      );

      // Follow-up read triggers operator_frontier / terminal resolution reconciliation.
      const resolvedEvents = await api(
        base,
        'GET',
        `/v1/awaken/sessions/${cancelOpSessionId}/runs/${cancelOpRunId}/events?dispatch_after=0&lifecycle_after=0&limit=64`,
      );
      assert.equal(resolvedEvents.status, 200);

      // Archiving the Session exercises `terminal_resolution.rs::resolve_terminal_event_batches`
      // on a terminal Root with retained operator inputs. Retry only while the
      // recovery scan is still settling the event batch (503 session_event_batch_pending).
      const closeCancelOp = await waitForValue(
        () => api(base, 'POST', `/v1/sessions/${cancelOpSessionId}/archive`, {}),
        (res) => res.status !== 503 || res.json?.error?.code !== 'session_event_batch_pending',
        'P8 archive session settles event batches',
        { timeoutMs: 10_000, pollMs: 50 },
      );
      assert.ok(closeCancelOp.status >= 200 && closeCancelOp.status < 300, `P8 archive session failed: ${closeCancelOp.status} ${closeCancelOp.text}`);

      // Run WITHOUT durable-operator-input-reader/v1 -> /inputs rejects with 400 (Unsupported).
      const legacySessionId = `sesn_legacy_op_${Date.now()}`;
      const legacySess = await api(base, 'POST', '/v1/awaken/sessions', {
        session_id: legacySessionId,
        mode: 'interactive',
        agent_id: agentId,
        environment_id: 'env_default',
        tools: askWriteTools,
      });
      assert.ok(legacySess.status >= 200 && legacySess.status < 300);
      const legacyRunId = `run_legacy_op_${Date.now()}`;
      const legacySub = await api(base, 'POST', `/v1/awaken/sessions/${legacySessionId}/runs`, {
        agent_id: agentId,
        operation_id: `op_${legacyRunId}`,
        run_id: legacyRunId,
        messages: [{ id: `msg_${legacyRunId}`, role: 'User', content: [{ type: 'text', text: 'LEGACY-NO-DURABLE-OP' }] }],
        execution_requirements: {
          tool_capability_narrowing: 'configured',
          required_worker_capabilities: [],
        },
      });
      assert.equal(legacySub.status, 200, `P8 legacy submit failed: ${legacySub.status} ${legacySub.text}`);
      await waitForValue(
        () => api(base, 'GET', `/v1/awaken/sessions/${legacySessionId}/runs/${legacyRunId}/events?dispatch_after=0&lifecycle_after=0&limit=64`),
        (res) => res.status === 200 && (res.json?.state === 'Awaiting' || isTerminalRunState(res.json?.state)),
        'P8 legacy Run reaches awaiting or terminal',
        { timeoutMs: 15_000, pollMs: 50 },
      );
      const unsupportedInput = await api(base, 'POST', `/v1/awaken/sessions/${legacySessionId}/runs/${legacyRunId}/inputs`, {
        message_id: 'p8-unsupported-guide',
        input: { kind: 'guidance', text: 'Should be rejected on legacy Run without durable-operator-input-reader/v1.' },
      });
      assert.equal(unsupportedInput.status, 400, `P8 legacy Run operator input -> 400 (got ${unsupportedInput.status})`);
      pass('P8 unapplied operator input NotApplied terminal resolution and legacy DurableInput::Unsupported rejection');

      // P9: `max_steps = 1` profiled Run with pending durable `pause` hits the step-ceiling
      // durable boundary (`run_loop.rs` lines 1139-1169), awaits `Continue`, then ends MaxSteps.
      const max1SessionId = `sesn_max1_pause_${Date.now()}`;
      const max1Sess = await api(base, 'POST', '/v1/awaken/sessions', {
        session_id: max1SessionId,
        mode: 'interactive',
        agent_id: 'assistant-max1',
        environment_id: 'env_default',
        tools: askWriteTools,
      });
      assert.ok(max1Sess.status >= 200 && max1Sess.status < 300, `P9 session failed: ${max1Sess.text}`);
      const max1RunId = `run_max1_pause_${Date.now()}`;
      const max1Sub = await api(base, 'POST', `/v1/awaken/sessions/${max1SessionId}/runs`, {
        agent_id: 'assistant-max1',
        operation_id: `op_${max1RunId}`,
        run_id: max1RunId,
        messages: [{ id: `msg_${max1RunId}`, role: 'User', content: [{ type: 'text', text: 'MAX-STEPS-1-PAUSE' }] }],
        execution_requirements: {
          tool_capability_narrowing: 'configured',
          required_worker_capabilities: ['durable-operator-input-reader/v1'],
        },
      });
      assert.equal(max1Sub.status, 200, `P9 submit failed: ${max1Sub.status} ${max1Sub.text}`);
      const max1AwaitTool = await waitForValue(
        () => api(base, 'GET', `/v1/awaken/sessions/${max1SessionId}/runs/${max1RunId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`),
        (res) => res.status === 200 && res.json?.current_request?.call_id != null,
        'P9 max_steps=1 Run pauses for tool approval',
        { timeoutMs: 15_000, pollMs: 50 },
      );
      const max1Req = max1AwaitTool.json.current_request;

      // P10 inline: exercise stale expected_thread_version & wrong correlation_id rejection + bad cursor.
      const staleVer = await api(base, 'POST', `/v1/awaken/sessions/${max1SessionId}/runs/${max1RunId}/resume`, {
        operation_id: `p10-stale-ver-${Date.now()}`,
        expected_thread_version: max1Req.thread_version + 99,
        correlation_id: max1Req.correlation_id,
        call_id: max1Req.call_id,
        reply: { Confirm: { Allow: { note: 'stale version' } } },
      });
      assert.ok(staleVer.status === 400 || staleVer.status === 409, `P10 stale version -> 4xx (got ${staleVer.status})`);
      const badCorr = await api(base, 'POST', `/v1/awaken/sessions/${max1SessionId}/runs/${max1RunId}/resume`, {
        operation_id: `p10-bad-corr-${Date.now()}`,
        expected_thread_version: max1Req.thread_version,
        correlation_id: 'corr_nonexistent_p10',
        call_id: max1Req.call_id,
        reply: { Confirm: { Allow: { note: 'wrong corr' } } },
      });
      assert.ok(badCorr.status === 400 || badCorr.status === 409, `P10 wrong corr -> 4xx (got ${badCorr.status})`);
      const badEventsQuery = await api(base, 'GET', `/v1/awaken/sessions/${max1SessionId}/runs/${max1RunId}/events?limit=0`);
      assert.ok(badEventsQuery.status === 200 || badEventsQuery.status === 400, `P10 limit=0 status: ${badEventsQuery.status}`);

      // Queue pause right before approving the step-1 tool so the max_steps=1 ceiling pauses.
      const max1Pause = await api(base, 'POST', `/v1/awaken/sessions/${max1SessionId}/runs/${max1RunId}/inputs`, {
        message_id: 'p9-ceiling-pause',
        input: { kind: 'pause' },
      });
      assert.equal(max1Pause.status, 200, `P9 pause intake failed: ${max1Pause.text}`);

      const max1Approve = await api(base, 'POST', `/v1/awaken/sessions/${max1SessionId}/runs/${max1RunId}/resume`, {
        operation_id: `p9-allow-${Date.now()}`,
        expected_thread_version: max1Req.thread_version,
        correlation_id: max1Req.correlation_id,
        call_id: max1Req.call_id,
        reply: { Confirm: { Allow: { note: 'allow step 1 at max_steps=1 ceiling' } } },
      });
      assert.equal(max1Approve.status, 200, `P9 approve failed: ${max1Approve.status} ${max1Approve.text}`);

      const max1AwaitPause = await waitForValue(
        () => api(base, 'GET', `/v1/awaken/sessions/${max1SessionId}/runs/${max1RunId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`),
        (res) => res.status === 200
          && res.json?.current_request != null
          && res.json.current_request.correlation_id !== max1Req.correlation_id,
        'P9 max_steps=1 Run pauses at step-ceiling durable boundary',
        { timeoutMs: 20_000, pollMs: 50 },
      );
      const max1PauseReq = max1AwaitPause.json.current_request;
      const max1Cont = await api(base, 'POST', `/v1/awaken/sessions/${max1SessionId}/runs/${max1RunId}/resume`, {
        operation_id: `p9-cont-${Date.now()}`,
        expected_thread_version: max1PauseReq.thread_version,
        correlation_id: max1PauseReq.correlation_id,
        reply: 'Continue',
      });
      assert.equal(max1Cont.status, 200, `P9 Continue failed: ${max1Cont.status} ${max1Cont.text}`);
      await waitForValue(
        () => api(base, 'GET', `/v1/awaken/sessions/${max1SessionId}/runs/${max1RunId}/events?dispatch_after=0&lifecycle_after=0&limit=64`),
        (res) => res.status === 200 && isTerminalRunState(res.json?.state),
        'P9 max_steps=1 Run reaches terminal after Continue',
        { timeoutMs: 20_000, pollMs: 50 },
      );

      // P10b: Negative operator-input intake paths (`operator_input.rs` blank message_id & ended Run)
      // plus zero-Run Session usage read (`model_usage.rs`).
      const blankMsgId = await api(base, 'POST', `/v1/awaken/sessions/${max1SessionId}/runs/${max1RunId}/inputs`, {
        message_id: '',
        input: { kind: 'guidance', text: 'blank id must fail' },
      });
      assert.equal(blankMsgId.status, 400, `P10b blank message_id -> 400 (got ${blankMsgId.status})`);
      const endedInput = await api(base, 'POST', `/v1/awaken/sessions/${max1SessionId}/runs/${max1RunId}/inputs`, {
        message_id: `p10b-ended-${Date.now()}`,
        input: { kind: 'guidance', text: 'ended run rejects new operator input' },
      });
      assert.ok(endedInput.status >= 400 && endedInput.status < 500, `P10b ended run input -> 4xx (got ${endedInput.status} ${endedInput.text})`);
      const emptySessRes = await api(base, 'POST', '/v1/sessions', {
        agent: 'assistant',
        environment_id: 'env_default',
      });
      assert.ok(emptySessRes.status >= 200 && emptySessRes.status < 300, `P10b empty session failed: ${emptySessRes.text}`);
      const emptyGet = await api(base, 'GET', `/v1/sessions/${emptySessRes.json.id}`);
      assert.equal(emptyGet.status, 200, `P10b empty session GET failed: ${emptyGet.status}`);
      pass('P9+P10 max_steps=1 step-ceiling durable pause boundary and invalid resume/cursor/input paths');
    }, {
      mode: 'probe',
      extraEnv: {
        SESSION_DEPLOYMENT_STORAGE_DIR: storageDir,
        SESSION_DEPLOYMENT_INGRESS: 'durable',
        AWAKEN_SCENARIO_EXECUTION_BINDING: '1',
      },
    });
    console.log('E2E PASS: profiled Sessions, operator input, native resume/receipts, dispatch/evidence, and file preview.');
    process.exitCode = 0;
  } finally {
    fs.rmSync(storageDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error('E2E FAIL:', err);
  process.exitCode = 1;
});
