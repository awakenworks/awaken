#!/usr/bin/env node
/**
 * Unified Identical-Environment 4-Layer Runtime Benchmark Suite
 *
 * Enforces ONE identical hardware/OS/pinning/denoising contract (`bench-guard.mjs`)
 * across EVERY runtime and competitor:
 *   - Cross-process exclusive lock (`/tmp/awaken-bench.lock`)
 *   - Core pinning: SUT pinned to CCD0 (`0-7`), Load Generator + Mock LLM pinned to CCD1 (`8-11`)
 *   - Preflight environment audit + per-runtime `noiseWindow` (loadavg + Linux PSI cpu/mem)
 *   - Transparent denoised latency stats (`summarizeDenoisedLatencies`: raw P50/P95/P99 + Tukey IQR
 *     `trimmedMeanMs`, `madMs`, `outliersDropped`)
 *   - Resource-leak verification: 120-turn soak check (RSS/FD/child PIDs/WAL), `DELETE /v1/sessions/{id}`
 *     for Docker sandboxes, and zero-orphan container verification.
 *
 * Covers:
 *   - Layer 1 (Track C · 9 runtimes): Awaken SDK (InMem/SQLite/FS), Agno 3.3.4 (InMem/SQLite),
 *     LangChain Deep Agents (InMem/SQLite), Mastra (InMem), Pi Coding Agent (File).
 *   - Layer 2 (Track A+D · SQLite/Local/Durable): Awaken All-in-One (8-Shard SQLite + Opt #1/#2/#3),
 *     Official LangGraph Server (langgraph-api 0.22.0), ByteDance DeerFlow 2.0 (SQLite).
 *     (Merged with identically pinned Restate 1.8.2, Letta 0.16.8 PG+pgvector, and Awaken PG.)
 *   - Layer 3 (Track A+B · 8 sandbox runtimes): Awaken Bubblewrap Cold & WarmPool=6+IdleReap,
 *     Awaken Docker Cold & WarmPool=4 (with DELETE session + zero-orphan check),
 *     Pi + Anthropic sandbox-runtime (bwrap), Alibaba OpenSandbox 1.3.1 (Docker+execd),
 *     Microsoft AutoGen 0.7 (Docker), HuggingFace Smolagents 1.26 (Docker).
 */
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { performance } from 'node:perf_hooks';
import { setTimeout as delay } from 'node:timers/promises';

import { startMockLlmServer } from './mock-llm.mjs';
import {
  createMemorySampler,
  measureProcessTreeMemory,
  percentile,
} from './proc-metrics.mjs';
import {
  acquireBenchLock,
  captureEnvironmentFingerprint,
  checkEnvironmentConstraints,
  measureNoiseWindow,
  pinCurrentProcessToClientCores,
  resolveAwakenBinary,
  spawnPinned,
  summarizeDenoisedLatencies,
} from './bench-guard.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const AWAKEN_BIN = resolveAwakenBinary('awaken', 'AWAKEN_RELEASE_BIN');
const SANDBOX_BIN = resolveAwakenBinary('awaken-sandbox', 'AWAKEN_SANDBOX_BIN');
const SDK_BIN = resolveAwakenBinary('examples/sdk_bench_server', 'AWAKEN_SDK_BIN');

const PY_DEEP = path.join(__dirname, 'python-deepagents/.venv/bin/python');
const PY_DEEP_SRV = path.join(__dirname, 'python-deepagents/server.py');
const MASTRA_SRV = path.join(__dirname, 'node-mastra/server.mjs');
const PI_SRV = path.join(__dirname, 'node-pi/server.mjs');
const PI_BWRAP_SRV = path.join(__dirname, 'node-pi/server-bwrap.mjs');

const PY_EXTRA = path.join(__dirname, 'python-extra/.venv/bin/python');
const LG_CLI = path.join(__dirname, 'python-extra/.venv/bin/langgraph');
const OSB_SRV = path.join(__dirname, 'python-extra/.venv/bin/opensandbox-server');
const DF_BACKEND = path.join(__dirname, 'deer-flow/backend');
const DF_UVICORN = path.join(DF_BACKEND, '.venv/bin/uvicorn');

const PY_SBX = path.join(__dirname, 'python-sandbox/.venv/bin/python');
const AUTOGEN_SRV = path.join(__dirname, 'python-sandbox/autogen_docker_server.py');
const SMOL_SRV = path.join(__dirname, 'python-sandbox/smolagents_docker_server.py');

const OUT_JSON = path.join(__dirname, 'unified-4layer-results.json');
const MANAGED_HEADERS = {
  'content-type': 'application/json',
  'anthropic-beta': 'managed-agents-2026-04-01',
};

function cleanEnv(extra = {}) {
  const env = { ...process.env };
  for (const k of Object.keys(env)) {
    if (/(API_KEY|AUTH_TOKEN|ACCESS_TOKEN|SECRET|SESSION_TOKEN|PROXY|proxy)/.test(k)) {
      if (!(k in extra)) delete env[k];
    }
  }
  return { ...env, NO_PROXY: '127.0.0.1,localhost', no_proxy: '127.0.0.1,localhost', ...extra };
}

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

async function waitHttpOk(url, timeoutMs = 30_000, headers = {}) {
  const deadline = performance.now() + timeoutMs;
  while (performance.now() < deadline) {
    try {
      const r = await fetch(url, { headers, signal: AbortSignal.timeout(1500) });
      if (r.ok) return true;
    } catch {}
    await delay(25);
  }
  return false;
}

async function stopChild(child) {
  if (!child || child.exitCode !== null) return;
  try { child.kill('SIGTERM'); } catch {}
  for (let i = 0; i < 80; i += 1) {
    if (child.exitCode !== null) return;
    await delay(50);
  }
  try { child.kill('SIGKILL'); } catch {}
}

function countOpenFds(pid) {
  try { return fs.readdirSync(`/proc/${pid}/fd`).length; } catch { return -1; }
}

function countChildPids(pid) {
  try {
    const out = execFileSync('pgrep', ['-P', String(pid)], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] });
    return out.trim().split('\n').filter(Boolean).length;
  } catch { return 0; }
}

function totalWalBytes(dir) {
  let sum = 0;
  try {
    for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
      const p = path.join(dir, ent.name);
      if (ent.isDirectory()) sum += totalWalBytes(p);
      else if (ent.name.endsWith('-wal')) sum += fs.statSync(p).size;
    }
  } catch {}
  return sum;
}

function parseDockerMemToMb(str) {
  const part = String(str || '').split('/')[0].trim();
  const m = part.match(/^([\d.]+)\s*(B|KiB|MiB|GiB|kB|MB|GB)$/i);
  if (!m) return 0;
  const val = Number(m[1]);
  const unit = m[2].toLowerCase();
  if (unit === 'b') return val / (1024 * 1024);
  if (unit === 'kib' || unit === 'kb') return val / 1024;
  if (unit === 'mib' || unit === 'mb') return val;
  if (unit === 'gib' || unit === 'gb') return val * 1024;
  return 0;
}

