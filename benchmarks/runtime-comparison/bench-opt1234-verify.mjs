#!/usr/bin/env node
/**
 * Post-Optimization (#1 + #2 + #3 + #4) Verification & Soak Benchmark:
 *   - Layer 2: Awaken All-in-One (8-Shard SQLite + P0-2 + #1/#2/#3) + 120-turn Soak Leak Check
 *   - Layer 3a: Awaken (+Warm Bubblewrap Pool + Idle Reap + #1/#2/#3/#4) + Zero-Orphan Check
 *   - Layer 3b: Awaken (+Docker Cold & +Docker WarmPool) + Zero-Orphan Container Check
 */
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import http from 'node:http';
import net from 'node:net';
import { spawn, execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { performance } from 'node:perf_hooks';
import { setTimeout as delay } from 'node:timers/promises';

import { startMockLlmServer } from './mock-llm.mjs';
import {
  measureProcessTreeMemory,
  createMemorySampler,
  percentile,
  summarizeLatencies,
} from './proc-metrics.mjs';
import { resolveAwakenBinary } from './bench-guard.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const AWAKEN_BIN = resolveAwakenBinary('awaken', 'AWAKEN_RELEASE_BIN');
const SANDBOX_BIN = resolveAwakenBinary('awaken-sandbox', 'AWAKEN_SANDBOX_BIN');
const MANAGED_HEADERS = {
  'content-type': 'application/json',
  'anthropic-beta': 'managed-agents-2026-04-01',
};

function cleanEnv(extra = {}) {
  const e = { ...process.env };
  for (const k of Object.keys(e)) {
    if (/(API_KEY|AUTH_TOKEN|ACCESS_TOKEN|SECRET|SESSION_TOKEN|PROXY|proxy)/.test(k)) delete e[k];
  }
  return { ...e, NO_PROXY: '127.0.0.1,localhost', no_proxy: '127.0.0.1,localhost', ...extra };
}

async function allocPort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.listen(0, '127.0.0.1', () => {
      const p = s.address().port;
      s.close(() => resolve(p));
    });
    s.on('error', reject);
  });
}

async function waitHttpOk(url, timeoutMs = 20_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const r = await fetch(url, { signal: AbortSignal.timeout(1000) });
      if (r.ok) return true;
    } catch {}
    await delay(25);
  }
  return false;
}

async function stopChild(child) {
  if (!child || child.exitCode !== null) return;
  child.kill('SIGTERM');
  const t0 = Date.now();
  while (child.exitCode === null && Date.now() - t0 < 5000) await delay(50);
  if (child.exitCode === null) child.kill('SIGKILL');
}

function countOpenFds(pid) {
  try {
    return fs.readdirSync(`/proc/${pid}/fd`).length;
  } catch {
    return -1;
  }
}

function countChildPids(pid) {
  try {
    const out = execFileSync('pgrep', ['-P', String(pid)], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] });
    return out.trim().split('\n').filter(Boolean).length;
  } catch {
    return 0;
  }
}

function totalWalBytes(dataDir) {
  let bytes = 0;
  const walk = (d) => {
    for (const ent of fs.readdirSync(d, { withFileTypes: true })) {
      const full = path.join(d, ent.name);
      if (ent.isDirectory()) walk(full);
      else if (ent.name.endsWith('-wal')) {
        try { bytes += fs.statSync(full).size; } catch {}
      }
    }
  };
  try { walk(dataDir); } catch {}
  return bytes;
}

function listAwakenDockerContainers() {
  try {
    const out = execFileSync('docker', ['ps', '-a', '--filter', 'label=awaken.sandbox', '--format', '{{.ID}}'], {
      encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'],
    });
    return out.trim().split('\n').filter(Boolean);
  } catch {
    return [];
  }
}

