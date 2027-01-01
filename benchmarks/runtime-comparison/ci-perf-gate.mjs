/**
 * CI Performance & Concurrency Scalability Gate for `awaken all-in-one` (SQLite).
 *
 * Prevents silent regressions like:
 *  1. 500ms default-config polling floors (guards default `awaken.toml` sequential P50).
 *  2. Cold-start regressions (guards single-binary readyz startup time).
 *  3. SQLite write-lock / stale-ownership failures under concurrent session bursts.
 *  4. Worker pool serialization (guards warm multi-turn concurrency scalability).
 *
 * Usage:
 *   node benchmarks/runtime-comparison/ci-perf-gate.mjs
 */
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { execFileSync, spawn } from 'node:child_process';
import { setTimeout as delay } from 'node:timers/promises';
import { startMockLlmServer } from './mock-llm.mjs';
import { percentile } from './proc-metrics.mjs';
import {
  acquireBenchLock,
  checkEnvironmentConstraints,
  resolveAwakenBinary,
} from './bench-guard.mjs';

const AWAKEN_BIN = resolveAwakenBinary('awaken', 'AWAKEN_RELEASE_BIN');
const SANDBOX_BIN = resolveAwakenBinary('awaken-sandbox', 'AWAKEN_SANDBOX_BIN');
const MAX_COLD_START_MS = Number(process.env.GATE_MAX_COLD_START_MS || 200);
const MAX_SEQ_P50_MS = Number(process.env.GATE_MAX_SEQ_P50_MS || 150);
const MIN_WARM_QPS = Number(process.env.GATE_MIN_WARM_QPS || 25);
const MIN_NEW_BURST_QPS = Number(process.env.GATE_MIN_NEW_BURST_QPS || 12);

const MANAGED_HEADERS = {
  'content-type': 'application/json',
  'anthropic-beta': 'managed-agents-2026-04-01',
};

function allocPort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.unref();
    srv.on('error', reject);
    srv.listen(0, '127.0.0.1', () => {
      const { port } = srv.address();
      srv.close(() => resolve(port));
    });
  });
}

async function waitHttpOk(url, timeoutMs = 15_000) {
  const deadline = performance.now() + timeoutMs;
  while (performance.now() < deadline) {
    try {
      const r = await fetch(url, { signal: AbortSignal.timeout(1000) });
      if (r.ok) return true;
    } catch {}
    await delay(10);
  }
  return false;
}

async function runSessionTurn(baseUrl, envId, prompt, title) {
  const t0 = performance.now();
  const s = await (await fetch(`${baseUrl}/v1/sessions`, {
    method: 'POST',
    headers: MANAGED_HEADERS,
    body: JSON.stringify({ agent: 'bench-agent', environment_id: envId, title }),
  })).json();
  await fetch(`${baseUrl}/v1/sessions/${s.id}/events`, {
    method: 'POST',
    headers: MANAGED_HEADERS,
    body: JSON.stringify({ events: [{ type: 'user.message', content: [{ type: 'text', text: prompt }] }] }),
  });
  const sr = await fetch(`${baseUrl}/v1/sessions/${s.id}/events/stream`, {
    headers: { ...MANAGED_HEADERS, accept: 'text/event-stream' },
  });
  const rd = sr.body.getReader();
  const dec = new TextDecoder();
  let buf = '';
  let ok = false;
  try {
    while (true) {
      const { value, done } = await rd.read();
      if (done) break;
      buf += dec.decode(value, { stream: true });
      if (buf.includes('session.status_idle')) { ok = buf.includes('BENCH_OK'); break; }
      if (buf.includes('session.status_terminated')) break;
    }
  } finally {
    rd.cancel().catch(() => {});
  }
  return { ok, ms: performance.now() - t0, sessionId: s.id };
}