function measureDockerContainersMemoryMb(filterArgs = []) {
  try {
    const ids = execFileSync('docker', ['ps', '-q', ...filterArgs], { encoding: 'utf8', timeout: 5000 })
      .trim().split('\n').filter(Boolean);
    if (ids.length === 0) return { count: 0, rssMb: 0 };
    const out = execFileSync('docker', ['stats', '--no-stream', '--format', '{{.MemUsage}}', ...ids], {
      encoding: 'utf8', timeout: 10_000,
    });
    const totalMb = out.trim().split('\n').filter(Boolean).reduce((acc, l) => acc + parseDockerMemToMb(l), 0);
    return { count: ids.length, rssMb: Number(totalMb.toFixed(2)) };
  } catch {
    return { count: 0, rssMb: 0 };
  }
}

function listDockerContainerIds(filterArgs = []) {
  try {
    return execFileSync('docker', ['ps', '-aq', ...filterArgs], { encoding: 'utf8', timeout: 5000 })
      .trim().split('\n').filter(Boolean);
  } catch { return []; }
}

function cleanupDockerIds(ids) {
  if (!ids || ids.length === 0) return;
  try { execFileSync('docker', ['rm', '-f', ...ids], { stdio: 'ignore', timeout: 20_000 }); } catch {}
}

// ═════════════════════════════════════════════════════════════════════════════
// LAYER 1: Embedded SDK & Orchestration Frameworks (CCD0 0-7 pinned)
// ═════════════════════════════════════════════════════════════════════════════
async function benchL1Http({ name, storage, cmd, args, extraEnv = {}, mock, fixturePath, coldRuns = 3, seqRuns = 20, waves = [10, 50, 100] }) {
  console.log(`\n[L1 · CCD0 0-7] ${name}...`);
  const beforeEnv = captureEnvironmentFingerprint();
  const baseEnv = {
    MOCK_LLM_URL: mock.baseUrl,
    MOCK_LLM_BASE_URL: mock.baseUrl,
    BENCH_FIXTURE_PATH: fixturePath,
    ...extraEnv,
  };

  const coldMs = [];
  for (let i = 0; i < coldRuns; i += 1) {
    const p = await allocPort();
    const t0 = performance.now();
    let errBuf = '';
    const c = spawnPinned(cmd, args, { env: cleanEnv({ ...baseEnv, BENCH_PORT: String(p) }), stdio: ['ignore', 'ignore', 'pipe'] });
    c.stderr.on('data', (d) => { errBuf += String(d); });
    if (!(await waitHttpOk(`http://127.0.0.1:${p}/healthz`, 30_000))) {
      await stopChild(c);
      throw new Error(`${name} cold start failed: ${errBuf.slice(-400)}`);
    }
    coldMs.push(Number((performance.now() - t0).toFixed(1)));
    await stopChild(c);
    await delay(60);
  }

  const port = await allocPort();
  let srvErr = '';
  const srv = spawnPinned(cmd, args, { env: cleanEnv({ ...baseEnv, BENCH_PORT: String(port) }), stdio: ['ignore', 'ignore', 'pipe'] });
  srv.stderr.on('data', (d) => { srvErr += String(d); });
  const baseUrl = `http://127.0.0.1:${port}`;
  try {
    if (!(await waitHttpOk(`${baseUrl}/healthz`, 30_000))) {
      throw new Error(`${name} start failed: ${srvErr.slice(-400)}`);
    }
    await delay(700);
    const idle = measureProcessTreeMemory(srv.pid);

    const runReq = async (sid, text) => {
      const t0 = performance.now();
      const r = await fetch(`${baseUrl}/run`, {
        method: 'POST', headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ session_id: sid, prompt: text }),
        signal: AbortSignal.timeout(30_000),
      });
      const ms = performance.now() - t0;
      if (!r.ok) return { ok: false, ms };
      const j = await r.json();
      const bodyStr = String(j.output || j.reply || j.text || '');
      const ok = Boolean(j.ok) || bodyStr.includes('STAY-180') || bodyStr.includes('BENCH_OK');
      return { ok, ms };
    };

    const w0 = await runReq('warmup-0', 'Audit hotel USD 210 against STAY-180');
    if (!w0.ok) throw new Error(`${name} warmup failed: ${srvErr.slice(-400)}`);

    const seq = [];
    for (let i = 0; i < seqRuns; i += 1) seq.push(await runReq(`seq-${i}`, `Audit hotel USD 210 against STAY-180 seq-${i}`));
    const seqStats = summarizeDenoisedLatencies(seq.map((x) => x.ms));

    const conc = {};
    for (const w of waves) {
      const sampler = createMemorySampler(srv.pid, 50);
      const t0 = performance.now();
      const res = await Promise.all(Array.from({ length: w }, (_, i) =>
        runReq(`c${w}-${i}`, `Audit hotel USD 210 against STAY-180 c${w}-${i}`).catch(() => ({ ok: false, ms: 0 }))
      ));
      const wall = (performance.now() - t0) / 1000;
      const mem = sampler.stop();
      const okList = res.filter((x) => x.ok);
      conc[`c${w}`] = {
        ok: `${okList.length}/${w}`,
        qps: Number((okList.length / wall).toFixed(1)),
        p50Ms: Number(percentile(okList.map((x) => x.ms), 50).toFixed(2)),
        p99Ms: Number(percentile(okList.map((x) => x.ms), 99).toFixed(2)),
        peakRssMb: mem.peakRssMb,
      };
    }

    // Warm 20x5 = 100 turns
    const samplerW = createMemorySampler(srv.pid, 50);
    const tw0 = performance.now();
    const warmRes = await Promise.all(Array.from({ length: 20 }, (_, s) => (async () => {
      let ok = 0;
      for (let t = 0; t < 5; t += 1) {
        const r = await runReq(`warm-${s}`, `Audit hotel USD 210 against STAY-180 t-${t}`).catch(() => ({ ok: false }));
        if (r.ok) ok += 1;
      }
      return ok;
    })()));
    const warmWall = (performance.now() - tw0) / 1000;
    const warmMem = samplerW.stop();
    const warmOk = warmRes.reduce((a, b) => a + b, 0);

    const row = {
      name, layer: 'L1', storage,
      noiseWindow: measureNoiseWindow(beforeEnv),
      coldStartP50Ms: Number(percentile(coldMs, 50).toFixed(1)),
      idleRssMb: idle.rssMb,
      seqOk: `${seq.filter((x) => x.ok).length}/${seqRuns}`,
      seqStats,
      concurrency: conc,
      warm20x5: { ok: `${warmOk}/100`, qps: Number((warmOk / warmWall).toFixed(1)), peakRssMb: warmMem.peakRssMb },
    };
    console.log(`  => cold=${row.coldStartP50Ms}ms idle=${row.idleRssMb}MB seqP50=${seqStats.p50Ms}ms (trim=${seqStats.trimmedMeanMs}ms) C100=${conc.c100.qps}/s warm=${row.warm20x5.qps}/s`);
    return row;
  } finally {
    await stopChild(srv);
  }
}