async function startMockLlm() {
  const server = http.createServer((req, res) => {
    const chunks = [];
    req.on('data', (c) => chunks.push(c));
    req.on('end', () => {
      const raw = Buffer.concat(chunks).toString('utf8');
      let body = {};
      try { body = JSON.parse(raw); } catch {}
      const msgs = Array.isArray(body.messages) ? body.messages : [];
      const hasToolResult = msgs.some((m) =>
        m.role === 'tool' || (Array.isArray(m.content) && m.content.some((b) => b?.type === 'tool_result'))
      );
      if (req.url?.includes('/v1/messages')) {
        const wantTool = Array.isArray(body.tools) && body.tools.length > 0 && !hasToolResult;
        const toolName = body.tools?.[0]?.name || 'read';
        const content = wantTool
          ? [{ type: 'tool_use', id: 'toolu_1', name: toolName, input: toolName === 'read' ? { file_path: '/etc/hostname' } : { booking_id: 'STAY-180' } }]
          : [{ type: 'text', text: 'Verified STAY-180: total USD 210.' }];
        const stop_reason = wantTool ? 'tool_use' : 'end_turn';
        const payload = { id: 'msg_1', type: 'message', role: 'assistant', model: body.model || 'bench-model', content, stop_reason, usage: { input_tokens: 40, output_tokens: 18 } };
        if (body.stream) {
          res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache' });
          const emit = (ev, d) => res.write(`event: ${ev}\ndata: ${JSON.stringify(d)}\n\n`);
          emit('message_start', { type: 'message_start', message: { ...payload, content: [], stop_reason: null } });
          if (wantTool) {
            emit('content_block_start', { type: 'content_block_start', index: 0, content_block: { type: 'tool_use', id: 'toolu_1', name: toolName, input: {} } });
            emit('content_block_delta', { type: 'content_block_delta', index: 0, delta: { type: 'input_json_delta', partial_json: JSON.stringify(content[0].input) } });
          } else {
            emit('content_block_start', { type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } });
            emit('content_block_delta', { type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: content[0].text } });
          }
          emit('content_block_stop', { type: 'content_block_stop', index: 0 });
          emit('message_delta', { type: 'message_delta', delta: { stop_reason }, usage: { output_tokens: 18 } });
          emit('message_stop', { type: 'message_stop' });
          res.end();
        } else {
          res.writeHead(200, { 'content-type': 'application/json' });
          res.end(JSON.stringify(payload));
        }
        return;
      }
      res.writeHead(404);
      res.end('not found');
    });
  });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  return {
    baseUrl: `http://127.0.0.1:${server.address().port}`,
    close: () => new Promise((r) => server.close(r)),
  };
}

