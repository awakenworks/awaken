// AI SDK reconnect across two real `awaken` all-in-one processes sharing one
// PostgreSQL database, without a cross-Coordinator preview relay.
//
// Instance A admits and executes the Run; instance B is started only after A's
// pool holds the Run's answer inference, so B can neither claim the Run nor
// receive its live previews. A client that lost its stream on A reconnects on
// B. B must follow the Run through committed PostgreSQL truth alone.
//
// Cause/effect decision table. Causes: C1 the Run executes on A; C2 the client
// reconnects on B after the last committed message it holds; C3 B has no
// preview relay. Effects:
//   E1 B answers 200 with one UI Message Stream: `start`, the answer text
//      exactly once (synthesized from the committed Step), the committed
//      `finish` and `[DONE]`;
//   E2 the cut on A never cancels the Run (the gated inference is not aborted
//      and runs exactly once);
//   E3 after settlement B answers 204, and both instances serve the same
//      committed history.
// Rules: R1 C1+C2+C3 -> E1+E2; R2 settled -> E3.
//
// PostgreSQL fixture contract (same as awaken_reliability_testkit):
//   AWAKEN_TEST_DATABASE_URL=postgres://awaken@127.0.0.1:55432/awaken_test
//   AWAKEN_TEST_REQUIRE_POSTGRES=1  -> a missing fixture fails instead of skipping.
// The test creates its own database and drops it with FORCE afterwards.
//
// Run (from e2e/): node ai_sdk_reconnect_cross_node_postgres_e2e.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { startFakeAnthropic } from './fixtures/fake_anthropic_fixture.mjs';
import {
  availablePort,
  cleanupFixtureTree,
  createCrossProtocolApplicationThread,
  pass,
  runCleanupSteps,
  spawnProduction,
  stopServer,
  waitForPort,
} from './harness.mjs';
import { postgresQuery } from './postgres.mjs';

const WORKSPACE = `workspace_reconnect_${process.pid}`;
const AGENT = `reconnect-agent-${process.pid}`;
const MODEL = 'fake-haiku';
const FAKE_KEY = `sk-reconnect-${process.pid}`; // awaken-allow(secret):
const SEAL_KEY = '00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff';
const MARK = 'CROSS-NODE-RECONNECT';
const BOOT_TIMEOUT_MS = 120_000;

function postgresFixtureUrl() {
  const required = process.env.AWAKEN_TEST_REQUIRE_POSTGRES;
  if (required !== undefined && required !== '0' && required !== '1') {
    throw new Error('AWAKEN_TEST_REQUIRE_POSTGRES must be exactly 0 or 1');
  }
  const url = process.env.AWAKEN_TEST_DATABASE_URL?.trim();
  if (!url) {
    if (required === '1') {
      throw new Error('AWAKEN_TEST_REQUIRE_POSTGRES=1 but AWAKEN_TEST_DATABASE_URL is not configured');
    }
    return null;
  }
  return url;
}

function ownedDatabase(adminUrl) {
  const name = `awaken_reconnect_${process.pid}_${Date.now().toString(36)}`;
  postgresQuery({ url: adminUrl }, `CREATE DATABASE ${name};`);
  const url = new URL(adminUrl);
  url.pathname = `/${name}`;
  return {
    url: url.toString(),
    drop: () => postgresQuery({ url: adminUrl }, `DROP DATABASE IF EXISTS ${name} WITH (FORCE);`),
  };
}

function startInstance(name, directory, port, databaseUrl) {
  const server = spawnProduction(directory, port, {
    workspace: WORKSPACE,
    identityMode: 'no-login',
    controlSealKey: SEAL_KEY,
    fields: {
      expected_platform_workspace_id: WORKSPACE,
      dispatch_owner: `reconnect-${name}-${process.pid}`,
      dispatch_poll_interval_ms: 250,
    },
    databases: {
      runtime_database_url: databaseUrl,
      catalog_db: databaseUrl,
      credential_db: databaseUrl,
      config_db: databaseUrl,
      admin_db: databaseUrl,
      data_subject_db: databaseUrl,
      environment_db: databaseUrl,
      sessions_db: databaseUrl,
      captured_content_db: databaseUrl,
      resource_database_url: databaseUrl,
    },
    stderr: 'inherit',
  });
  return { server, base: `http://127.0.0.1:${port}` };
}