// ═════════════════════════════════════════════════════════════════════════════
// LAYER 2: Full-Stack All-in-One & Durable Control Planes (CCD0 0-7 pinned)
// ═════════════════════════════════════════════════════════════════════════════
async function benchAwakenAllInOneL2(mock) {
  console.log('\n[L2 · CCD0 0-7] Awaken All-in-One (Rust · 8-Shard SQLite WAL + Opt #1/#2/#3)...');
  const beforeEnv = captureEnvironmentFingerprint();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'u-l2-awaken-'));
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
  execFileSync(AWAKEN_BIN, ['database', 'migrate', '--config', initCfg, '--initialize-installation', '--initialization-reference', 'u-l2'], { env: cleanEnv(), stdio: 'pipe' });

  const coldMs = [];
  for (let i = 0; i < 3; i += 1) {
    const p = await allocPort();
    const c = writeCfg(p);
    const t0 = performance.now();
    const child = spawnPinned(AWAKEN_BIN, ['all-in-one', '--config', c, '--no-browser'], { env: cleanEnv(), stdio: 'ignore' });
    if (!(await waitHttpOk(`http://127.0.0.1:${p}/readyz`))) { await stopChild(child); throw new Error('Awaken L2 cold failed'); }
    coldMs.push(Number((performance.now() - t0).toFixed(1)));
    await stopChild(child);
    await delay(80);
  }

  const port = await allocPort();
  const cfg = writeCfg(port);
  let srv = spawnPinned(AWAKEN_BIN, ['all-in-one', '--config', cfg, '--no-browser'], { env: cleanEnv(), stdio: 'ignore' });
  const baseUrl = `http://127.0.0.1:${port}`;
  try {
    if (!(await waitHttpOk(`${baseUrl}/readyz`))) throw new Error('Awaken L2 start failed');
    await delay(700);
    const idle = measureProcessTreeMemory(srv.pid);

    const ws = await (await fetch(`${baseUrl}/v1/config/workspace-context`)).json();
    await fetch(`${baseUrl}/v1/config/provider-connections`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ idempotency_key: 'u-l2-c1', workspace_id: ws.workspace_id, provider_id: 'anthropic', display_name: 'Mock', dialect: 'anthropic_messages', base_url: mock.baseUrl, timeout_secs: 30, secret: 'k' }),
    });
    await fetch(`${baseUrl}/v1/config/agents/bench-agent`, {
      method: 'PUT', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        id: 'bench-agent', name: 'Bench', description: 'L2', model: { id: 'bench-model' },
        system: 'Verify STAY-180 using read.',
        tools: [{ type: 'agent_toolset_20260401', default_config: { enabled: false, permission_policy: { type: 'always_allow' } }, configs: [{ name: 'read', enabled: true, permission_policy: { type: 'always_allow' } }] }],
        mcp_servers: [], skills: [], max_steps: 4, plugins: [], plugin_config: {}, context_policy: { kind: 'keep_all' },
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
        signal: AbortSignal.timeout(30_000),
      });
      const sr = await fetch(`${baseUrl}/v1/sessions/${sid}/events/stream`, {
        headers: { ...MANAGED_HEADERS, accept: 'text/event-stream' },
        signal: AbortSignal.timeout(30_000),
      });
      const rd = sr.body.getReader(); const dec = new TextDecoder(); let buf = ''; let ok = false;
      try {
        while (true) {
          const { value, done } = await rd.read(); if (done) break;
          buf += dec.decode(value, { stream: true });
          if (buf.includes('session.status_idle')) { ok = buf.includes('STAY-180') || buf.includes('BENCH_OK'); break; }
        }
      } catch { ok = false; } finally { try { rd.cancel(); } catch {} }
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
    for (let i = 0; i < 12; i += 1) seq.push(await runFresh(`seq-${i}`));
    const seqStats = summarizeDenoisedLatencies(seq.map((x) => x.ms));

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
      for (let t = 0; t < 3; t += 1) { if ((await runTurn(sid, `Audit STAY-180 USD 210 t-${t}`)).ok) ok += 1; }
      return ok;
    }));
    const warmWall = (performance.now() - tw0) / 1000;
    const warmMem = samplerW.stop();
    const warmOk = wRes.reduce((a, b) => a + b, 0);

    // 120-turn soak leak check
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
    srv = spawnPinned(AWAKEN_BIN, ['all-in-one', '--config', cfg, '--no-browser'], { env: cleanEnv(), stdio: 'ignore' });
    if (!(await waitHttpOk(`${baseUrl}/readyz`))) throw new Error('Awaken SIGKILL recovery failed');
    const recoveryMs = Number((performance.now() - tr0).toFixed(1));
    let survived = 0;
    for (const sid of survIds) {
      if ((await fetch(`${baseUrl}/v1/sessions/${sid}`, { headers: MANAGED_HEADERS })).ok) survived += 1;
    }

    const row = {
      name: 'Awaken All-in-One (Rust · 8-Shard SQLite + Opt #1/#2/#3)',
      layer: 'L2',
      storage: 'SQLite WAL (8-Shard)',
      noiseWindow: measureNoiseWindow(beforeEnv),
      coldStartP50Ms: Number(percentile(coldMs, 50).toFixed(1)),
      idleRssMb: idle.rssMb,
      seqOk: `${seq.filter((x) => x.ok).length}/${seq.length}`,
      seqStats,
      concurrency: conc,
      warm20x3: { ok: `${warmOk}/60`, qps: Number((warmOk / warmWall).toFixed(1)), peakRssMb: warmMem.peakRssMb },
      soakLeakCheck: soakSamples,
      sigkill: { recoveryMs, survived: `${survived}/10` },
    };
    console.log(`  => cold=${row.coldStartP50Ms}ms idle=${row.idleRssMb}MB seqP50=${seqStats.p50Ms}ms C30=${conc.c30.qps}/s warm=${row.warm20x3.qps}/s SIGKILL=${recoveryMs}ms (${survived}/10)`);
    return row;
  } finally {
    await stopChild(srv);
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

async function benchLangGraphServerL2(mock) {
  console.log('\n[L2 · CCD0 0-7] LangGraph Server (Official langgraph-api 0.22.0 / langgraph dev)...');
  const beforeEnv = captureEnvironmentFingerprint();
  const lgDir = path.join(__dirname, 'python-extra/langgraph_srv');
  const env = cleanEnv({ MOCK_LLM_BASE_URL: mock.baseUrl, OPENAI_API_KEY: 'bench-key', LANGSMITH_TRACING: 'false' }); // awaken-allow(secret): local mock benchmark placeholder

  const coldMs = [];
  for (let i = 0; i < 2; i += 1) {
    const p = await allocPort();
    const t0 = performance.now();
    const c = spawnPinned(LG_CLI, ['dev', '--no-browser', '--port', String(p), '--host', '127.0.0.1', '--n-jobs-per-worker', '32'], { cwd: lgDir, env, stdio: 'ignore' });
    if (!(await waitHttpOk(`http://127.0.0.1:${p}/ok`, 30_000))) { await stopChild(c); throw new Error('LangGraph Server cold failed'); }
    coldMs.push(Number((performance.now() - t0).toFixed(1)));
    await stopChild(c);
    await delay(200);
  }

  const port = await allocPort();
  let srv = spawnPinned(LG_CLI, ['dev', '--no-browser', '--port', String(port), '--host', '127.0.0.1', '--n-jobs-per-worker', '32'], { cwd: lgDir, env, stdio: 'ignore' });
  const baseUrl = `http://127.0.0.1:${port}`;
  try {
    if (!(await waitHttpOk(`${baseUrl}/ok`, 30_000))) throw new Error('LangGraph Server start failed');
    await delay(800);
    const idle = measureProcessTreeMemory(srv.pid);

    const createThread = async () => (await (await fetch(`${baseUrl}/threads`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: '{}' })).json()).thread_id;
    const runTurn = async (tid, text) => {
      const t0 = performance.now();
      const r = await fetch(`${baseUrl}/threads/${tid}/runs/wait`, {
        method: 'POST', headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ assistant_id: 'bench_agent', input: { messages: [{ role: 'user', content: text }] } }),
        signal: AbortSignal.timeout(30_000),
      });
      const j = await r.json();
      const last = String(j.messages?.[j.messages.length - 1]?.content || '');
      return { ok: r.ok && (last.includes('STAY-180') || last.includes('BENCH_OK')), ms: performance.now() - t0 };
    };
    const runFresh = async (tag) => {
      const t0 = performance.now();
      const tid = await createThread();
      const r = await runTurn(tid, `Audit STAY-180 USD 210 ${tag}`);
      return { ok: r.ok, ms: performance.now() - t0, tid };
    };

    await runFresh('warmup');
    const seq = [];
    for (let i = 0; i < 10; i += 1) seq.push(await runFresh(`seq-${i}`));
    const seqStats = summarizeDenoisedLatencies(seq.map((x) => x.ms));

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

    const warmIds = await Promise.all(Array.from({ length: 20 }, () => createThread()));
    const samplerW = createMemorySampler(srv.pid, 50);
    const tw0 = performance.now();
    const wRes = await Promise.all(warmIds.map(async (tid) => {
      let ok = 0;
      for (let t = 0; t < 3; t += 1) { if ((await runTurn(tid, `Audit STAY-180 USD 210 t-${t}`)).ok) ok += 1; }
      return ok;
    }));
    const warmWall = (performance.now() - tw0) / 1000;
    const warmMem = samplerW.stop();
    const warmOk = wRes.reduce((a, b) => a + b, 0);

    const survIds = warmIds.slice(0, 10);
    srv.kill('SIGKILL');
    await delay(200);
    const tr0 = performance.now();
    srv = spawnPinned(LG_CLI, ['dev', '--no-browser', '--port', String(port), '--host', '127.0.0.1', '--n-jobs-per-worker', '32'], { cwd: lgDir, env, stdio: 'ignore' });
    await waitHttpOk(`${baseUrl}/ok`, 30_000);
    const recoveryMs = Number((performance.now() - tr0).toFixed(1));
    let survived = 0;
    for (const tid of survIds) { if ((await fetch(`${baseUrl}/threads/${tid}`)).ok) survived += 1; }

    const row = {
      name: 'LangGraph Server (langgraph-api 0.22.0)',
      layer: 'L2',
      storage: 'InMem + Disk Pickle (.langgraph_api; no SQLite edition)',
      noiseWindow: measureNoiseWindow(beforeEnv),
      coldStartP50Ms: Number(percentile(coldMs, 50).toFixed(1)),
      idleRssMb: idle.rssMb,
      seqOk: `${seq.filter((x) => x.ok).length}/${seq.length}`,
      seqStats,
      concurrency: conc,
      warm20x3: { ok: `${warmOk}/60`, qps: Number((warmOk / warmWall).toFixed(1)), peakRssMb: warmMem.peakRssMb },
      sigkill: { recoveryMs, survived: `${survived}/10` },
    };
    console.log(`  => cold=${row.coldStartP50Ms}ms idle=${row.idleRssMb}MB seqP50=${seqStats.p50Ms}ms C30=${conc.c30.qps}/s warm=${row.warm20x3.qps}/s SIGKILL=${recoveryMs}ms (${survived}/10)`);
    return row;
  } finally {
    await stopChild(srv);
  }
}

