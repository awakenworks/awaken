// Live production-binary end-to-end proof of model-backed `auto` permission
// evaluation over the REAL `awaken` AllInOne binary (`spawnProduction`),
// mock `/v1/systemone` decision server, online tenant `/v1/config/permission`,
// per-session `/v1/awaken/sessions/{id}/permission`, `/v1/config/capabilities`,
// and official `@anthropic-ai/sdk` client.
//
// Proves the complete production chain from online configuration to runtime enforcement:
// 1. Start the real AllInOne `awaken` binary (`spawnProduction`).
// 2. Register a `typesafe` System One provider connection pointing at a local
//    mock `/v1/systemone` server (`POST /v1/config/provider-connections`).
// 3. Activate `mode = "system_one"` via `PUT /v1/config/permission` and verify
//    `GET /v1/config/capabilities` transitions to `permission.auto_mode = "model_backed"`.
// 4. Dry-run `POST /v1/config/permission/test` against the live evaluator.
// 5. Create a Managed Agent + Session with `permission_policy: { type: "auto" }`
//    and attach a monotonic Session narrowing check (`write` -> `ask`) via
//    `PATCH /v1/awaken/sessions/{id}/permission`, verifying Anthropic wire
//    isolation (no `permission_configuration` leaked on `/v1/sessions/{id}`).
// 6. Run a real turn (`write` then `read` via fake Anthropic `probe` behavior):
//    - `write` hits the live `/v1/systemone` server; the Session narrowing check
//      fires and narrows `allow` -> `ask (indeterminate)` for human approval.
//    - After human approval, `read` hits `/v1/systemone` and runs unattended
//      (`allow`) with zero extra confirmation.
// 7. Switch Workspace permission mode to `"disabled"` and verify
//    `GET /v1/config/capabilities` transitions to `auto_mode = "unavailable"`.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import Anthropic from '@anthropic-ai/sdk';
import { startFakeAnthropic } from './fixtures/fake_anthropic_fixture.mjs';
import { withoutAmbientProviderKeys } from './process_environment.mjs';
import {
  spawnProduction,
  stopServer,
  waitForPort,
  pass,
  provisionProviderTestModel,
  waitForSessionEventReceipt,
} from './harness.mjs';

const BETAS = ['managed-agents-2026-04-01'];
const PORT = Number(process.env.E2E_PORT ?? 38292);
const DATA_DIR = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-auto-s1-'));

function startMockSystemOneServer() {
  const received = [];
  const server = http.createServer((req, res) => {
    const chunks = [];
    req.on('data', (c) => chunks.push(c));
    req.on('end', () => {
      const raw = Buffer.concat(chunks).toString('utf8');
      if (req.method === 'GET' && req.url?.endsWith('/models')) {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ data: [{ id: 'jev-latest' }] }));
        return;
      }
      if (req.method === 'POST' && req.url?.endsWith('/systemone')) {
        const body = JSON.parse(raw);
        received.push(body);
        const toolId = body?.state?.proposed_tool_call?.tool_id ?? '';
        const hasSessionWriteGuard = Boolean(body?.questions?.['check:session_write_guard']);
        const answers = {
          cma_verdict: {
            type: 'choice',
            choice: 'allow',
            confidence: 0.96,
            probabilities: { allow: 0.96, high_risk: 0.01, indeterminate: 0.03 },
          },
          cma_prompt_injection: { type: 'noul', noul: 0.01 },
        };
        if (hasSessionWriteGuard) {
          answers['check:session_write_guard'] = {
            type: 'noul',
            noul: toolId === 'write' ? 0.92 : 0.04,
          };
        }
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ model: 'jev-1.13.0', answers }));
        return;
      }
      res.writeHead(404, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ error: `unexpected route ${req.method} ${req.url}` }));
    });
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      const addr = server.address();
      resolve({
        baseUrl: `http://127.0.0.1:${addr.port}/v1`,
        received,
        close: () => new Promise((r) => server.close(r)),
      });
    });
  });
}