async function runWarmTurn(baseUrl, sessionId, expectedIdles, prompt) {
  const t0 = performance.now();
  await fetch(`${baseUrl}/v1/sessions/${sessionId}/events`, {
    method: 'POST',
    headers: MANAGED_HEADERS,
    body: JSON.stringify({ events: [{ type: 'user.message', content: [{ type: 'text', text: prompt }] }] }),
  });
  const sr = await fetch(`${baseUrl}/v1/sessions/${sessionId}/events/stream`, {
    headers: { ...MANAGED_HEADERS, accept: 'text/event-stream' },
  });
  const rd = sr.body.getReader();
  const dec = new TextDecoder();
  let buf = '';
  let ok = false;
  try {
    while (true) {
      const { value, done } = await rd.read();
      if (done) break;
      buf += dec.decode(value, { stream: true });
      if ((buf.match(/session\.status_idle/g) || []).length >= expectedIdles) {
        ok = buf.includes('BENCH_OK');
        break;
      }
      if (buf.includes('session.status_terminated')) break;
    }
  } finally {
    rd.cancel().catch(() => {});
  }
  return { ok, ms: performance.now() - t0 };
}

async function runOnce() {
  const fix = path.join(os.tmpdir(), `ci-gate-fix-${process.pid}.txt`);
  fs.writeFileSync(fix, 'Policy STAY-180: max USD 180/night.\n');
  const mock = await startMockLlmServer({ port: 0, firstTokenMs: 0, fixturePath: fix });
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-ci-gate-'));
  const binDir = path.join(tmp, 'bin');
  const dataDir = path.join(tmp, 'data');
  fs.mkdirSync(binDir, { recursive: true });
  fs.mkdirSync(dataDir, { recursive: true });
  fs.symlinkSync(AWAKEN_BIN, path.join(binDir, 'awaken'));
  if (fs.existsSync(SANDBOX_BIN)) fs.symlinkSync(SANDBOX_BIN, path.join(binDir, 'awaken-sandbox'));

  const env = { ...process.env, PATH: `${binDir}:${process.env.PATH}` };
  for (const k of ['DEEPSEEK_API_KEY', 'OPENAI_API_KEY', 'ANTHROPIC_API_KEY', 'GEMINI_API_KEY', 'GOOGLE_API_KEY']) delete env[k];

  let srv = null;
  try {
    const port = await allocPort();
    const cfg = path.join(tmp, 'awaken.toml');
    fs.writeFileSync(cfg, [
      'mode = "local"',
      'role = "all-in-one"',
      `bind = "127.0.0.1:${port}"`,
      'no_browser = true',
      'identity_mode = "no-login"',
      `data_dir = "${dataDir}"`,
      'sandbox_tier = "local"',
      'acp_clis = []',
    ].join('\n') + '\n');

    execFileSync(path.join(binDir, 'awaken'), [
      'database', 'migrate', '--config', cfg,
      '--initialize-installation', '--initialization-reference', 'ci-gate',
    ], { env, stdio: 'pipe' });

    // Gate 1: Cold start to /readyz (default awaken.toml)
    const tBoot = performance.now();
    srv = spawn(path.join(binDir, 'awaken'), ['all-in-one', '--config', cfg, '--no-browser'], { env, stdio: 'ignore' });
    const baseUrl = `http://127.0.0.1:${port}`;
    if (!(await waitHttpOk(`${baseUrl}/readyz`))) throw new Error('awaken failed /readyz');
    const coldMs = Number((performance.now() - tBoot).toFixed(1));

    const ws = await (await fetch(`${baseUrl}/v1/config/workspace-context`)).json();
    await fetch(`${baseUrl}/v1/config/provider-connections`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        idempotency_key: 'ci-gate-conn',
        workspace_id: ws.workspace_id,
        provider_id: 'anthropic',
        display_name: 'CI Mock',
        dialect: 'anthropic_messages',
        base_url: mock.baseUrl,
        timeout_secs: 30,
        secret: 'ci-key',
      }),
    });
    await fetch(`${baseUrl}/v1/config/agents/bench-agent`, {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        id: 'bench-agent', name: 'CI Gate Agent', description: 'CI perf gate',
        model: { id: 'bench-model' }, system: 'Verify STAY-180 with read',
        tools: [{
          type: 'agent_toolset_20260401',
          default_config: { enabled: false, permission_policy: { type: 'always_allow' } },
          configs: [{ name: 'read', enabled: true, permission_policy: { type: 'always_allow' } }],
        }],
        mcp_servers: [], skills: [], max_steps: 4, plugins: [], plugin_config: {},
        context_policy: { kind: 'keep_all' },
      }),
    });
    await fetch(`${baseUrl}/v1/config/agents/bench-agent/publish`, { method: 'POST' });
    const envId = (await (await fetch(`${baseUrl}/v1/environments`, { headers: MANAGED_HEADERS })).json()).data[0].id;

    // Warmup 2 runs
    for (let w = 0; w < 2; w += 1) {
      const r = await runSessionTurn(baseUrl, envId, 'Warmup STAY-180 USD 210', `w-${w}`);
      if (!r.ok) throw new Error('Warmup failed');
    }

    // Gate 2: Default-config sequential P50 latency (guards against 500ms polling regression)
    const seqLats = [];
    for (let i = 0; i < 10; i += 1) {
      const r = await runSessionTurn(baseUrl, envId, `Seq STAY-180 USD 210 #${i}`, `seq-${i}`);
      if (!r.ok) throw new Error(`Sequential turn ${i} failed`);
      seqLats.push(r.ms);
    }
    const seqP50 = percentile(seqLats, 50);

    // Gate 3: C=30 new-session concurrent burst (100% success + sharded SQLite DB file bound)
    const burstT0 = performance.now();
    const burst = await Promise.all(
      Array.from({ length: 30 }, (_, i) => runSessionTurn(baseUrl, envId, `Burst STAY-180 USD 210 #${i}`, `b-${i}`)),
    );
    const burstMs = performance.now() - burstT0;
    const burstOk = burst.filter((r) => r.ok);
    const burstQps = Number(((burstOk.length / burstMs) * 1000).toFixed(2));

    // Gate 4: C=20 warm multi-turn steady-state scalability (20x3 = 60 turns)
    const warmIds = burstOk.slice(0, 20).map((r) => r.sessionId);
    const warmT0 = performance.now();
    const warmRes = (await Promise.all(
      warmIds.map(async (sid, i) => {
        const list = [];
        for (let r = 0; r < 3; r += 1) {
          list.push(await runWarmTurn(baseUrl, sid, r + 2, `Warm STAY-180 USD 210 #${i}-${r}`));
        }
        return list;
      }),
    )).flat();
    const warmMs = performance.now() - warmT0;
    const warmOk = warmRes.filter((r) => r.ok);
    const warmQps = Number(((warmOk.length / warmMs) * 1000).toFixed(2));

    // Gate 5: Verify sharded SQLite commit layout (<= 8 commit-shard-*.db files across 42 sessions)
    const walkFiles = (dir) => {
      const out = [];
      for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
        const p = path.join(dir, ent.name);
        if (ent.isDirectory()) out.push(...walkFiles(p));
        else out.push(ent.name);
      }
      return out;
    };
    const shardFiles = walkFiles(dataDir).filter((f) => f.startsWith('commit-shard-') && f.endsWith('.db'));

    // Gate 6: Real SIGKILL crash durability + zero orphan sandbox processes
    const sampleIds = burstOk.slice(0, 10).map((r) => r.sessionId);
    srv.kill('SIGKILL');
    await delay(150);
    const recT0 = performance.now();
    srv = spawn(path.join(binDir, 'awaken'), ['all-in-one', '--config', cfg, '--no-browser'], { env, stdio: 'ignore' });
    if (!(await waitHttpOk(`${baseUrl}/readyz`))) throw new Error('awaken failed /readyz after SIGKILL');
    const recoveryMs = Number((performance.now() - recT0).toFixed(1));
    let survived = 0;
    for (const sid of sampleIds) {
      const r = await fetch(`${baseUrl}/v1/sessions/${sid}`, { headers: MANAGED_HEADERS });
      if (r.ok) survived += 1;
    }

    // Gate 7: Verify zero orphan awaken-sandbox children remain for this test data_dir
    let orphanSandboxes = 0;
    for (const entry of fs.readdirSync('/proc')) {
      if (!/^\d+$/.test(entry)) continue;
      try {
        const cmd = fs.readFileSync(`/proc/${entry}/cmdline`, 'utf8');
        if (cmd.includes('awaken-sandbox') && cmd.includes(dataDir)) orphanSandboxes += 1;
      } catch {}
    }

    const summary = {
      coldMs,
      seqP50,
      burstOk: `${burstOk.length}/30`,
      burstQps,
      warmOk: `${warmOk.length}/60`,
      warmQps,
      shardFileCount: shardFiles.length,
      sigkillRecoveryMs: recoveryMs,
      sigkillSurvived: `${survived}/${sampleIds.length}`,
      orphanSandboxes,
    };
    console.log('[CI-PERF-GATE]', JSON.stringify(summary));

    const correctnessFailures = [];
    if (burstOk.length !== 30) correctnessFailures.push(`burstOk ${burstOk.length}/30 != 30/30`);
    if (warmOk.length !== 60) correctnessFailures.push(`warmOk ${warmOk.length}/60 != 60/60`);
    if (shardFiles.length === 0 || shardFiles.length > 8) correctnessFailures.push(`shardFileCount ${shardFiles.length} out of [1..8]`);
    if (survived !== sampleIds.length) correctnessFailures.push(`sigkillSurvived ${survived}/${sampleIds.length}`);
    if (orphanSandboxes > 0) correctnessFailures.push(`orphanSandboxes ${orphanSandboxes} > 0`);

    const perfFailures = [];
    if (coldMs > MAX_COLD_START_MS) perfFailures.push(`coldMs ${coldMs} > ${MAX_COLD_START_MS}`);
    if (seqP50 > MAX_SEQ_P50_MS) perfFailures.push(`seqP50 ${seqP50} > ${MAX_SEQ_P50_MS}`);
    if (burstQps < MIN_NEW_BURST_QPS) perfFailures.push(`burstQps ${burstQps} < ${MIN_NEW_BURST_QPS}`);
    if (warmQps < MIN_WARM_QPS) perfFailures.push(`warmQps ${warmQps} < ${MIN_WARM_QPS}`);
    if (recoveryMs > 500) perfFailures.push(`sigkillRecoveryMs ${recoveryMs} > 500`);

    return { summary, correctnessFailures, perfFailures };
  } finally {
    if (srv && srv.exitCode === null) srv.kill('SIGTERM');
    await mock.close();
    fs.rmSync(tmp, { recursive: true, force: true });
    fs.rmSync(fix, { force: true });
  }
}