async function request(base, method, uri, body) {
  const response = await fetch(`${base}${uri}`, {
    method,
    headers: body === undefined ? {} : { 'content-type': 'application/json' },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await response.text();
  return { status: response.status, body: text ? JSON.parse(text) : null };
}

async function authorPublishedAgent(base, upstreamUrl) {
  let response = await request(base, 'POST', '/v1/config/provider-connections', {
    idempotency_key: `reconnect-provider-connection-${process.pid}`,
    workspace_id: WORKSPACE,
    provider_id: 'anthropic',
    display_name: 'reconnect provider',
    dialect: 'anthropic_messages',
    base_url: `${upstreamUrl}/v1/`,
    timeout_secs: 300,
    secret: FAKE_KEY,
  });
  assert.equal(response.status, 201, JSON.stringify(response.body));
  response = await request(base, 'PUT', `/v1/config/agents/${AGENT}`, {
    name: AGENT,
    model: { id: MODEL },
    system: 'AI SDK cross-node reconnect',
    max_steps: 4,
  });
  assert.equal(response.status, 200, JSON.stringify(response.body));
  response = await request(base, 'POST', `/v1/config/agents/${AGENT}/publish`);
  assert.equal(response.status, 200, JSON.stringify(response.body));
}

function withDeadline(promise, ms, label) {
  let timer;
  const expired = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`${label}: not settled in ${ms}ms`)), ms);
  });
  return Promise.race([promise, expired]).finally(() => clearTimeout(timer));
}

async function readFrames(body, until = () => false) {
  const reader = body.getReader();
  const decoder = new TextDecoder();
  const frames = [];
  let buffer = '';
  let done = false;
  for (;;) {
    const chunk = await reader.read();
    if (chunk.done) break;
    buffer += decoder.decode(chunk.value, { stream: true });
    let cut;
    while ((cut = buffer.indexOf('\n\n')) >= 0) {
      const line = buffer.slice(0, cut);
      buffer = buffer.slice(cut + 2);
      if (!line.startsWith('data: ')) continue;
      const data = line.slice('data: '.length);
      if (data === '[DONE]') { done = true; continue; }
      frames.push(JSON.parse(data));
    }
    if (until(frames)) return { frames, done, reader };
  }
  return { frames, done, reader };
}

const textOf = (frames) => frames.filter((frame) => frame.type === 'text-delta').map((frame) => frame.delta).join('');

async function history(base, thread) {
  const response = await fetch(`${base}/v1/ai-sdk/threads/${thread.threadId}/messages`, { headers: thread.headers });
  assert.equal(response.status, 200, await response.clone().text());
  return (await response.json()).items;
}