async function apiJson(baseUrl, method, urlPath, body) {
  const res = await fetch(`${baseUrl}${urlPath}`, {
    method,
    headers: { 'content-type': 'application/json' },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await res.text();
  return { status: res.status, json: text ? JSON.parse(text) : null, text };
}

async function main() {
  const key = 'auto-s1-e2e-key'; // awaken-allow(secret): (synthetic upstream)
  const upstream = await startFakeAnthropic(key, {
    models: ['auto-s1-probe'],
    behavior: 'probe',
  });
  const systemOne = await startMockSystemOneServer();
  const baseUrl = `http://127.0.0.1:${PORT}`;
  let server = null;
  try {
    server = spawnProduction(
      DATA_DIR,
      PORT,
      { fields: { log_filter: 'warn' } },
      withoutAmbientProviderKeys(process.env),
    );
    await waitForPort(PORT, 120_000, server);

    const ctxRes = await fetch(`${baseUrl}/v1/config/workspace-context`);
    assert.ok(ctxRes.ok, 'workspace context must resolve');
    const workspaceId = ctxRes.headers.get('anthropic-workspace-id') ?? '';

    const published = await provisionProviderTestModel(baseUrl, workspaceId, {
      id: 'auto-s1',
      provider_id: 'anthropic',
      dialect: 'anthropic_messages',
      base_url: `${upstream.url}/v1`,
      secret: key,
      model_id: 'auto-s1-probe',
      timeout_secs: 60,
    });

    // 1) Initial capabilities: observing_only
    const cap0 = await apiJson(baseUrl, 'GET', '/v1/config/capabilities');
    assert.equal(cap0.status, 200);
    assert.equal(cap0.json.permission?.auto_mode, 'observing_only');
    pass('initial /v1/config/capabilities advertises observing_only');

    // 2) Register TypeSafe System One provider connection pointing to local mock
    const conn = await apiJson(baseUrl, 'POST', '/v1/config/provider-connections', {
      idempotency_key: 'e2e-typesafe-s1-conn',
      workspace_id: workspaceId,
      provider_id: 'typesafe',
      display_name: 'TypeSafe System One (E2E)',
      dialect: 'system_one',
      base_url: systemOne.baseUrl,
      secret: 'ts-e2e-key', // awaken-allow(secret): (synthetic test fixture)
    });
    assert.ok(
      conn.status === 200 || conn.status === 201,
      `provider-connections failed (${conn.status}): ${conn.text}`,
    );
    pass('registered System One provider connection online');

    // 3) Configure Workspace auto permission mode = system_one via PUT /v1/config/permission
    const saved = await apiJson(baseUrl, 'PUT', '/v1/config/permission', {
      expected_revision: 0,
      config: {
        auto_evaluation: {
          mode: 'system_one',
          primary: {
            kind: 'system_one',
            model_ref: 'typesafe:jev-latest',
            timeout_ms: 3000,
          },
        },
      },
    });
    assert.equal(saved.status, 200, `PUT /v1/config/permission failed (${saved.status}): ${saved.text}`);
    assert.equal(saved.json.revision, 1);
    assert.equal(saved.json.capability.auto_mode, 'model_backed');
    assert.equal(saved.json.capability.evaluator_kind, 'system_one');

    const cap1 = await apiJson(baseUrl, 'GET', '/v1/config/capabilities');
    assert.equal(cap1.status, 200);
    assert.equal(cap1.json.permission?.auto_mode, 'model_backed');
    assert.equal(cap1.json.permission?.evaluator_kind, 'system_one');
    pass('PUT /v1/config/permission activated model_backed System One capability');

    // 4) Dry-run POST /v1/config/permission/test against the live production binary + mock /v1/systemone
    const dryRun = await apiJson(baseUrl, 'POST', '/v1/config/permission/test', {
      tool_id: 'read',
      arguments: { path: 'probe.txt' },
      trusted_primary_user_messages: ['read probe.txt'],
    });
    assert.equal(dryRun.status, 200, `dry-run failed: ${dryRun.text}`);
    assert.equal(dryRun.json.evaluated_permission, 'allow');
    assert.equal(dryRun.json.report.evaluator_kind, 'system_one');
    pass('POST /v1/config/permission/test live dry-run succeeded');

    // 5) Create Managed Agent + Session with `auto` policy & attach Session narrowing check (`write` -> `ask`)
    const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: baseUrl });
    const agent = await client.beta.agents.create({
      name: 'auto-system-one-e2e',
      model: published.model,
      tools: [{
        type: 'agent_toolset_20260401',
        default_config: { enabled: true, permission_policy: { type: 'auto' } },
      }],
      betas: BETAS,
    });
    const session = await client.beta.sessions.create({
      agent: { type: 'agent', id: agent.id, version: agent.version },
      environment_id: 'env_default',
      betas: BETAS,
    });

    const patched = await apiJson(
      baseUrl,
      'PATCH',
      `/v1/awaken/sessions/${session.id}/permission`,
      {
        checks: [{
          id: 'session_write_guard',
          match_tools: ['write'],
          prompt: 'Does this write modify workspace files?',
          effect: 'ask',
          threshold: 0.75,
        }],
      },
    );
    assert.equal(patched.status, 200, `PATCH session permission failed (${patched.status}): ${patched.text}`);
    assert.equal(patched.json.object, 'awaken.session_permission');
    assert.equal(patched.json.checks.length, 1);

    // Wire isolation: Anthropic `/v1/sessions/{id}` must NOT expose `permission_configuration`
    const retrieved = await client.beta.sessions.retrieve(session.id, { betas: BETAS });
    assert.equal('permission_configuration' in retrieved, false);
    pass('PATCH /v1/awaken/sessions/{id}/permission persisted narrowing check with wire isolation');

    // 6) Drive real turn: `write` is narrowed to `ask` by Session check; after approval `read` runs unattended (`allow`)
    const countBeforeTurn = systemOne.received.length;
    const receipt = await client.beta.sessions.events.send(session.id, {
      events: [{ type: 'user.message', content: [{ type: 'text', text: 'write then read probe.txt' }] }],
      betas: BETAS,
    });
    const receiptId = receipt.data[0]?.id;

    const gated = await waitForSessionEventReceipt(
      client,
      session.id,
      receiptId,
      BETAS,
      ({ delta }) => delta.some((e) => e.type === 'agent.tool_use')
        && [...delta].reverse().find((e) => e.type === 'session.status_idle')
          ?.stop_reason?.type === 'requires_action',
      'model-backed auto + session check to require approval on write',
    );
    const writeEvent = gated.delta.find((e) => e.type === 'agent.tool_use');
    assert.equal(writeEvent.name, 'write');
    assert.equal(writeEvent.evaluated_permission, 'ask');
    assert.deepEqual(writeEvent.evaluation, {
      type: 'auto',
      evaluated_permission: { type: 'ask', reason_code: 'indeterminate' },
    });
    assert.ok(
      systemOne.received.length > countBeforeTurn,
      'real production runtime must have queried live /v1/systemone server',
    );
    pass('live System One + session narrowing check gated write to ask');

    const approval = await client.beta.sessions.events.send(session.id, {
      events: [{ type: 'user.tool_confirmation', tool_use_id: writeEvent.id, result: 'allow' }],
      betas: BETAS,
    });
    const finished = await waitForSessionEventReceipt(
      client,
      session.id,
      approval.data[0]?.id,
      BETAS,
      ({ delta }) => [...delta].reverse().find((e) => e.type === 'session.status_idle')
        ?.stop_reason?.type === 'end_turn',
      'read to complete unattended via live System One allow',
    );
    const readEvent = finished.delta.find((e) => e.type === 'agent.tool_use' && e.name === 'read');
    assert.ok(readEvent, 'read tool event occurred');
    assert.equal(readEvent.evaluated_permission, 'allow');
    assert.deepEqual(readEvent.evaluation, {
      type: 'auto',
      evaluated_permission: { type: 'allow' },
    });
    pass('live System One allowed read unattended in the same turn');

    // 7) Disable auto mode online -> capabilities reports unavailable
    const disabled = await apiJson(baseUrl, 'PUT', '/v1/config/permission', {
      expected_revision: 1,
      config: { auto_evaluation: { mode: 'disabled' } },
    });
    assert.equal(disabled.status, 200);
    assert.equal(disabled.json.capability.auto_mode, 'unavailable');
    pass('PUT /v1/config/permission mode=disabled transitions capability to unavailable');
  } finally {
    if (server) {
      await stopServer(server);
    }
    await systemOne.close();
    await upstream.close();
    fs.rmSync(DATA_DIR, { recursive: true, force: true });
  }
}

await main();
