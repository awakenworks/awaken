// End-to-end verification of a separate database-less Remote HTTP Worker
// executing profiled Sessions with durable operator input (`BeforeInferenceV1`)
// against both PostgreSQL-backed and SQLite-backed Coordinators over HTTP.
//
// Exercises:
//   - Remote Worker `ClaimBoundOperatorInputReader` (`ReadSource::Remote`)
//   - Coordinator `RuntimePersistence::load_operator_input` + `coordinator_persistence`
//   - PostgreSQL transaction-participating lease/session/checkpoint adapters
//     (`awaken-work-store/src/postgres_participation.rs`,
//      `awaken-session-store/src/postgres/participation.rs`,
//      `awaken-dispatch/src/postgres_checkpoint/participation.rs`)
//   - Remote Worker reservation recovery, claimed progress, native resume/receipt,
//     operator guidance/pause/Continue, and cancel over HTTP.
//
// Run: (from e2e/)  node remote_worker_postgres_operator_input_e2e.mjs

import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import Anthropic from '@anthropic-ai/sdk';
import {
  pass,
  spawnServer,
  stopServer,
  waitForPort,
  waitForSessionEventReceipt,
  waitForValue,
} from './harness.mjs';
import { withoutControlAuthority } from './process_environment.mjs';
import { workdirWorkerManifestFixture } from './fixtures/worker_manifest_fixture.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const PG_PORT = Number(process.env.E2E_PORT ?? 38296);
const SQLITE_PORT = PG_PORT + 1;
const BETAS = 'managed-agents-2026-04-01';
const INHERITED_DATABASE_URL = process.env.SESSION_DEPLOYMENT_DATABASE_URL;

function docker(...args) {
  return execFileSync('docker', args, { cwd: ROOT, encoding: 'utf8' }).trim();
}

async function startPostgres() {
  if (INHERITED_DATABASE_URL) {
    return { container: null, url: INHERITED_DATABASE_URL, owned: false };
  }
  const container = `awaken-remote-op-pg-${process.pid}-${Date.now()}`;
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
    'disposable Postgres to become healthy',
    { timeoutMs: 60_000, pollMs: 250 },
  );
  const hostPort = docker('port', container, '5432/tcp')
    .split('\n')[0]
    .trim()
    .split(':')
    .pop();
  return {
    container,
    url: `postgres://postgres:test@127.0.0.1:${hostPort}/awaken`,
    owned: true,
  };
}

function stopPostgres(pg) {
  if (pg?.owned && pg.container) {
    try {
      docker('rm', '-f', pg.container);
    } catch {
      // Best-effort cleanup of disposable container.
    }
  }
}