async function benchAwakenL2(mock) {
  console.log('\n[L2] Awaken All-in-One (8-Shard SQLite + P0-2 + #1/#2/#3) + Soak Leak Check...');
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'opt-l2-awaken-'));
  const dataDir = path.join(tmp, 'data');
  fs.mkdirSync(dataDir, { recursive: true });
  const writeCfg = (p) => {
    const c = path.join(tmp, `awaken-${p}.toml`);
    fs.writeFileSync(c, [
      'mode = "local"', 'role = "all-in-one"', `bind = "127.0.0.1:${p}"`,
      'no_browser = true', 'identity_mode = "no-login"', `data_dir = "${dataDir}"`,
      'sandbox_tier = "local"', 'acp_clis = []',
    ].join('\n') + '\n');
    return c;
  };
  const initCfg = writeCfg(await allocPort());
  execFileSync(AWAKEN_BIN, ['database', 'migrate', '--config', initCfg, '--initialize-installation', '--initialization-reference', 'opt-l2'], { env: cleanEnv(), stdio: 'pipe' });

  const coldMs = [];
  for (let i = 0; i < 3; i += 1) {
    const p = await allocPort();
    const c = writeCfg(p);
    const t0 = performance.now();
    const child = spawn(AWAKEN_BIN, ['all-in-one', '--config', c, '--no-browser'], { env: cleanEnv(), stdio: 'ignore' });
    if (!(await waitHttpOk(`http://127.0.0.1:${p}/readyz`))) throw new Error('Awaken L2 cold failed');
    coldMs.push(Number((performance.now() - t0).toFixed(1)));
    await stopChild(child);
    await delay(100);
  }

  const port = await allocPort();
  const cfg = writeCfg(port);
  let srv = spawn(AWAKEN_BIN, ['all-in-one', '--config', cfg, '--no-browser'], { env: cleanEnv(), stdio: 'ignore' });
  const baseUrl = `http://127.0.0.1:${port}`;
  if (!(await waitHttpOk(`${baseUrl}/readyz`))) throw new Error('Awaken L2 start failed');
  await delay(600);
  const idle = measureProcessTreeMemory(srv.pid);

  const ws = await (await fetch(`${baseUrl}/v1/config/workspace-context`)).json();
  await fetch(`${baseUrl}/v1/config/provider-connections`, {
    method: 'POST', headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ idempotency_key: 'l2-c1', workspace_id: ws.workspace_id, provider_id: 'anthropic', display_name: 'Mock', dialect: 'anthropic_messages', base_url: mock.baseUrl, timeout_secs: 30, secret: 'k' }),
  });
  await fetch(`${baseUrl}/v1/config/agents/bench-agent`, {
    method: 'PUT', headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      id: 'bench-agent', name: 'Bench', description: 'L2', model: { id: 'bench-model' },
      system: 'Verify STAY-180.', tools: [], mcp_servers: [], skills: [], max_steps: 4,
      plugins: [], plugin_config: {}, context_policy: { kind: 'keep_all' },
    }),
  });
  await fetch(`${baseUrl}/v1/config/agents/bench-agent/publish`, { method: 'POST' });
  const envId = (await (await fetch(`${baseUrl}/v1/environments`, { headers: MANAGED_HEADERS })).json()).data[0].id;

  const createSession = async (title) => (await (await fetch(`${baseUrl}/v1/sessions`, {
    method: 'POST', headers: MANAGED_HEADERS, body: JSON.stringify({ agent: 'bench-agent', environment_id: envId, title }),
  })).json()).id;

  const runTurn = async (sid, text) => {
    const t0 = performance.now();
    await fetch(`${baseUrl}/v1/sessions/${sid}/events`, {
      method: 'POST', headers: MANAGED_HEADERS,
      body: JSON.stringify({ events: [{ type: 'user.message', content: [{ type: 'text', text }] }] }),
    });
    const sr = await fetch(`${baseUrl}/v1/sessions/${sid}/events/stream`, { headers: { ...MANAGED_HEADERS, accept: 'text/event-stream' } });
    const rd = sr.body.getReader(); const dec = new TextDecoder(); let buf = ''; let ok = false;
    try {
      while (true) {
        const { value, done } = await rd.read(); if (done) break;
        buf += dec.decode(value, { stream: true });
        if (buf.includes('session.status_idle')) { ok = buf.includes('STAY-180'); break; }
      }
    } finally { try { rd.cancel(); } catch {} }
    return { ok, ms: performance.now() - t0 };
  };

  const runFresh = async (tag) => {
    const t0 = performance.now();
    const sid = await createSession(tag);
    const r = await runTurn(sid, `Audit STAY-180 USD 210 ${tag}`);
    return { ok: r.ok, ms: performance.now() - t0, sid };
  };

  await runFresh('warmup');
  const seq = [];
  for (let i = 0; i < 10; i += 1) seq.push(await runFresh(`seq-${i}`));
  const seqStats = summarizeLatencies(seq.map((x) => x.ms));

  const conc = {};
  for (const w of [10, 30]) {
    const sampler = createMemorySampler(srv.pid, 50);
    const t0 = performance.now();
    const res = await Promise.all(Array.from({ length: w }, (_, i) => runFresh(`c${w}-${i}`)));
    const wall = (performance.now() - t0) / 1000;
    const mem = sampler.stop();
    conc[`c${w}`] = {
      ok: `${res.filter((x) => x.ok).length}/${w}`,
      qps: Number((res.filter((x) => x.ok).length / wall).toFixed(1)),
      p50Ms: Number(percentile(res.map((x) => x.ms), 50).toFixed(1)),
      peakRssMb: mem.peakRssMb,
    };
  }

  const warmIds = await Promise.all(Array.from({ length: 20 }, (_, i) => createSession(`warm-${i}`)));
  const samplerW = createMemorySampler(srv.pid, 50);
  const tw0 = performance.now();
  const wRes = await Promise.all(warmIds.map(async (sid) => {
    let ok = 0;
    for (let t = 0; t < 3; t += 1) {
      const r = await runTurn(sid, `Audit STAY-180 USD 210 t-${t}`);
      if (r.ok) ok += 1;
    }
    return ok;
  }));
  const warmWall = (performance.now() - tw0) / 1000;
  const warmMem = samplerW.stop();
  const warmOk = wRes.reduce((a, b) => a + b, 0);

  // 120-turn Soak Leak Check (6 rounds x 20 concurrent warm turns)
  const soakSamples = [];
  for (let round = 1; round <= 6; round += 1) {
    await Promise.all(warmIds.map((sid) => runTurn(sid, `Soak STAY-180 r-${round}`)));
    if (round === 1 || round === 3 || round === 6) {
      soakSamples.push({
        turns: round * 20,
        rssMb: measureProcessTreeMemory(srv.pid).rssMb,
        openFds: countOpenFds(srv.pid),
        childPids: countChildPids(srv.pid),
        walKb: Number((totalWalBytes(dataDir) / 1024).toFixed(1)),
      });
    }
  }

  // SIGKILL durability check
  const survIds = warmIds.slice(0, 10);
  srv.kill('SIGKILL');
  await delay(200);
  const tr0 = performance.now();
  srv = spawn(AWAKEN_BIN, ['all-in-one', '--config', cfg, '--no-browser'], { env: cleanEnv(), stdio: 'ignore' });
  if (!(await waitHttpOk(`${baseUrl}/readyz`))) throw new Error('Awaken SIGKILL recovery failed');
  const recoveryMs = Number((performance.now() - tr0).toFixed(1));
  let survived = 0;
  for (const sid of survIds) {
    const r = await fetch(`${baseUrl}/v1/sessions/${sid}`, { headers: MANAGED_HEADERS });
    if (r.ok) survived += 1;
  }

  await stopChild(srv);
  fs.rmSync(tmp, { recursive: true, force: true });
  return {
    name: 'Awaken All-in-One (8-Shard SQLite + P0-2 + Opt #1/#2/#3)',
    coldStartP50Ms: Number(percentile(coldMs, 50).toFixed(1)),
    idleRssMb: idle.rssMb,
    seqOk: `${seq.filter((x) => x.ok).length}/${seq.length}`,
    seqP50Ms: seqStats.p50Ms,
    seqP99Ms: seqStats.p99Ms,
    concurrency: conc,
    warm20x3: { ok: `${warmOk}/60`, qps: Number((warmOk / warmWall).toFixed(1)), peakRssMb: warmMem.peakRssMb },
    soakLeakCheck: soakSamples,
    sigkill: { recoveryMs, survived: `${survived}/10` },
  };
}