async function benchDeerFlowL2(mock) {
  console.log('\n[L2 · CCD0 0-7] ByteDance DeerFlow 2.0 (Gateway + Harness + SQLite Checkpointer)...');
  const beforeEnv = captureEnvironmentFingerprint();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'u-l2-deerflow-'));
  const cfg = path.join(tmp, 'config.yaml');
  fs.writeFileSync(cfg, [
    'config_version: 70', 'log_level: warning', 'models:',
    '  - name: bench-model', '    display_name: Bench', '    use: langchain_openai:ChatOpenAI',
    '    model: bench-model', '    api_key: bench-key', `    base_url: "${mock.baseUrl}/v1"`, '    max_tokens: 512',
    'sandbox:', '  use: deerflow.sandbox.local:LocalSandboxProvider',
    'checkpointer:', '  type: sqlite', `  connection_string: "${path.join(tmp, 'checkpoints.db')}"`,
  ].join('\n') + '\n');
  const env = cleanEnv({
    PYTHONPATH: '.', DEER_FLOW_CONFIG_PATH: cfg, DEER_FLOW_HOME: path.join(tmp, 'home'),
    DEER_FLOW_AUTH_DISABLED: '1', OPENAI_API_KEY: 'bench-key', // awaken-allow(secret): local mock benchmark placeholder
  });
  const H = { 'content-type': 'application/json', cookie: 'csrf_token=benchcsrf', 'x-csrf-token': 'benchcsrf' };

  const coldMs = [];
  for (let i = 0; i < 2; i += 1) {
    const p = await allocPort();
    const t0 = performance.now();
    const c = spawnPinned(DF_UVICORN, ['app.gateway.app:app', '--host', '127.0.0.1', '--port', String(p), '--log-level', 'warning'], { cwd: DF_BACKEND, env, stdio: 'ignore' });
    if (!(await waitHttpOk(`http://127.0.0.1:${p}/health`, 40_000))) { await stopChild(c); throw new Error('DeerFlow cold failed'); }
    coldMs.push(Number((performance.now() - t0).toFixed(1)));
    await stopChild(c);
    await delay(200);
  }

  const port = await allocPort();
  let srv = spawnPinned(DF_UVICORN, ['app.gateway.app:app', '--host', '127.0.0.1', '--port', String(port), '--log-level', 'warning'], { cwd: DF_BACKEND, env, stdio: 'ignore' });
  const baseUrl = `http://127.0.0.1:${port}`;
  try {
    if (!(await waitHttpOk(`${baseUrl}/health`, 40_000))) throw new Error('DeerFlow start failed');
    await delay(800);
    const idle = measureProcessTreeMemory(srv.pid);

    const createThread = async () => (await (await fetch(`${baseUrl}/api/threads`, { method: 'POST', headers: H, body: '{}' })).json()).thread_id;
    const runTurn = async (tid, text) => {
      const t0 = performance.now();
      const r = await fetch(`${baseUrl}/api/threads/${tid}/runs/wait`, {
        method: 'POST', headers: H,
        body: JSON.stringify({ assistant_id: 'lead_agent', input: { messages: [{ role: 'user', content: text }] }, config: { configurable: { model_name: 'bench-model' } } }),
        signal: AbortSignal.timeout(45_000),
      });
      const txt = await r.text();
      return { ok: r.ok && (txt.includes('STAY-180') || txt.includes('BENCH_OK')), ms: performance.now() - t0 };
    };
    const runFresh = async (tag) => {
      const t0 = performance.now();
      const tid = await createThread();
      const r = await runTurn(tid, `Audit STAY-180 USD 210 ${tag}`);
      return { ok: r.ok, ms: performance.now() - t0, tid };
    };

    await runFresh('warmup');
    const seq = [];
    for (let i = 0; i < 8; i += 1) seq.push(await runFresh(`seq-${i}`));
    const seqStats = summarizeDenoisedLatencies(seq.map((x) => x.ms));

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

    const warmIds = await Promise.all(Array.from({ length: 10 }, () => createThread()));
    const samplerW = createMemorySampler(srv.pid, 50);
    const tw0 = performance.now();
    const wRes = await Promise.all(warmIds.map(async (tid) => {
      let ok = 0;
      for (let t = 0; t < 3; t += 1) { if ((await runTurn(tid, `Audit STAY-180 USD 210 t-${t}`)).ok) ok += 1; }
      return ok;
    }));
    const warmWall = (performance.now() - tw0) / 1000;
    const warmMem = samplerW.stop();
    const warmOk = wRes.reduce((a, b) => a + b, 0);

    srv.kill('SIGKILL');
    await delay(200);
    const tr0 = performance.now();
    srv = spawnPinned(DF_UVICORN, ['app.gateway.app:app', '--host', '127.0.0.1', '--port', String(port), '--log-level', 'warning'], { cwd: DF_BACKEND, env, stdio: 'ignore' });
    await waitHttpOk(`${baseUrl}/health`, 40_000);
    const recoveryMs = Number((performance.now() - tr0).toFixed(1));
    let survived = 0;
    for (const tid of warmIds) { if ((await fetch(`${baseUrl}/api/threads/${tid}`, { headers: H })).ok) survived += 1; }

    const row = {
      name: 'ByteDance DeerFlow 2.0 (Gateway + SQLite)',
      layer: 'L2',
      storage: 'SQLite Checkpointer (211 pkgs)',
      noiseWindow: measureNoiseWindow(beforeEnv),
      coldStartP50Ms: Number(percentile(coldMs, 50).toFixed(1)),
      idleRssMb: idle.rssMb,
      seqOk: `${seq.filter((x) => x.ok).length}/${seq.length}`,
      seqStats,
      concurrency: conc,
      warm10x3: { ok: `${warmOk}/30`, qps: Number((warmOk / warmWall).toFixed(1)), peakRssMb: warmMem.peakRssMb },
      sigkill: { recoveryMs, survived: `${survived}/10` },
    };
    console.log(`  => cold=${row.coldStartP50Ms}ms idle=${row.idleRssMb}MB seqP50=${seqStats.p50Ms}ms C30=${conc.c30.qps}/s warm=${row.warm10x3.qps}/s SIGKILL=${recoveryMs}ms (${survived}/10)`);
    return row;
  } finally {
    await stopChild(srv);
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

// ═════════════════════════════════════════════════════════════════════════════
// LAYER 3: Real OS & Container Sandbox Runtimes (CCD0 0-7 pinned)
// ═════════════════════════════════════════════════════════════════════════════
async function benchAwakenSandboxL3(mock, { name, sandboxTier = 'namespace', extraToml = [], concLevels = [10, 25], seqCount = 8, waitWarmMs = 0, idleCheckMs = 0 }) {
  console.log(`\n[L3 · CCD0 0-7] ${name}...`);
  const beforeEnv = captureEnvironmentFingerprint();
  const beforeDockerIds = sandboxTier === 'docker' ? new Set(listDockerContainerIds(['--filter', 'name=awaken-'])) : null;

  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'u-l3-awaken-'));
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
  execFileSync(path.join(binDir, 'awaken'), ['database', 'migrate', '--config', initCfg, '--initialize-installation', '--initialization-reference', 'u-l3'], { env, stdio: 'pipe' });

  const port = await allocPort();
  const cfg = writeCfg(port);
  const tStart = performance.now();
  const srv = spawnPinned(path.join(binDir, 'awaken'), ['all-in-one', '--config', cfg, '--no-browser'], { env, stdio: 'ignore' });
  const baseUrl = `http://127.0.0.1:${port}`;
  const createdSessions = [];
  try {
    if (!(await waitHttpOk(`${baseUrl}/readyz`, 30_000))) throw new Error(`${name} start failed`);
    const coldStartMs = Number((performance.now() - tStart).toFixed(1));
    await delay(600 + waitWarmMs);
    const idle = measureProcessTreeMemory(srv.pid);

    const ws = await (await fetch(`${baseUrl}/v1/config/workspace-context`)).json();
    await fetch(`${baseUrl}/v1/config/provider-connections`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ idempotency_key: 'u-l3-c1', workspace_id: ws.workspace_id, provider_id: 'anthropic', display_name: 'Mock', dialect: 'anthropic_messages', base_url: mock.baseUrl, timeout_secs: 30, secret: 'k' }),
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
      if (s?.id) createdSessions.push(s.id);
      await fetch(`${baseUrl}/v1/sessions/${s.id}/events`, {
        method: 'POST', headers: MANAGED_HEADERS,
        body: JSON.stringify({ events: [{ type: 'user.message', content: [{ type: 'text', text: `Audit STAY-180 USD 210 ${tag}` }] }] }),
        signal: AbortSignal.timeout(45_000),
      });
      const sr = await fetch(`${baseUrl}/v1/sessions/${s.id}/events/stream`, {
        headers: { ...MANAGED_HEADERS, accept: 'text/event-stream' },
        signal: AbortSignal.timeout(60_000),
      });
      const rd = sr.body.getReader(); const dec = new TextDecoder(); let buf = ''; let ok = false;
      try {
        while (true) {
          const { value, done } = await rd.read(); if (done) break;
          buf += dec.decode(value, { stream: true });
          if (buf.includes('session.status_idle')) { ok = buf.includes('STAY-180') || buf.includes('BENCH_OK'); break; }
        }
      } catch { ok = false; } finally { try { rd.cancel(); } catch {} }
      return { ok, ms: performance.now() - t0 };
    };

    await runFresh('warmup');
    if (waitWarmMs > 0) await delay(waitWarmMs);

    const seq = [];
    for (let i = 0; i < seqCount; i += 1) seq.push(await runFresh(`seq-${i}`));
    const seqStats = summarizeDenoisedLatencies(seq.map((x) => x.ms));

    const conc = {};
    for (const w of concLevels) {
      const sampler = createMemorySampler(srv.pid, 50);
      const t0 = performance.now();
      const res = await Promise.all(Array.from({ length: w }, (_, i) => runFresh(`c${w}-${i}`)));
      const wall = (performance.now() - t0) / 1000;
      const mem = sampler.stop();
      let dockMem = { count: 0, rssMb: 0 };
      if (sandboxTier === 'docker') {
        const afterIds = listDockerContainerIds(['--filter', 'name=awaken-']).filter((id) => !beforeDockerIds.has(id));
        if (afterIds.length > 0) {
          try {
            const out = execFileSync('docker', ['stats', '--no-stream', '--format', '{{.MemUsage}}', ...afterIds], { encoding: 'utf8', timeout: 8000 });
            const mb = out.trim().split('\n').filter(Boolean).reduce((a, l) => a + parseDockerMemToMb(l), 0);
            dockMem = { count: afterIds.length, rssMb: Number(mb.toFixed(1)) };
          } catch {}
        }
      }
      conc[`c${w}`] = {
        ok: `${res.filter((x) => x.ok).length}/${w}`,
        qps: Number((res.filter((x) => x.ok).length / wall).toFixed(2)),
        p50Ms: Number(percentile(res.map((x) => x.ms), 50).toFixed(1)),
        peakRssMb: Number((mem.peakRssMb + dockMem.rssMb).toFixed(1)),
        hostPeakRssMb: mem.peakRssMb,
        containerRssMb: dockMem.rssMb,
        liveContainers: dockMem.count,
      };
    }

    const beforeReap = measureProcessTreeMemory(srv.pid).rssMb;
    let afterReap = beforeReap;
    if (idleCheckMs > 0) {
      await delay(idleCheckMs);
      afterReap = measureProcessTreeMemory(srv.pid).rssMb;
    }

    // For Docker sandboxes, explicitly DELETE all created sessions before shutdown to verify 0-orphan disposal!
    let leftoverNewContainers = 0;
    if (sandboxTier === 'docker') {
      await Promise.all(createdSessions.map((sid) =>
        fetch(`${baseUrl}/v1/sessions/${sid}`, { method: 'DELETE', headers: MANAGED_HEADERS }).catch(() => {})
      ));
      await delay(1500);
    }
    await stopChild(srv);
    if (sandboxTier === 'docker') {
      await delay(1500);
      const leftover = listDockerContainerIds(['--filter', 'name=awaken-']).filter((id) => !beforeDockerIds.has(id));
      leftoverNewContainers = leftover.length;
      if (leftover.length > 0) cleanupDockerIds(leftover);
    }

    const row = {
      name, layer: 'L3',
      isolation: sandboxTier === 'docker' ? 'Docker Container (awaken-sandbox:local)' : 'Linux Bubblewrap (user+mnt+pid+net+seccomp)',
      noiseWindow: measureNoiseWindow(beforeEnv),
      coldStartP50Ms: coldStartMs,
      idleRssMb: idle.rssMb,
      seqOk: `${seq.filter((x) => x.ok).length}/${seq.length}`,
      seqStats,
      concurrency: conc,
      idleReap: { beforeMb: beforeReap, afterMb: afterReap, reclaimedMb: Number((beforeReap - afterReap).toFixed(1)) },
      ...(sandboxTier === 'docker' ? { leftoverDockerContainersAfterDeleteAndShutdown: leftoverNewContainers } : {}),
    };
    console.log(`  => cold=${coldStartMs}ms idle=${idle.rssMb}MB seqP50=${seqStats.p50Ms}ms conc=${JSON.stringify(conc)}${sandboxTier === 'docker' ? ` leftover=${leftoverNewContainers}` : ''}`);
    return row;
  } finally {
    await stopChild(srv);
    if (sandboxTier === 'docker' && beforeDockerIds) {
      const leftover = listDockerContainerIds(['--filter', 'name=awaken-']).filter((id) => !beforeDockerIds.has(id));
      if (leftover.length > 0) cleanupDockerIds(leftover);
    }
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

async function benchOpenSandboxL3(mock) {
  console.log('\n[L3 · CCD0 0-7] Alibaba / AAIF OpenSandbox 1.3.1 (opensandbox-server + Docker + execd)...');
  const beforeEnv = captureEnvironmentFingerprint();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'u-l3-osb-'));
  const osbPort = await allocPort();
  const benchPort = await allocPort();
  const osbCfg = path.join(tmp, 'osb.toml');
  fs.writeFileSync(osbCfg, [
    '[server]', 'host = "127.0.0.1"', `port = ${osbPort}`, 'api_key = "bench-osb-key"', // awaken-allow(secret): local mock benchmark placeholder
    '[proxy]', 'resolve_internal = true', '[log]', 'level = "WARNING"',
    '[runtime]', 'type = "docker"', 'execd_image = "opensandbox/execd:release-1.3.0"',
    '[store]', 'type = "sqlite"', `path = "${path.join(tmp, 'osb.db')}"`,
    '[docker]', 'network_mode = "bridge"', 'port_range_min = 43000', 'port_range_max = 44000', 'no_new_privileges = true',
    '[ingress]', 'mode = "direct"',
  ].join('\n') + '\n');

  const t0 = performance.now();
  const osbSrv = spawnPinned(OSB_SRV, ['--config', osbCfg], { env: cleanEnv(), stdio: 'ignore' });
  let osbBench = null;
  try {
    if (!(await waitHttpOk(`http://127.0.0.1:${osbPort}/health`, 25_000))) throw new Error('OpenSandbox server failed');
    const coldMs = Number((performance.now() - t0).toFixed(1));
    osbBench = spawnPinned(PY_EXTRA, [path.join(__dirname, 'python-extra/opensandbox_bench_server.py')], {
      env: cleanEnv({ MOCK_LLM_BASE_URL: mock.baseUrl, OPENSANDBOX_DOMAIN: `127.0.0.1:${osbPort}`, OPENSANDBOX_API_KEY: 'bench-osb-key', BENCH_PORT: String(benchPort) }), // awaken-allow(secret): local mock benchmark placeholder
      stdio: 'ignore',
    });
    if (!(await waitHttpOk(`http://127.0.0.1:${benchPort}/healthz`, 20_000))) throw new Error('OpenSandbox bench server failed');
    await delay(600);
    const idleRssMb = Number((measureProcessTreeMemory(osbSrv.pid).rssMb + measureProcessTreeMemory(osbBench.pid).rssMb).toFixed(2));
    const baseUrl = `http://127.0.0.1:${benchPort}`;

    const runFresh = async (tag, keepAlive = false) => {
      const st = performance.now();
      const r = await fetch(`${baseUrl}/run`, {
        method: 'POST', headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ session_id: tag, prompt: `Audit STAY-180 USD 210 ${tag}`, keep_alive: keepAlive }),
        signal: AbortSignal.timeout(60_000),
      });
      const j = await r.json();
      return { ok: r.ok && Boolean(j.ok), ms: performance.now() - st };
    };

    const seq = [];
    for (let i = 0; i < 5; i += 1) seq.push(await runFresh(`seq-${i}`, false));
    const seqStats = summarizeDenoisedLatencies(seq.map((x) => x.ms));

    const conc = {};
    for (const w of [10]) {
      const tW = performance.now();
      const res = await Promise.all(Array.from({ length: w }, (_, i) => runFresh(`c${w}-${i}`, true)));
      const wall = (performance.now() - tW) / 1000;
      const dockMem = measureDockerContainersMemoryMb(['--filter', 'ancestor=python:3-slim']);
      const hostMem = measureProcessTreeMemory(osbSrv.pid).rssMb + measureProcessTreeMemory(osbBench.pid).rssMb;
      await fetch(`${baseUrl}/cleanup`, { method: 'POST' }).catch(() => {});
      conc[`c${w}`] = {
        ok: `${res.filter((x) => x.ok).length}/${w}`,
        qps: Number((res.filter((x) => x.ok).length / wall).toFixed(2)),
        p50Ms: Number(percentile(res.map((x) => x.ms), 50).toFixed(1)),
        peakRssMb: Number((hostMem + dockMem.rssMb).toFixed(1)),
        containerCount: dockMem.count,
        containerRssMb: dockMem.rssMb,
      };
    }

    const row = {
      name: 'Alibaba / AAIF OpenSandbox 1.3.1 (Docker + execd)',
      layer: 'L3',
      isolation: 'Docker Container + opensandbox/execd (no_new_privileges)',
      noiseWindow: measureNoiseWindow(beforeEnv),
      coldStartP50Ms: coldMs,
      idleRssMb,
      seqOk: `${seq.filter((x) => x.ok).length}/${seq.length}`,
      seqStats,
      concurrency: conc,
    };
    console.log(`  => cold=${coldMs}ms idle=${idleRssMb}MB seqP50=${seqStats.p50Ms}ms C10=${conc.c10.qps}/s peak=${conc.c10.peakRssMb}MB`);
    return row;
  } finally {
    await stopChild(osbBench);
    await stopChild(osbSrv);
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

async function benchSandboxedHttpL3({ name, isolation, cmd, args, mock, fixturePath, dockerFilterArgs = null, seqRuns = 8, waves = [10, 25] }) {
  console.log(`\n[L3 · CCD0 0-7] ${name}...`);
  const beforeEnv = captureEnvironmentFingerprint();
  const coldMs = [];
  for (let i = 0; i < 2; i += 1) {
    const p = await allocPort();
    const t0 = performance.now();
    const c = spawnPinned(cmd, args, {
      env: cleanEnv({ MOCK_LLM_URL: mock.baseUrl, BENCH_PORT: String(p), BENCH_FIXTURE_PATH: fixturePath }),
      stdio: 'ignore',
    });
    if (!(await waitHttpOk(`http://127.0.0.1:${p}/healthz`, 25_000))) { await stopChild(c); throw new Error(`${name} cold failed`); }
    coldMs.push(Number((performance.now() - t0).toFixed(1)));
    await stopChild(c);
    await delay(100);
  }

  const port = await allocPort();
  const baseUrl = `http://127.0.0.1:${port}`;
  let errBuf = '';
  const srv = spawnPinned(cmd, args, {
    env: cleanEnv({ MOCK_LLM_URL: mock.baseUrl, BENCH_PORT: String(port), BENCH_FIXTURE_PATH: fixturePath }),
    stdio: ['ignore', 'ignore', 'pipe'],
  });
  srv.stderr.on('data', (d) => { errBuf += String(d); });
  const cleanup = async () => {
    await fetch(`${baseUrl}/cleanup`, { method: 'POST', signal: AbortSignal.timeout(30_000) }).catch(() => {});
    if (dockerFilterArgs) cleanupDockerIds(listDockerContainerIds(dockerFilterArgs(srv.pid)));
    await delay(300);
  };
  try {
    if (!(await waitHttpOk(`${baseUrl}/healthz`, 25_000))) throw new Error(`${name} start failed: ${errBuf.slice(-400)}`);
    await delay(700);
    const idle = measureProcessTreeMemory(srv.pid);

    const runTurn = async (sid, prompt) => {
      const t0 = performance.now();
      const r = await fetch(`${baseUrl}/run`, {
        method: 'POST', headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ session_id: sid, prompt }),
        signal: AbortSignal.timeout(60_000),
      });
      const ms = performance.now() - t0;
      if (!r.ok) return { ok: false, ms };
      const j = await r.json();
      const out = String(j.output || '');
      return { ok: Boolean(j.ok) && (out.includes('BENCH_OK') || out.includes('STAY-180')), ms };
    };

    const w0 = await runTurn('warmup-0', 'Warmup STAY-180 USD 210');
    if (!w0.ok) throw new Error(`${name} warmup failed: ${errBuf.slice(-400)}`);
    await cleanup();

    const seq = [];
    for (let i = 0; i < seqRuns; i += 1) seq.push(await runTurn(`seq-${i}`, `Audit STAY-180 USD 210 #${i}`));
    const seqStats = summarizeDenoisedLatencies(seq.filter((x) => x.ok).map((x) => x.ms));
    await cleanup();

    const conc = {};
    for (const w of waves) {
      const sampler = createMemorySampler(srv.pid, 50);
      const t0 = performance.now();
      const res = await Promise.all(Array.from({ length: w }, (_, i) =>
        runTurn(`c${w}-${i}`, `Concurrent STAY-180 USD 210 c${w}-${i}`).catch(() => ({ ok: false, ms: 0 }))
      ));
      const wall = (performance.now() - t0) / 1000;
      const mem = sampler.stop();
      const dockMem = dockerFilterArgs ? measureDockerContainersMemoryMb(dockerFilterArgs(srv.pid)) : { count: 0, rssMb: 0 };
      const okList = res.filter((x) => x.ok);
      conc[`c${w}`] = {
        ok: `${okList.length}/${w}`,
        qps: Number((okList.length / wall).toFixed(2)),
        p50Ms: Number(percentile(okList.map((x) => x.ms), 50).toFixed(1)),
        peakRssMb: Number((mem.peakRssMb + dockMem.rssMb).toFixed(1)),
        hostPeakRssMb: mem.peakRssMb,
        containerRssMb: dockMem.rssMb,
        liveContainers: dockMem.count,
      };
      await cleanup();
    }

    const row = {
      name, layer: 'L3', isolation,
      noiseWindow: measureNoiseWindow(beforeEnv),
      coldStartP50Ms: Number(percentile(coldMs, 50).toFixed(1)),
      idleRssMb: idle.rssMb,
      seqOk: `${seq.filter((x) => x.ok).length}/${seqRuns}`,
      seqStats,
      concurrency: conc,
    };
    console.log(`  => cold=${row.coldStartP50Ms}ms idle=${row.idleRssMb}MB seqP50=${seqStats.p50Ms}ms conc=${JSON.stringify(conc)}`);
    return row;
  } finally {
    await cleanup();
    await stopChild(srv);
  }
}