async function api(base, method, uri, body, extraHeaders = {}) {
  const res = await fetch(`${base}${uri}`, {
    method,
    headers: {
      'anthropic-beta': BETAS,
      ...(body !== undefined ? { 'content-type': 'application/json' } : {}),
      ...extraHeaders,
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

async function driveRemoteOperatorFlow(baseUrl, labelPrefix) {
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
  const sessionId = `sesn_${labelPrefix}_${Date.now()}`;
  const created = await api(baseUrl, 'POST', '/v1/awaken/sessions', {
    session_id: sessionId,
    mode: 'interactive',
    agent_id: 'assistant',
    environment_id: 'env_default',
    tools: askWriteTools,
  });
  assert.ok(
    created.status >= 200 && created.status < 300,
    `${labelPrefix} create profiled session failed: ${created.status} ${created.text}`,
  );

  // Run 1: HITL write (always_ask) + durable operator guidance + pause + native resume + Continue.
  const runId = `run_${labelPrefix}_op_${Date.now()}`;
  const submitted = await api(baseUrl, 'POST', `/v1/awaken/sessions/${sessionId}/runs`, {
    agent_id: 'assistant',
    operation_id: `op_${runId}`,
    run_id: runId,
    messages: [
      {
        id: `msg_${runId}`,
        role: 'User',
        content: [{ type: 'text', text: 'HELLO-REMOTE-OPERATOR-INPUT' }],
      },
    ],
    execution_requirements: {
      tool_capability_narrowing: 'configured',
      required_worker_capabilities: ['durable-operator-input-reader/v1'],
    },
  });
  assert.equal(submitted.status, 200, `${labelPrefix} submit run failed: ${submitted.status} ${submitted.text}`);

  const awaitingTool = await waitForValue(
    () =>
      api(
        baseUrl,
        'GET',
        `/v1/awaken/sessions/${sessionId}/runs/${runId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`,
      ),
    (res) => res.status === 200 && Boolean(res.json?.current_request),
    `${labelPrefix} remote-worker Run reaches awaiting_permission`,
    { timeoutMs: 30_000, pollMs: 50 },
  );
  const toolReq = awaitingTool.json.current_request;
  assert.ok(toolReq?.correlation_id, `${labelPrefix} missing tool correlation_id`);
  assert.equal(awaitingTool.json.durable_input, 'before_inference_v1');

  const dispatchView = await api(baseUrl, 'GET', `/v1/awaken/sessions/${sessionId}/runs/${runId}/dispatch`);
  assert.equal(dispatchView.status, 200, `${labelPrefix} dispatch read failed`);

  const guide = await api(baseUrl, 'POST', `/v1/awaken/sessions/${sessionId}/runs/${runId}/inputs`, {
    message_id: `${labelPrefix}-guide-1`,
    input: { kind: 'guidance', text: 'Remote worker durable operator guidance.' },
  });
  assert.equal(guide.status, 200, `${labelPrefix} guidance failed: ${guide.status} ${guide.text}`);

  const pause = await api(baseUrl, 'POST', `/v1/awaken/sessions/${sessionId}/runs/${runId}/inputs`, {
    message_id: `${labelPrefix}-pause-1`,
    input: { kind: 'pause' },
  });
  assert.equal(pause.status, 200, `${labelPrefix} pause failed: ${pause.status} ${pause.text}`);

  const resumeBody = {
    operation_id: `res_${labelPrefix}_tool_${Date.now()}`,
    expected_thread_version: toolReq.thread_version,
    correlation_id: toolReq.correlation_id,
    call_id: toolReq.call_id,
    reply: { Confirm: { Allow: { note: 'remote worker approved' } } },
  };
  const receiptBefore = await api(
    baseUrl,
    'POST',
    `/v1/awaken/sessions/${sessionId}/runs/${runId}/resume/receipt`,
    resumeBody,
  );
  assert.equal(receiptBefore.status, 200);
  assert.equal(receiptBefore.json.applied, false);

  const resumed = await api(
    baseUrl,
    'POST',
    `/v1/awaken/sessions/${sessionId}/runs/${runId}/resume`,
    resumeBody,
  );
  assert.equal(resumed.status, 200, `${labelPrefix} tool resume failed: ${resumed.status} ${resumed.text}`);

  const afterTool = await waitForValue(
    () =>
      api(
        baseUrl,
        'GET',
        `/v1/awaken/sessions/${sessionId}/runs/${runId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`,
      ),
    (res) =>
      res.status === 200
      && (isTerminalRunState(res.json?.state)
        || (res.json?.current_request && res.json.current_request.correlation_id !== toolReq.correlation_id)),
    `${labelPrefix} remote-worker Run advances after tool approval`,
    { timeoutMs: 30_000, pollMs: 50 },
  );

  const receiptAfter = await api(
    baseUrl,
    'POST',
    `/v1/awaken/sessions/${sessionId}/runs/${runId}/resume/receipt`,
    resumeBody,
  );
  assert.equal(receiptAfter.status, 200);
  assert.equal(receiptAfter.json.applied, true);

  if (!isTerminalRunState(afterTool.json?.state) && afterTool.json?.current_request) {
    const pauseReq = afterTool.json.current_request;
    const cont = await api(
      baseUrl,
      'POST',
      `/v1/awaken/sessions/${sessionId}/runs/${runId}/resume`,
      {
        operation_id: `res_${labelPrefix}_cont_${Date.now()}`,
        expected_thread_version: pauseReq.thread_version,
        correlation_id: pauseReq.correlation_id,
        reply: 'Continue',
      },
    );
    assert.equal(cont.status, 200, `${labelPrefix} Continue failed: ${cont.status} ${cont.text}`);

    await waitForValue(
      () =>
        api(
          baseUrl,
          'GET',
          `/v1/awaken/sessions/${sessionId}/runs/${runId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`,
        ),
      (res) => res.status === 200 && isTerminalRunState(res.json?.state),
      `${labelPrefix} remote-worker Run completes after Continue`,
      { timeoutMs: 30_000, pollMs: 50 },
    );
  }

  // Run 2: fresh Session so ProbeModel pauses on write approval, then cancel over HTTP.
  const cancelSessionId = `sesn_${labelPrefix}_cancel_${Date.now()}`;
  const cancelCreated = await api(baseUrl, 'POST', '/v1/awaken/sessions', {
    session_id: cancelSessionId,
    mode: 'interactive',
    agent_id: 'assistant',
    environment_id: 'env_default',
    tools: askWriteTools,
  });
  assert.ok(cancelCreated.status >= 200 && cancelCreated.status < 300);

  const cancelRunId = `run_${labelPrefix}_cancel_${Date.now()}`;
  const submittedCancel = await api(baseUrl, 'POST', `/v1/awaken/sessions/${cancelSessionId}/runs`, {
    agent_id: 'assistant',
    operation_id: `op_${cancelRunId}`,
    run_id: cancelRunId,
    messages: [
      {
        id: `msg_${cancelRunId}`,
        role: 'User',
        content: [{ type: 'text', text: 'HELLO-REMOTE-CANCEL' }],
      },
    ],
    execution_requirements: {
      tool_capability_narrowing: 'configured',
      required_worker_capabilities: ['durable-operator-input-reader/v1'],
    },
  });
  assert.equal(submittedCancel.status, 200);

  await waitForValue(
    () =>
      api(
        baseUrl,
        'GET',
        `/v1/awaken/sessions/${cancelSessionId}/runs/${cancelRunId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`,
      ),
    (res) => res.status === 200 && Boolean(res.json?.current_request),
    `${labelPrefix} cancel Run reaches awaiting_permission`,
    { timeoutMs: 30_000, pollMs: 50 },
  );

  // Queue a durable guidance operator input right before cancelling so archiving the
  // Session drives `terminal_resolution.rs::resolve_terminal_event_batches` over a
  // pending operator-input Run with exact Thread recovery evidence.
  const pendingGuideBeforeCancel = await api(
    baseUrl,
    'POST',
    `/v1/awaken/sessions/${cancelSessionId}/runs/${cancelRunId}/inputs`,
    {
      message_id: `msg_${labelPrefix}_cancel_guide_${Date.now()}`,
      input: { kind: 'guidance', text: 'Pending guidance to be resolved on terminal Session archive.' },
    },
  );
  assert.equal(
    pendingGuideBeforeCancel.status,
    200,
    `${labelPrefix} pending guidance before cancel failed: ${pendingGuideBeforeCancel.status} ${pendingGuideBeforeCancel.text}`,
  );

  const cancelled = await api(
    baseUrl,
    'POST',
    `/v1/awaken/sessions/${cancelSessionId}/runs/${cancelRunId}/cancel`,
    { reason: 'remote worker cancel check' },
  );
  assert.ok(cancelled.status >= 200 && cancelled.status < 300, `${labelPrefix} cancel failed: ${cancelled.status} ${cancelled.text}`);

  await waitForValue(
    () =>
      api(
        baseUrl,
        'GET',
        `/v1/awaken/sessions/${cancelSessionId}/runs/${cancelRunId}/events?include_tool_review=true&dispatch_after=0&lifecycle_after=0&limit=64`,
      ),
    (res) => res.status === 200 && isTerminalRunState(res.json?.state),
    `${labelPrefix} cancelled Run reaches terminal state`,
    { timeoutMs: 30_000, pollMs: 50 },
  );

  // Archive the Session so remote Postgres worker exercises terminal-root Work observation
  // and terminal event-batch cleanup (retrying briefly if the pending operator-input batch
  // is still settling in recovery).
  const closeRemoteCancel = await waitForValue(
    () => api(baseUrl, 'POST', `/v1/sessions/${cancelSessionId}/archive`, {}),
    (res) => res.status >= 200 && res.status < 300,
    `${labelPrefix} archive session succeeds after pending batch settles`,
    { timeoutMs: 20_000, pollMs: 100 },
  );
  assert.ok(
    closeRemoteCancel.status >= 200 && closeRemoteCancel.status < 300,
    `${labelPrefix} archive session failed: ${closeRemoteCancel.status} ${closeRemoteCancel.text}`,
  );

  // Run 3: Managed Session Event (`PreparedSessionCommand`) over the remote HTTP worker.
  // Drives `session_coordination.rs` prepared-activity path, `prepare_session_persistence`,
  // `prepare_claimed_recovery`, `activity.rs::with_repository`, and (on PostgreSQL) the
  // `PgTransactionResource` same-transaction participation adapters.
  const client = new Anthropic({ baseURL: baseUrl, apiKey: 'e2e-remote-worker-key' }); // awaken-allow(secret):
  const managedSess = await client.beta.sessions.create({
    agent: 'assistant',
    environment_id: 'env_default',
    betas: [BETAS],
  });
  const sent = await client.beta.sessions.events.send(managedSess.id, {
    events: [{ type: 'user.message', content: [{ type: 'text', text: 'PREPARED-SESSION-REMOTE-WORKER' }] }],
    betas: [BETAS],
  });
  const sentId = sent.data[0]?.id;
  assert.equal(typeof sentId, 'string', `${labelPrefix} managed event receipt id`);

  const seen = await waitForSessionEventReceipt(
    client,
    managedSess.id,
    sentId,
    [BETAS],
    ({ delta }) => delta.some((e) =>
      (e.type === 'agent.tool_use' && e.evaluated_permission === 'ask')
      || e.type === 'session.status_idle'
    ),
    `${labelPrefix} prepared Managed Session reaches ask or idle`,
  );
  const askEvt = seen.delta.find((e) => e.type === 'agent.tool_use' && e.evaluated_permission === 'ask');
  if (askEvt) {
    const allowed = await client.beta.sessions.events.send(managedSess.id, {
      events: [{ type: 'user.tool_confirmation', tool_use_id: askEvt.id, result: 'allow' }],
      betas: [BETAS],
    });
    const allowId = allowed.data[0]?.id;
    assert.equal(typeof allowId, 'string');
    await waitForSessionEventReceipt(
      client,
      managedSess.id,
      allowId,
      [BETAS],
      ({ delta }) => delta.some((e) => e.type === 'session.status_idle'),
      `${labelPrefix} prepared Managed Session settles after tool allow`,
    );
  }

  // Run 4: DefineOutcome (`user.define_outcome`) over the remote HTTP worker.
  // Drives `run_prepared_session_run` (`PreparedSessionCommand`) through
  // `session_coordination.rs`, `coordination.rs`, `activity.rs::with_repository`,
  // `construction.rs::prepare_session_persistence`, `session_dispatch_observer.rs`,
  // and `worker_claimed_persistence.rs` (on PostgreSQL).
  const outcomeReceipt = await client.beta.sessions.events.send(managedSess.id, {
    events: [{
      type: 'user.define_outcome',
      description: 'Verify remote worker PreparedSessionCommand outcome evaluation',
      rubric: { type: 'text', content: 'The reply acknowledges the task.' },
      max_iterations: 2,
    }],
    betas: [BETAS],
  });
  const outcomeEvt = outcomeReceipt.data[0];
  assert.equal(typeof outcomeEvt?.id, 'string', `${labelPrefix} outcome event receipt id`);
  await waitForSessionEventReceipt(
    client,
    managedSess.id,
    outcomeEvt.id,
    [BETAS],
    ({ delta }) => delta.some((e) =>
      e.type === 'span.outcome_evaluation_end'
      || e.type === 'session.status_idle'
    ),
    `${labelPrefix} remote-worker Outcome evaluation finishes`,
  );
}

async function main() {
  // Cause-effect graph / decision table:
  // C1=Coordinator disables local pool and runs PostgreSQL store+dispatch with bound worker transport;
  // C2=Separate database-less Remote HTTP Worker claims and executes durable-operator-input Runs;
  // C3=Coordinator runs SQLite store+dispatch with a separate Remote HTTP Worker.
  // Rules:
  //   R1(C1+C2)->PostgreSQL transaction-participating leases/sessions/checkpoints + remote load_operator_input succeed;
  //   R2(C3+C2)->SQLite Coordinator + remote HTTP Worker durable operator input + cancel succeed.
  const pg = await startPostgres();
  const pgStorageDir = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-remote-pg-op-'));
  const sqliteStorageDir = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-remote-sqlite-op-'));
  const workerEnvBase = withoutControlAuthority(process.env);
  try {
    // R1: PostgreSQL Coordinator + Remote HTTP Worker.
    const pgCoord = spawnServer('probe', PG_PORT, {
      SESSION_DEPLOYMENT_STORAGE_DIR: pgStorageDir,
      SESSION_DEPLOYMENT_INGRESS: 'durable',
      SESSION_DEPLOYMENT_DISABLE_LOCAL_POOL: '1',
      SESSION_DEPLOYMENT_DATABASE_URL: pg.url,
      SESSION_DEPLOYMENT_STORE: 'postgres',
      SESSION_DEPLOYMENT_DISPATCH_BACKEND: 'postgres',
      AWAKEN_SCENARIO_EXECUTION_BINDING: '1',
    });
    let pgWorker = null;
    try {
      await waitForPort(PG_PORT, 180_000, pgCoord.server);

      // R0: Before any remote worker registers, observe dispatch blockers -> NoWorkers
      // (`session_dispatch_reads.rs`).
      const nwSessionId = `sesn_no_workers_${Date.now()}`;
      const nwSess = await api(pgCoord.baseUrl, 'POST', '/v1/awaken/sessions', {
        session_id: nwSessionId,
        mode: 'interactive',
        agent_id: 'assistant',
        environment_id: 'env_default',
      });
      assert.ok(nwSess.status >= 200 && nwSess.status < 300, `R0 session failed: ${nwSess.text}`);
      const nwRunId = `run_no_workers_${Date.now()}`;
      const nwSub = await api(pgCoord.baseUrl, 'POST', `/v1/awaken/sessions/${nwSessionId}/runs`, {
        agent_id: 'assistant',
        operation_id: `op_${nwRunId}`,
        run_id: nwRunId,
        messages: [{ id: `msg_${nwRunId}`, role: 'User', content: [{ type: 'text', text: 'NO-WORKERS-CHECK' }] }],
        execution_requirements: {
          tool_capability_narrowing: 'configured',
          required_worker_capabilities: ['durable-operator-input-reader/v1'],
        },
      });
      assert.equal(nwSub.status, 200, `R0 submit failed: ${nwSub.text}`);
      const nwDispatch = await api(pgCoord.baseUrl, 'GET', `/v1/awaken/sessions/${nwSessionId}/runs/${nwRunId}/dispatch`);
      assert.equal(nwDispatch.status, 200, `R0 dispatch read failed: ${nwDispatch.status} ${nwDispatch.text}`);
      const nwCancel = await api(pgCoord.baseUrl, 'POST', `/v1/awaken/sessions/${nwSessionId}/runs/${nwRunId}/cancel`, {
        reason: 'no-workers dispatch check complete',
      });
      assert.ok(nwCancel.status >= 200 && nwCancel.status < 300, `R0 cancel failed: ${nwCancel.text}`);

      // R0b: Deterministically verify PostgreSQL pending-input idempotency
      // (insert, exact duplicate replay, and conflicting payload rejection)
      // through the live worker dispatch HTTP boundary before spawning pgWorker.
      const idempWorkerId = `pg-idemp-probe-${process.pid}`;
      const workerHeaders = { 'x-awaken-worker-id': idempWorkerId };
      const probeReg = await api(
        pgCoord.baseUrl,
        'POST',
        '/v1/worker/register',
        {
          registration: {
            worker_id: idempWorkerId,
            incarnation_id: `${idempWorkerId}-${Date.now()}`,
            manifest: workdirWorkerManifestFixture({
              buildDigest: 'remote-pg-op-idemp-probe',
              capabilities: ['host-executor/v1', 'native-runtime'],
            }),
          },
        },
        workerHeaders,
      );
      assert.equal(probeReg.status, 200, `R0b probe register failed: ${probeReg.text}`);
      const probeIdentity = probeReg.json?.worker?.snapshot?.identity;
      assert.ok(probeIdentity, 'R0b probe registration returns identity');
      try {
        const probeHb = await api(
          pgCoord.baseUrl,
          'POST',
          '/v1/worker/heartbeat',
          { identity: probeIdentity, heartbeat: { sequence: 1, ready: true, in_flight: 0 } },
          workerHeaders,
        );
        assert.equal(probeHb.status, 200, `R0b probe heartbeat failed: ${probeHb.text}`);
        const deliveryMsgId = `pg-idemp-delivery-${Date.now()}`;
        const deliveryInput = {
          message_id: deliveryMsgId,
          run_id: nwRunId,
          thread_id: nwSessionId,
          available_at_ms: null,
          payload: {
            kind: 'delivery',
            correlation_id: 'pg-idemp-corr-1',
            result: { Input: 'idempotent-first-payload' },
            context_messages: [],
          },
        };
        const firstDeliver = await api(
          pgCoord.baseUrl,
          'POST',
          '/v1/worker/dispatch/deliver_and_claim',
          { identity: probeIdentity, input: deliveryInput },
          workerHeaders,
        );
        assert.equal(firstDeliver.status, 200, `R0b first delivery failed: ${firstDeliver.text}`);
        assert.equal(firstDeliver.json?.claimed, null, 'R0b cancelled run is not claimed');

        const duplicateDeliver = await api(
          pgCoord.baseUrl,
          'POST',
          '/v1/worker/dispatch/deliver_and_claim',
          { identity: probeIdentity, input: deliveryInput },
          workerHeaders,
        );
        assert.equal(
          duplicateDeliver.status,
          200,
          `R0b exact duplicate delivery must succeed idempotently: ${duplicateDeliver.text}`,
        );
        assert.equal(duplicateDeliver.json?.claimed, null);

        const conflictDeliver = await api(
          pgCoord.baseUrl,
          'POST',
          '/v1/worker/dispatch/deliver_and_claim',
          {
            identity: probeIdentity,
            input: {
              ...deliveryInput,
              payload: {
                ...deliveryInput.payload,
                result: { Input: 'conflicting-second-payload' },
              },
            },
          },
          workerHeaders,
        );
        assert.ok(
          conflictDeliver.status >= 400,
          `R0b conflicting payload with reused message_id must fail: ${conflictDeliver.status} ${conflictDeliver.text}`,
        );
        pass('R0b PostgreSQL pending-input idempotent replay and conflict rejection verified over HTTP');
      } finally {
        await api(
          pgCoord.baseUrl,
          'POST',
          '/v1/worker/quiesced',
          { identity: probeIdentity },
          workerHeaders,
        );
        await api(
          pgCoord.baseUrl,
          'POST',
          '/v1/worker/deregister',
          { identity: probeIdentity },
          workerHeaders,
        );
      }

      pgWorker = spawnServer(
        'probe',
        0,
        {
          SESSION_DEPLOYMENT_INGRESS: 'durable',
          AWAKEN_UPSTREAM_URL: pgCoord.baseUrl,
          AWAKEN_SCENARIO_ROLE: 'worker',
          AWAKEN_WORKER_ID: 'remote-pg-operator-worker-1',
        },
        workerEnvBase,
      ).server;
      await driveRemoteOperatorFlow(pgCoord.baseUrl, 'pg_remote');
      pass('R1 PostgreSQL Coordinator + Remote HTTP Worker durable operator input, resume, and cancel');
    } finally {
      if (pgWorker) await stopServer(pgWorker);
      await stopServer(pgCoord.server);
    }

    // R2: SQLite Coordinator + Remote HTTP Worker.
    const sqCoord = spawnServer('probe', SQLITE_PORT, {
      SESSION_DEPLOYMENT_STORAGE_DIR: sqliteStorageDir,
      SESSION_DEPLOYMENT_INGRESS: 'durable',
      SESSION_DEPLOYMENT_DISABLE_LOCAL_POOL: '1',
      AWAKEN_SCENARIO_EXECUTION_BINDING: '1',
    });
    let sqWorker = null;
    try {
      await waitForPort(SQLITE_PORT, 180_000, sqCoord.server);
      sqWorker = spawnServer(
        'probe',
        0,
        {
          SESSION_DEPLOYMENT_INGRESS: 'durable',
          AWAKEN_UPSTREAM_URL: sqCoord.baseUrl,
          AWAKEN_SCENARIO_ROLE: 'worker',
          AWAKEN_WORKER_ID: 'remote-sqlite-operator-worker-1',
        },
        workerEnvBase,
      ).server;
      await driveRemoteOperatorFlow(sqCoord.baseUrl, 'sqlite_remote');
      pass('R2 SQLite Coordinator + Remote HTTP Worker durable operator input, resume, and cancel');
    } finally {
      if (sqWorker) await stopServer(sqWorker);
      await stopServer(sqCoord.server);
    }

    // R3: `revise` Coordinator + Remote HTTP Worker driving multi-iteration `user.define_outcome`
    // (`run_prepared_session_run` / `PreparedSessionCommand` over SQLite + PostgreSQL HTTP worker).
    const reviseDir = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-remote-revise-'));
    const revisePort = SQLITE_PORT + 1;
    const revCoord = spawnServer('revise', revisePort, {
      SESSION_DEPLOYMENT_STORAGE_DIR: reviseDir,
      SESSION_DEPLOYMENT_INGRESS: 'durable',
      SESSION_DEPLOYMENT_DISABLE_LOCAL_POOL: '1',
      AWAKEN_SCENARIO_EXECUTION_BINDING: '1',
    });
    let revWorker = null;
    try {
      await waitForPort(revisePort, 180_000, revCoord.server);
      revWorker = spawnServer(
        'revise',
        0,
        {
          SESSION_DEPLOYMENT_INGRESS: 'durable',
          AWAKEN_UPSTREAM_URL: revCoord.baseUrl,
          AWAKEN_SCENARIO_ROLE: 'worker',
          AWAKEN_WORKER_ID: 'remote-revise-worker-1',
        },
        workerEnvBase,
      ).server;
      const revClient = new Anthropic({ baseURL: revCoord.baseUrl, apiKey: 'e2e-remote-revise-key' }); // awaken-allow(secret):
      const revSess = await revClient.beta.sessions.create({
        agent: 'assistant',
        environment_id: 'env_default',
        betas: [BETAS],
      });
      const draft = await revClient.beta.sessions.events.send(revSess.id, {
        events: [{ type: 'user.message', content: [{ type: 'text', text: 'write something' }] }],
        betas: [BETAS],
      });
      await waitForSessionEventReceipt(
        revClient,
        revSess.id,
        draft.data[0]?.id,
        [BETAS],
        ({ delta }) => delta.some((e) => e.type === 'agent.message')
          && [...delta].reverse().find((e) => e.type === 'session.status_idle')?.stop_reason?.type === 'end_turn',
        'R3 remote-worker draft Run settles',
      );
      const outcome = await revClient.beta.sessions.events.send(revSess.id, {
        events: [{ type: 'user.define_outcome', description: 'finish it', rubric: { type: 'text', content: 'FINAL' }, max_iterations: 3 }],
        betas: [BETAS],
      });
      const outcomeEvt = outcome.data[0];
      await waitForSessionEventReceipt(
        revClient,
        revSess.id,
        outcomeEvt.id,
        [BETAS],
        ({ delta }) => delta.some((e) =>
          e.type === 'span.outcome_evaluation_end'
          && e.outcome_id === outcomeEvt.outcome_id
          && e.result === 'satisfied'),
        'R3 remote-worker multi-iteration DefineOutcome satisfies',
      );
      pass('R3 remote HTTP Worker PreparedSessionCommand multi-iteration DefineOutcome');
    } finally {
      if (revWorker) await stopServer(revWorker);
      await stopServer(revCoord.server);
      fs.rmSync(reviseDir, { recursive: true, force: true });
    }

    console.log('E2E PASS: Remote HTTP Worker durable operator input over PostgreSQL and SQLite.');
    process.exitCode = 0;
  } finally {
    stopPostgres(pg);
    fs.rmSync(pgStorageDir, { recursive: true, force: true });
    fs.rmSync(sqliteStorageDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error('E2E FAIL:', err);
  process.exitCode = 1;
});