async function benchAwakenSandboxL3(mock, { name, sandboxTier = 'namespace', extraToml = [], concLevels = [10, 25], seqCount = 8, waitWarmMs = 0, idleCheckMs = 0 }) {
  console.log(`\n[L3] ${name}...`);
  const beforeDocker = sandboxTier === 'docker' ? new Set(listAwakenDockerContainers()) : null;
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'opt-l3-awaken-'));
  const binDir = path.join(tmp, 'bin');
  const dataDir = path.join(tmp, 'data');
  fs.mkdirSync(binDir, { recursive: true });
  fs.mkdirSync(dataDir, { recursive: true });
  fs.symlinkSync(AWAKEN_BIN, path.join(binDir, 'awaken'));
  fs.symlinkSync(SANDBOX_BIN, path.join(binDir, 'awaken-sandbox'));
  const env = cleanEnv({ PATH: `${binDir}:${process.env.PATH}` });
  const writeCfg = (p) => {
    const c = path.join(tmp, `awaken-${p}.toml`);
    fs.writeFileSync(c, [
      'mode = "local"', 'role = "all-in-one"', `bind = "127.0.0.1:${p}"`,
      'no_browser = true', 'identity_mode = "no-login"', `data_dir = "${dataDir}"`,
      `sandbox_tier = "${sandboxTier}"`, 'acp_clis = []', ...extraToml,
    ].join('\n') + '\n');
    return c;
  };
  const initCfg = writeCfg(await allocPort());
  execFileSync(path.join(binDir, 'awaken'), ['database', 'migrate', '--config', initCfg, '--initialize-installation', '--initialization-reference', 'opt-l3'], { env, stdio: 'pipe' });

  const port = await allocPort();
  const cfg = writeCfg(port);
  const tStart = performance.now();
  const srv = spawn(path.join(binDir, 'awaken'), ['all-in-one', '--config', cfg, '--no-browser'], { env, stdio: 'ignore' });
  const baseUrl = `http://127.0.0.1:${port}`;
  if (!(await waitHttpOk(`${baseUrl}/readyz`, 30_000))) throw new Error(`${name} start failed`);
  const coldStartMs = Number((performance.now() - tStart).toFixed(1));
  await delay(600 + waitWarmMs);
  const idle = measureProcessTreeMemory(srv.pid);

  const ws = await (await fetch(`${baseUrl}/v1/config/workspace-context`)).json();
  await fetch(`${baseUrl}/v1/config/provider-connections`, {
    method: 'POST', headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ idempotency_key: 'l3-c1', workspace_id: ws.workspace_id, provider_id: 'anthropic', display_name: 'Mock', dialect: 'anthropic_messages', base_url: mock.baseUrl, timeout_secs: 30, secret: 'k' }),
  });
  await fetch(`${baseUrl}/v1/config/agents/bench-agent`, {
    method: 'PUT', headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      id: 'bench-agent', name: 'Bench', description: 'L3', model: { id: 'bench-model' },
      system: 'Verify STAY-180 using read.',
      tools: [{ type: 'agent_toolset_20260401', default_config: { enabled: false, permission_policy: { type: 'always_allow' } }, configs: [{ name: 'read', enabled: true, permission_policy: { type: 'always_allow' } }] }],
      mcp_servers: [], skills: [], max_steps: 4, plugins: [], plugin_config: {}, context_policy: { kind: 'keep_all' },
    }),
  });
  await fetch(`${baseUrl}/v1/config/agents/bench-agent/publish`, { method: 'POST' });
  const envId = (await (await fetch(`${baseUrl}/v1/environments`, { headers: MANAGED_HEADERS })).json()).data[0].id;

  const runFresh = async (tag) => {
    const t0 = performance.now();
    const s = await (await fetch(`${baseUrl}/v1/sessions`, {
      method: 'POST', headers: MANAGED_HEADERS, body: JSON.stringify({ agent: 'bench-agent', environment_id: envId, title: tag }),
    })).json();
    await fetch(`${baseUrl}/v1/sessions/${s.id}/events`, {
      method: 'POST', headers: MANAGED_HEADERS,
      body: JSON.stringify({ events: [{ type: 'user.message', content: [{ type: 'text', text: `Audit STAY-180 USD 210 ${tag}` }] }] }),
    });
    const sr = await fetch(`${baseUrl}/v1/sessions/${s.id}/events/stream`, { headers: { ...MANAGED_HEADERS, accept: 'text/event-stream' } });
    const rd = sr.body.getReader(); const dec = new TextDecoder(); let buf = ''; let ok = false;
    try {
      while (true) {
        const { value, done } = await rd.read(); if (done) break;
        buf += dec.decode(value, { stream: true });
        if (buf.includes('session.status_idle')) { ok = buf.includes('STAY-180'); break; }
      }
    } finally { try { rd.cancel(); } catch {} }
    return { ok, ms: performance.now() - t0 };
  };

  // Warmup 1 session (triggers auto-warm pool population for that shape)
  await runFresh('warmup');
  if (waitWarmMs > 0) await delay(waitWarmMs);

  const seq = [];
  for (let i = 0; i < seqCount; i += 1) seq.push(await runFresh(`seq-${i}`));
  const seqStats = summarizeLatencies(seq.map((x) => x.ms));

  const conc = {};
  for (const w of concLevels) {
    const sampler = createMemorySampler(srv.pid, 50);
    const t0 = performance.now();
    const res = await Promise.all(Array.from({ length: w }, (_, i) => runFresh(`c${w}-${i}`)));
    const wall = (performance.now() - t0) / 1000;
    const mem = sampler.stop();
    conc[`c${w}`] = {
      ok: `${res.filter((x) => x.ok).length}/${w}`,
      qps: Number((res.filter((x) => x.ok).length / wall).toFixed(1)),
      p50Ms: Number(percentile(res.map((x) => x.ms), 50).toFixed(1)),
      peakRssMb: mem.peakRssMb,
    };
  }

  let idleReap = null;
  if (idleCheckMs > 0) {
    const before = measureProcessTreeMemory(srv.pid);
    await delay(idleCheckMs);
    const after = measureProcessTreeMemory(srv.pid);
    idleReap = {
      beforeRssMb: before.rssMb,
      afterRssMb: after.rssMb,
      reclaimedMb: Number((before.rssMb - after.rssMb).toFixed(1)),
    };
  }

  await stopChild(srv);
  await delay(500);

  let orphanDockerContainers = 0;
  if (beforeDocker) {
    const afterDocker = listAwakenDockerContainers();
    orphanDockerContainers = afterDocker.filter((id) => !beforeDocker.has(id)).length;
  }

  fs.rmSync(tmp, { recursive: true, force: true });
  return {
    name,
    sandboxTier,
    coldStartMs,
    idleRssMb: idle.rssMb,
    seqOk: `${seq.filter((x) => x.ok).length}/${seq.length}`,
    seqP50Ms: seqStats.p50Ms,
    seqP99Ms: seqStats.p99Ms,
    concurrency: conc,
    idleReap,
    orphanDockerContainers: beforeDocker ? orphanDockerContainers : undefined,
  };
}

