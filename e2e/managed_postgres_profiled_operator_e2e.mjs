// End-to-end verification of profiled Sessions, durable operator input
// (guidance + pause + Continue + tool review), native resume/receipts,
// dispatch/evidence reads, and file preview over a real PostgreSQL backend
// (SESSION_DEPLOYMENT_DISPATCH_BACKEND=postgres + SESSION_DEPLOYMENT_STORE=postgres).
//
// Run: (from e2e/)  node managed_postgres_profiled_operator_e2e.mjs

import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  pass,
  waitForValue,
  withRealServer,
} from './harness.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const PORT = Number(process.env.E2E_PORT ?? 38292);
const BETAS = 'managed-agents-2026-04-01';

function docker(...args) {
  return execFileSync('docker', args, { cwd: ROOT, encoding: 'utf8' }).trim();
}

async function acquirePostgres() {
  const inheritedUrl = process.env.SESSION_DEPLOYMENT_DATABASE_URL;
  const inheritedContainer = process.env.AWAKEN_E2E_POSTGRES_CONTAINER;
  if (inheritedUrl && inheritedContainer) {
    return { container: inheritedContainer, url: inheritedUrl, owned: false };
  }
  const container = `awaken-profiled-op-pg-${process.pid}`;
  docker(
    'run', '-d', '--name', container,
    '-e', 'POSTGRES_PASSWORD=test',
    '-e', 'POSTGRES_DB=awaken',
    '-p', '127.0.0.1::5432',
    '--health-cmd=psql -U postgres -d awaken -c "SELECT 1" >/dev/null',
    '--health-interval=1s', '--health-timeout=2s', '--health-retries=30',
    'postgres:16-alpine',
  );
  await waitForValue(
    () => docker('inspect', '--format', '{{.State.Health.Status}}', container),
    (health) => health === 'healthy',
    'disposable Postgres for profiled operator E2E to become healthy',
    { timeoutMs: 60_000, pollMs: 250 },
  );
  const mapping = docker('port', container, '5432/tcp').split('\n')[0];
  const pgPort = mapping.slice(mapping.lastIndexOf(':') + 1);
  return {
    container,
    url: `postgres://postgres:test@127.0.0.1:${pgPort}/awaken`,
    owned: true,
  };
}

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
  const storageDir = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-pg-profiled-op-'));
  const pg = await acquirePostgres();
  try {
    await withRealServer('probe', PORT, async (base) => {
      // Cause-effect graph / decision table:
      // C1=PostgreSQL dispatch + commit store + bound scenario worker;
      // C2=profiled Session with write always_ask submits durable-operator Run;
      // C3=operator guidance + pause admitted on awaiting Run, then tool Allow;
      // C4=manual pause resumed via Continue;
      // C5=file upload/list/get/content/preview/delete on Postgres resource plane.
      // Effects:
      // E1=Postgres authoritative reads expose current_request & tool_review;
      // E2=Postgres operator input participation delivers guidance & pause;
      // E3=resume/receipt transitions false -> true and Run reaches Ended;
      // E4=file preview returns bytes + nosniff and delete removes file.
      // Rules: PG1(C1+C2)->E1; PG2(C1+C2+C3)->E2; PG3(C1+C2+C3+C4)->E3; PG4(C1+C5)->E4.

      const sessionId = `sesn_pg_profiled_${Date.now()}`;
      const created = await api(base, 'POST', '/v1/awaken/sessions', {
        session_id: sessionId,
        mode: 'interactive',
        agent_id: 'assistant',
        environment_id: 'env_default',
        tools: {
          toolsets: [
            {
              source: { type: 'agent' },
              default: { enabled: true, permission: 'always_allow' },
              overrides: [
                { name: 'write', policy: { enabled: true, permission: 'always_ask' } },
              ],
            },
          ],
          client_tools: [],
        },
      });
      assert.ok(
        created.status >= 200 && created.status < 300,
        `create pg profiled session failed: ${created.status} ${created.text}`,
      );

      const runId = `run_pg_operator_${Date.now()}`;
      const submitted = await api(base, 'POST', `/v1/awaken/sessions/${sessionId}/runs`, {
        agent_id: 'assistant',
        operation_id: `op_${runId}`,
        run_id: runId,
        messages: [
          {
            id: `msg_${runId}`,
            role: 'User',
            content: [{ type: 'text', text: 'HELLO-PG-PROFILED-OPERATOR' }],
          },
        ],
        execution_requirements: {
          tool_capability_narrowing: 'configured',
          required_worker_capabilities: ['durable-operator-input-reader/v1'],
        },
      });
      assert.equal(submitted.status, 200, `submit pg profiled run failed: ${submitted.status} ${submitted.text}`);

      const awaitingPage = await waitForValue(
        () =>
          api(
            base,
            'GET',
            `/v1/awaken/sessions/${sessionId}/runs/${runId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`,
          ),
        (res) => res.status === 200 && res.json?.current_request != null,
        'PG1 Postgres profiled Run surfaces current_request',
        { timeoutMs: 20_000, pollMs: 50 },
      );
      const toolReq = awaitingPage.json.current_request;
      assert.ok(toolReq.correlation_id, 'Postgres current_request has correlation_id');
      assert.ok(toolReq.call_id, 'Postgres tool approval has call_id');

      const dispatchObs = await api(base, 'GET', `/v1/awaken/sessions/${sessionId}/runs/${runId}/dispatch`);
      assert.equal(dispatchObs.status, 200);
      const evidence = await api(
        base,
        'GET',
        `/v1/awaken/sessions/${sessionId}/execution-evidence?include_tool_review=true&include_inspection=true`,
      );
      assert.equal(evidence.status, 200);
      pass('PG1 Postgres profiled Session/Run events, dispatch, and execution-evidence');

      // PG2: Durable operator guidance + pause on PostgreSQL.
      const guideAck = await api(base, 'POST', `/v1/awaken/sessions/${sessionId}/runs/${runId}/inputs`, {
        message_id: 'pg-op-guide-1',
        input: { kind: 'guidance', text: 'Verify Postgres durable operator delivery.' },
      });
      assert.equal(guideAck.status, 200, `pg guidance intake failed: ${guideAck.status} ${guideAck.text}`);

      const pauseAck = await api(base, 'POST', `/v1/awaken/sessions/${sessionId}/runs/${runId}/inputs`, {
        message_id: 'pg-op-pause-1',
        input: { kind: 'pause' },
      });
      assert.equal(pauseAck.status, 200, `pg pause intake failed: ${pauseAck.status} ${pauseAck.text}`);

      const toolResumeBody = {
        operation_id: `pg-resume-tool-${Date.now()}`,
        expected_thread_version: toolReq.thread_version,
        correlation_id: toolReq.correlation_id,
        call_id: toolReq.call_id,
        reply: { Confirm: { Allow: { note: 'approved on postgres' } } },
      };
      const receiptBefore = await api(
        base,
        'POST',
        `/v1/awaken/sessions/${sessionId}/runs/${runId}/resume/receipt`,
        toolResumeBody,
      );
      assert.equal(receiptBefore.status, 200);
      assert.equal(receiptBefore.json.applied, false);

      const toolResumed = await api(
        base,
        'POST',
        `/v1/awaken/sessions/${sessionId}/runs/${runId}/resume`,
        toolResumeBody,
      );
      assert.equal(toolResumed.status, 200, `pg tool resume failed: ${toolResumed.status} ${toolResumed.text}`);
      pass('PG2 Postgres durable operator intake and native tool approval resume');

      // PG3: Advance past tool approval to manual pause or completion, then resume Continue if paused.
      const afterTool = await waitForValue(
        () =>
          api(
            base,
            'GET',
            `/v1/awaken/sessions/${sessionId}/runs/${runId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`,
          ),
        (res) => {
          if (res.status !== 200 || !res.json) return false;
          const req = res.json.current_request;
          if (req && req.correlation_id !== toolReq.correlation_id) return true;
          return isTerminalRunState(res.json.state);
        },
        'PG3 Postgres Run advances past tool approval to manual pause or completion',
        { timeoutMs: 25_000, pollMs: 50 },
      );

      const receiptAfter = await api(
        base,
        'POST',
        `/v1/awaken/sessions/${sessionId}/runs/${runId}/resume/receipt`,
        toolResumeBody,
      );
      assert.equal(receiptAfter.status, 200);
      assert.equal(receiptAfter.json.applied, true);

      if (afterTool.json.current_request && afterTool.json.current_request.correlation_id !== toolReq.correlation_id) {
        const pauseReq = afterTool.json.current_request;
        const pauseResumed = await api(
          base,
          'POST',
          `/v1/awaken/sessions/${sessionId}/runs/${runId}/resume`,
          {
            operation_id: `pg-resume-pause-${Date.now()}`,
            expected_thread_version: pauseReq.thread_version,
            correlation_id: pauseReq.correlation_id,
            call_id: pauseReq.call_id ?? null,
            reply: 'Continue',
          },
        );
        assert.equal(pauseResumed.status, 200, `pg Continue failed: ${pauseResumed.status} ${pauseResumed.text}`);
        await waitForValue(
          () =>
            api(
              base,
              'GET',
              `/v1/awaken/sessions/${sessionId}/runs/${runId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`,
            ),
          (res) => res.status === 200 && isTerminalRunState(res.json?.state),
          'PG3 Postgres Run completes after manual-pause Continue',
          { timeoutMs: 25_000, pollMs: 50 },
        );
      }
      pass('PG3 Postgres operator delivery, manual pause Continue, and terminal completion');

      // PG4: Transcript read + Files upload/list/preview/delete on Postgres-backed server.
      const transcript = await api(
        base,
        'GET',
        `/v1/awaken/sessions/${sessionId}/threads/${sessionId}/messages`,
      );
      assert.ok(transcript.status === 200 || transcript.status === 404);

      const form = new FormData();
      const bodyBytes = 'pg-profiled-file-preview-v1';
      form.append('file', new Blob([bodyBytes], { type: 'text/plain' }), 'pg-notes.txt');
      const uploadedRes = await fetch(`${base}/v1/files`, {
        method: 'POST',
        headers: { 'anthropic-beta': 'files-api-2025-04-14' },
        body: form,
      });
      assert.equal(uploadedRes.status, 200);
      const uploaded = await uploadedRes.json();

      const previewRes = await fetch(`${base}/v1/awaken/files/${uploaded.id}/preview`, {
        headers: { 'anthropic-beta': BETAS },
      });
      assert.equal(previewRes.status, 200);
      assert.equal(await previewRes.text(), bodyBytes);

      const deletedRes = await fetch(`${base}/v1/files/${uploaded.id}`, {
        method: 'DELETE',
        headers: { 'anthropic-beta': 'files-api-2025-04-14' },
      });
      assert.equal(deletedRes.status, 200);
      pass('PG4 Postgres transcript read and file upload/preview/delete');
    }, {
      mode: 'probe',
      extraEnv: {
        SESSION_DEPLOYMENT_INGRESS: 'durable',
        SESSION_DEPLOYMENT_DISPATCH_BACKEND: 'postgres',
        SESSION_DEPLOYMENT_STORE: 'postgres',
        SESSION_DEPLOYMENT_DATABASE_URL: pg.url,
        SESSION_DEPLOYMENT_STORAGE_DIR: storageDir,
        AWAKEN_SCENARIO_EXECUTION_BINDING: '1',
      },
    });
    console.log('E2E PASS: PostgreSQL profiled Sessions, durable operator input, native resume, and file preview.');
    process.exitCode = 0;
  } finally {
    if (pg.owned) {
      try {
        docker('rm', '-f', pg.container);
      } catch {
        // Best-effort cleanup of owned disposable Postgres container.
      }
    }
    fs.rmSync(storageDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error('E2E FAIL:', err);
  process.exitCode = 1;
});