async function main() {
  const lock = await acquireBenchLock();
  pinCurrentProcessToClientCores();
  const envAudit = await checkEnvironmentConstraints({ waitQuietSec: 5 });

  const fixturePath = path.join(os.tmpdir(), `u-bench-policy-${process.pid}.txt`);
  fs.writeFileSync(fixturePath, 'Policy STAY-180: max USD 180/night tax included; escalate overage to manual review.\n');
  const mock = await startMockLlmServer({ port: 0, firstTokenMs: 0, fixturePath });
  const tmpL1 = fs.mkdtempSync(path.join(os.tmpdir(), 'u-l1-'));

  const out = {
    generatedAt: new Date().toISOString(),
    environmentContract: {
      sutPinnedCores: envAudit.environment.sutPinnedCores,
      clientPinnedCores: envAudit.environment.clientPinnedCores,
      externalDbPinnedCores: '12-15',
      denoising: 'Raw P50/P95/P99 + Tukey IQR trimmedMeanMs + MAD + midRunNoise window',
    },
    envAudit,
    layer1: [],
    layer2: [],
    layer3: [],
  };

  const save = () => fs.writeFileSync(OUT_JSON, JSON.stringify(out, null, 2) + '\n');

  try {
    // ── Layer 1 (9 runtimes, all CCD0 0-7 pinned) ──
    out.layer1.push(await benchL1Http({
      name: 'Awaken SDK (Rust · In-Memory)', storage: 'In-Memory',
      cmd: SDK_BIN, args: [], extraEnv: { BENCH_STORE: 'inmem' }, mock, fixturePath,
    }));
    out.layer1.push(await benchL1Http({
      name: 'Awaken SDK (Rust · SQLite WAL)', storage: 'SQLite WAL',
      cmd: SDK_BIN, args: [], extraEnv: { BENCH_STORE: 'sqlite', BENCH_DATA_DIR: path.join(tmpL1, 'awaken-sql') }, mock, fixturePath,
    }));
    out.layer1.push(await benchL1Http({
      name: 'Awaken SDK (Rust · Local FS)', storage: 'Local FS (JSON)',
      cmd: SDK_BIN, args: [], extraEnv: { BENCH_STORE: 'fs', BENCH_DATA_DIR: path.join(tmpL1, 'awaken-fs') }, mock, fixturePath,
    }));
    out.layer1.push(await benchL1Http({
      name: 'Agno 3.3.4 (Python · In-Memory)', storage: 'In-Memory',
      cmd: PY_EXTRA, args: [path.join(__dirname, 'python-extra/agno_server.py')],
      extraEnv: { AGNO_STORAGE: 'memory' }, mock, fixturePath,
    }));
    out.layer1.push(await benchL1Http({
      name: 'Agno 3.3.4 (Python · SQLite)', storage: 'SQLite',
      cmd: PY_EXTRA, args: [path.join(__dirname, 'python-extra/agno_server.py')],
      extraEnv: { AGNO_STORAGE: 'sqlite', AGNO_DB_PATH: path.join(tmpL1, 'agno.db') }, mock, fixturePath,
    }));
    out.layer1.push(await benchL1Http({
      name: 'LangChain Deep Agents / LangGraph (Python · In-Memory)', storage: 'MemorySaver',
      cmd: PY_DEEP, args: [PY_DEEP_SRV], extraEnv: { BENCH_PERSISTENCE: 'memory' }, mock, fixturePath,
    }));
    out.layer1.push(await benchL1Http({
      name: 'LangChain Deep Agents / LangGraph (Python · SQLite)', storage: 'AsyncSqliteSaver (WAL)',
      cmd: PY_DEEP, args: [PY_DEEP_SRV], extraEnv: { BENCH_PERSISTENCE: 'sqlite' }, mock, fixturePath,
    }));
    out.layer1.push(await benchL1Http({
      name: 'Mastra (Node.js/TS · In-Memory)', storage: 'In-Memory Map',
      cmd: process.execPath, args: [MASTRA_SRV], mock, fixturePath,
    }));
    out.layer1.push(await benchL1Http({
      name: 'Pi Coding Agent (Node.js/TS · File Sessions)', storage: 'JSONL Files',
      cmd: process.execPath, args: [PI_SRV], extraEnv: { BENCH_PERSISTENCE: 'file' }, mock, fixturePath,
    }));
    save();

    // ── Layer 2 (Full-Stack Control Planes, all CCD0 0-7 pinned) ──
    out.layer2.push(await benchAwakenAllInOneL2(mock));
    out.layer2.push(await benchLangGraphServerL2(mock));
    out.layer2.push(await benchDeerFlowL2(mock));
    save();

    // ── Layer 3 (8 Sandbox Runtimes, all CCD0 0-7 pinned) ──
    out.layer3.push(await benchAwakenSandboxL3(mock, {
      name: 'Awaken All-in-One (+Bubblewrap Cold · pool=0)',
      sandboxTier: 'namespace',
      extraToml: [],
      concLevels: [10, 25],
      seqCount: 8,
      idleCheckMs: 3500,
    }));
    out.layer3.push(await benchAwakenSandboxL3(mock, {
      name: 'Awaken All-in-One (+Warm Bubblewrap Pool=6 + Idle Reap · Opt #4)',
      sandboxTier: 'namespace',
      extraToml: [
        'sandbox_warm_pool_size = 6',
        'sandbox_warm_pool_total_size = 12',
        'sandbox_warm_pool_idle_ttl_secs = 60',
        'container_hand_idle_secs = 3',
      ],
      concLevels: [10, 25],
      seqCount: 8,
      waitWarmMs: 500,
      idleCheckMs: 4000,
    }));
    out.layer3.push(await benchAwakenSandboxL3(mock, {
      name: 'Awaken All-in-One (+Docker Cold · awaken-sandbox:local)',
      sandboxTier: 'docker',
      extraToml: ['container_image = "awaken-sandbox:local"', 'sandbox_warm_pool_size = 0', 'container_hand_idle_secs = 5'],
      concLevels: [4],
      seqCount: 4,
    }));
    out.layer3.push(await benchAwakenSandboxL3(mock, {
      name: 'Awaken All-in-One (+Docker WarmPool=4 · awaken-sandbox:local)',
      sandboxTier: 'docker',
      extraToml: ['container_image = "awaken-sandbox:local"', 'sandbox_warm_pool_size = 4', 'sandbox_warm_pool_total_size = 8', 'container_hand_idle_secs = 5'],
      concLevels: [4],
      seqCount: 4,
      waitWarmMs: 3000,
    }));
    out.layer3.push(await benchSandboxedHttpL3({
      name: 'Pi Agent + Anthropic sandbox-runtime (bwrap)',
      isolation: 'Per-tool Bubblewrap Linux Namespace (@anthropic-ai/sandbox-runtime)',
      cmd: process.execPath, args: [PI_BWRAP_SRV], mock, fixturePath,
      seqRuns: 8, waves: [10, 25],
    }));
    out.layer3.push(await benchOpenSandboxL3(mock));
    out.layer3.push(await benchSandboxedHttpL3({
      name: 'Microsoft AutoGen 0.7 (DockerCommandLineCodeExecutor)',
      isolation: 'Per-session Docker container (python:3-slim)',
      cmd: PY_SBX, args: [AUTOGEN_SRV], mock, fixturePath,
      dockerFilterArgs: (pid) => ['--filter', `name=bench-autogen-${pid}-`],
      seqRuns: 6, waves: [10],
    }));
    out.layer3.push(await benchSandboxedHttpL3({
      name: 'HuggingFace Smolagents 1.26 (Docker Sandbox)',
      isolation: 'Per-session Docker container (python:3-slim, --network=none, --cap-drop=ALL)',
      cmd: PY_SBX, args: [SMOL_SRV], mock, fixturePath,
      dockerFilterArgs: (pid) => ['--filter', `label=bench_owner=smolagents-${pid}`],
      seqRuns: 6, waves: [10],
    }));

    out.overallNoiseWindow = measureNoiseWindow(envAudit.environment);
    save();
    console.log(`\n=== UNIFIED 4-LAYER SUITE (L1/L2/L3) COMPLETE -> ${OUT_JSON} ===`);
  } finally {
    await mock.close();
    fs.rmSync(tmpL1, { recursive: true, force: true });
    try { fs.rmSync(fixturePath, { force: true }); } catch {}
    lock.release();
  }
}

main().catch((err) => {
  console.error('UNIFIED_BENCH_FAILED:', err);
  process.exit(1);
});