async function main() {
  const mock = await startMockLlmServer();
  const out = { generatedAt: new Date().toISOString(), hostLoad: os.loadavg(), results: {} };
  try {
    out.results.l2 = await benchAwakenL2(mock);
    console.log(JSON.stringify(out.results.l2, null, 2));

    out.results.l3BwrapWarm = await benchAwakenSandboxL3(mock, {
      name: 'Awaken (+Warm Bubblewrap Pool + Idle Reap + Opt #1/#2/#3/#4)',
      sandboxTier: 'namespace',
      extraToml: ['sandbox_warm_pool_size = 8', 'sandbox_warm_pool_total_size = 16', 'sandbox_warm_pool_idle_ttl_secs = 30', 'container_hand_idle_secs = 3'],
      concLevels: [10, 25],
      seqCount: 8,
      waitWarmMs: 500,
      idleCheckMs: 4000,
    });
    console.log(JSON.stringify(out.results.l3BwrapWarm, null, 2));

    if (process.env.BENCH_DOCKER === '1') {
      try {
        out.results.l3DockerCold = await benchAwakenSandboxL3(mock, {
          name: 'Awaken (+Docker Sandbox Cold · awaken-sandbox:local)',
          sandboxTier: 'docker',
          extraToml: ['container_image = "awaken-sandbox:local"', 'sandbox_warm_pool_size = 0', 'container_hand_idle_secs = 5'],
          concLevels: [4],
          seqCount: 4,
          waitWarmMs: 0,
          idleCheckMs: 0,
        });
        console.log(JSON.stringify(out.results.l3DockerCold, null, 2));

        out.results.l3DockerWarm = await benchAwakenSandboxL3(mock, {
          name: 'Awaken (+Docker Sandbox WarmPool=4 · awaken-sandbox:local)',
          sandboxTier: 'docker',
          extraToml: ['container_image = "awaken-sandbox:local"', 'sandbox_warm_pool_size = 4', 'sandbox_warm_pool_total_size = 8', 'container_hand_idle_secs = 5'],
          concLevels: [4],
          seqCount: 4,
          waitWarmMs: 2500,
          idleCheckMs: 0,
        });
        console.log(JSON.stringify(out.results.l3DockerWarm, null, 2));
      } catch (err) {
        out.results.l3DockerError = String(err);
        console.error('[L3 Docker] failed:', err);
      }
    }

    const outPath = path.join(__dirname, 'opt1234-results.json');
    fs.writeFileSync(outPath, JSON.stringify(out, null, 2) + '\n');
    console.log(`\nSaved to ${outPath}`);
  } finally {
    await mock.close();
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