async function main() {
  const adminUrl = postgresFixtureUrl();
  if (!adminUrl) {
    console.error('SKIPPED PostgreSQL fixture: AWAKEN_TEST_DATABASE_URL is not configured');
    return;
  }
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-reconnect-'));
  const gate = { calls: 0, signals: [] };
  gate.arrived = new Promise((resolve) => { gate.arrive = resolve; });
  gate.released = new Promise((resolve) => { gate.release = resolve; });
  const upstream = await startFakeAnthropic(FAKE_KEY, {
    models: [MODEL],
    behavior: async (parsed, ordinal, signal) => {
      const observed = upstream.requests[ordinal - 1];
      const text = observed?.lastUserText ?? '';
      if (!text.includes(MARK) || observed?.memoryExtractor) return { text: 'auxiliary' };
      const toolResults = (parsed.messages ?? [])
        .flatMap((message) => (Array.isArray(message.content) ? message.content : []))
        .filter((block) => block.type === 'tool_result').length;
      if (toolResults === 0) {
        return { tool: { id: 'cross-node-glob', name: 'glob', input: { pattern: '*.txt' } } };
      }
      gate.calls += 1;
      gate.signals.push(signal);
      gate.arrive();
      await gate.released;
      return { text: 'cross-node answer' };
    },
  });
  const portA = await availablePort(Number(process.env.E2E_PORT));
  const portB = await availablePort(portA + 1);
  let database;
  let instanceA;
  let instanceB;
  const failures = [];
  try {
    database = ownedDatabase(adminUrl);
    instanceA = startInstance('a', path.join(root, 'a'), portA, database.url);
    await waitForPort(portA, BOOT_TIMEOUT_MS, instanceA.server);
    await authorPublishedAgent(instanceA.base, upstream.url);
    const thread = await createCrossProtocolApplicationThread(instanceA.base, AGENT);

    // C1: A admits and executes; cut the client's stream once step 1 shows.
    const cut = new AbortController();
    const submitted = await fetch(`${instanceA.base}/v1/ai-sdk/threads/${thread.threadId}/runs`, {
      method: 'POST',
      headers: { ...thread.headers, 'content-type': 'application/json' },
      body: JSON.stringify({
        messages: [{ id: 'u-cross-node', role: 'user', parts: [{ type: 'text', text: `${MARK} please` }] }],
      }),
      signal: cut.signal,
    });
    assert.equal(submitted.status, 200);
    const original = await withDeadline(
      readFrames(submitted.body, (frames) => frames.some((frame) => frame.type === 'tool-input-start')),
      60_000,
      'step 1 on instance A',
    );
    await withDeadline(gate.arrived, 60_000, 'the answer inference on instance A');
    cut.abort();
    await original.reader.cancel().catch(() => undefined);

    // B starts only now: A's pool already holds the Run.
    instanceB = startInstance('b', path.join(root, 'b'), portB, database.url);
    await waitForPort(portB, BOOT_TIMEOUT_MS, instanceB.server);
    const committed = await history(instanceB.base, thread);
    assert.ok(JSON.stringify(committed).includes('cross-node-glob'), 'step 1 is committed and visible on B');
    const cursor = committed.at(-1).id;

    // R1: reconnect on B.
    const resumed = await fetch(
      `${instanceB.base}/v1/ai-sdk/threads/${thread.threadId}/stream?after=${encodeURIComponent(cursor)}`,
      { headers: thread.headers },
    );
    assert.equal(resumed.status, 200, 'R1 B sees the Run A is executing');
    gate.release();
    const stream = await withDeadline(readFrames(resumed.body), 60_000, 'the reconnect stream on B');
    assert.equal(stream.frames[0]?.type, 'start', 'R1 starts with start');
    assert.equal(textOf(stream.frames), 'cross-node answer', 'R1 the committed answer arrives exactly once');
    assert.equal(stream.frames.at(-1)?.type, 'finish', 'R1 ends with the committed finish');
    assert.ok(stream.done, 'R1 ends with [DONE]');
    assert.equal(gate.calls, 1, 'E2 the answer inference ran exactly once');
    assert.equal(gate.signals[0].aborted, false, 'E2 the cut on A did not cancel the Run');
    pass('R1 a stream cut on A resumes on B from committed truth, without a preview relay');

    // R2: settled; both instances agree.
    const settledB = await history(instanceB.base, thread);
    const settledA = await history(instanceA.base, thread);
    assert.deepEqual(settledA, settledB, 'R2 both instances serve the same committed history');
    assert.equal(JSON.stringify(settledB).split('cross-node answer').length - 1, 1, 'R2 answer committed once');
    const idle = await fetch(
      `${instanceB.base}/v1/ai-sdk/threads/${thread.threadId}/stream?after=${encodeURIComponent(settledB.at(-1).id)}`,
      { headers: thread.headers },
    );
    assert.equal(idle.status, 204, 'R2 a settled Run has nothing to resume');
    pass('R2 after settlement B answers 204 and both instances agree');
    console.log('E2E PASS: AI SDK reconnect across two processes over one PostgreSQL database.');
  } catch (error) {
    failures.push(error);
  } finally {
    await runCleanupSteps([
      async () => { if (instanceB) await stopServer(instanceB.server); },
      async () => { if (instanceA) await stopServer(instanceA.server); },
      async () => upstream?.close(),
      async () => database?.drop(),
      async () => cleanupFixtureTree(root),
    ], failures);
  }
}

main().catch((error) => {
  const causes = error instanceof AggregateError ? error.errors : [];
  for (const cause of causes) console.error(`E2E FAIL cause: ${cause?.message ?? cause}`);
  console.error('E2E FAIL:', error);
  process.exitCode = 1;
});