async function main() {
  const lock = await acquireBenchLock();
  try {
    const envAudit = await checkEnvironmentConstraints({ waitQuietSec: Number(process.env.GATE_WAIT_QUIET_SEC || 5) });
    console.log('[CI-PERF-GATE ENV]', JSON.stringify({ quiet: envAudit.quiet, warnings: envAudit.warnings, cores: envAudit.environment.cpuCores, loadavg: envAudit.environment.loadavg, nofile: envAudit.environment.nofileLimit }));
    const maxAttempts = Number(process.env.GATE_PERF_RETRY_ATTEMPTS || 2);
    for (let attempt = 1; attempt <= maxAttempts; attempt += 1) {
      const { correctnessFailures, perfFailures } = await runOnce();
      if (correctnessFailures.length > 0) {
        console.error('[CI-PERF-GATE FAILED · CORRECTNESS]:', correctnessFailures.join('; '));
        process.exit(1);
      }
      if (perfFailures.length === 0) {
        console.log('[CI-PERF-GATE PASSED] All latency, concurrency scalability, SQLite sharding & SIGKILL chaos gates met.');
        return;
      }
      if (attempt < maxAttempts) {
        console.warn(`[CI-PERF-GATE] Attempt ${attempt}/${maxAttempts} hit perf jitter (${perfFailures.join('; ')}); cooling down 1s and retrying...`);
        await delay(1000);
        continue;
      }
      console.error('[CI-PERF-GATE FAILED · PERF]:', perfFailures.join('; '));
      process.exit(1);
    }
  } finally {
    lock.release();
  }
}

main().catch((err) => {
  console.error('CI_PERF_GATE_ERROR:', err);
  process.exit(1);
});
