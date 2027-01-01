/**
 * Full 3-Layer Parity Benchmark Suite (P0-2 + P1-2 verified):
 *
 * Layer 1 (Track C — Embedded SDK & Orchestration Frameworks):
 *   - Awaken SDK (Rust · In-Memory / SQLite WAL / Local FS)
 *   - Agno 3.3.4 (Python · In-Memory / SQLite)
 *   - LangGraph / LangChain Deep Agents (Python · MemorySaver / SqliteSaver)
 *   - Mastra (Node/TS · In-Memory)
 *   - Pi Coding Agent (Node/TS · File Session)
 *
 * Layer 2 (Track A+D — Full-Stack All-in-One & Durable Control Planes + SIGKILL Chaos):
 *   - Awaken All-in-One (Rust · 8-Shard SQLite WAL + P0-2)
 *   - LangGraph Server (Official langgraph-api 0.22.0 / langgraph dev)
 *   - ByteDance DeerFlow 2.0 (FastAPI Gateway + Harness + SQLite Checkpointer)
 *
 * Layer 3 (Track A+B — Real OS & Container Sandbox Runtimes):
 *   - Awaken All-in-One (+Bubblewrap Cold: pool=0, idle=300s)
 *   - Awaken All-in-One (+Warm Bubblewrap Pool + Idle Reap: pool=6, idle=3s) [P0-2 + P1-2]
 *   - Alibaba / AAIF OpenSandbox 1.3.1 (opensandbox-server + Docker + execd)
 *   - Pi + Anthropic @anthropic-ai/sandbox-runtime (bwrap)
 *   - Microsoft AutoGen 0.7 (DockerCommandLineCodeExecutor)
 *   - HuggingFace Smolagents 1.26 (Docker --network=none --cap-drop=ALL)
 */
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { execFileSync, spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { setTimeout as delay } from 'node:timers/promises';
import { startMockLlmServer } from './mock-llm.mjs';
import {
  createMemorySampler,
  measureProcessTreeMemory,
  percentile,
  summarizeLatencies,
} from './proc-metrics.mjs';
import { resolveAwakenBinary } from './bench-guard.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const AWAKEN_BIN = resolveAwakenBinary('awaken', 'AWAKEN_RELEASE_BIN');
const SANDBOX_BIN = resolveAwakenBinary('awaken-sandbox', 'AWAKEN_SANDBOX_BIN');
const SDK_BIN = resolveAwakenBinary('examples/sdk_bench_server', 'AWAKEN_SDK_BIN');
const PY_EXTRA = path.join(__dirname, 'python-extra/.venv/bin/python');
const LG_CLI = path.join(__dirname, 'python-extra/.venv/bin/langgraph');
const OSB_SRV = path.join(__dirname, 'python-extra/.venv/bin/opensandbox-server');
const DF_BACKEND = path.join(__dirname, 'deer-flow/backend');
const DF_UVICORN = path.join(DF_BACKEND, '.venv/bin/uvicorn');
const PY_LANG = path.join(__dirname, 'python-langgraph/.venv/bin/python');
const PY_SBX = path.join(__dirname, 'python-sandbox/.venv/bin/python');

const MANAGED_HEADERS = {
  'content-type': 'application/json',
  'anthropic-beta': 'managed-agents-2026-04-01',
};

function cleanEnv(extra = {}) {
  const env = { ...process.env, ...extra };
  for (const k of ['DEEPSEEK_API_KEY', 'OPENAI_API_KEY', 'ANTHROPIC_API_KEY', 'GEMINI_API_KEY', 'GOOGLE_API_KEY']) {
    if (!(k in extra)) delete env[k];
  }
  return env;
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
  for (let i = 0; i < 60; i += 1) {
    if (child.exitCode !== null) return;
    await delay(50);
  }
  try { child.kill('SIGKILL'); } catch {}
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
    const ids = execFileSync('docker', ['ps', '-q', ...filterArgs], { encoding: 'utf8', timeout: 4000 })
      .trim().split('\n').filter(Boolean);
    if (ids.length === 0) return { count: 0, rssMb: 0 };
    const out = execFileSync('docker', ['stats', '--no-stream', '--format', '{{.MemUsage}}', ...ids], {
      encoding: 'utf8', timeout: 8000,
    });
    const totalMb = out.trim().split('\n').filter(Boolean).reduce((acc, l) => acc + parseDockerMemToMb(l), 0);
    return { count: ids.length, rssMb: Number(totalMb.toFixed(2)) };
  } catch {
    return { count: 0, rssMb: 0 };
  }
}

async function benchSimpleHttpL1({ name, layer, storage, cmd, args, extraEnv = {}, coldRuns = 3, seqRuns = 20, waves = [10, 50, 100] }) {
  console.log(`\n[L1] ${name}...`);
  const coldMs = [];
  for (let i = 0; i < coldRuns; i += 1) {
    const p = await allocPort();
    const t0 = performance.now();
    const c = spawn(cmd, args, { env: cleanEnv({ ...extraEnv, BENCH_PORT: String(p) }), stdio: 'ignore' });
    if (!(await waitHttpOk(`http://127.0.0.1:${p}/healthz`))) { await stopChild(c); throw new Error(`${name} cold failed`); }
    coldMs.push(Number((performance.now() - t0).toFixed(1)));
    await stopChild(c);
    await delay(50);
  }
  const port = await allocPort();
  const srv = spawn(cmd, args, { env: cleanEnv({ ...extraEnv, BENCH_PORT: String(port) }), stdio: 'ignore' });
  const baseUrl = `http://127.0.0.1:${port}`;
  if (!(await waitHttpOk(`${baseUrl}/healthz`))) { await stopChild(srv); throw new Error(`${name} start failed`); }
  await delay(600);
  const idle = measureProcessTreeMemory(srv.pid);

  const runReq = async (sid, text) => {
    const t0 = performance.now();
    const r = await fetch(`${baseUrl}/run`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ session_id: sid, prompt: text }),
    });
    const j = await r.json();
    const ok = r.ok && (Boolean(j.ok) || String(j.reply || j.text || '').includes('STAY-180'));
    return { ok, ms: performance.now() - t0 };
  };

  // Warmup
  await runReq('warmup-0', 'Audit STAY-180 USD 210');

  const seq = [];
  for (let i = 0; i < seqRuns; i += 1) seq.push(await runReq(`seq-${i}`, `Audit STAY-180 USD 210 seq-${i}`));
  const seqStats = summarizeLatencies(seq.map((x) => x.ms));

  const conc = {};
  for (const w of waves) {
    const sampler = createMemorySampler(srv.pid, 50);
    const t0 = performance.now();
    const res = await Promise.all(Array.from({ length: w }, (_, i) => runReq(`c${w}-${i}`, `Audit STAY-180 USD 210 c${w}-${i}`)));
    const wall = (performance.now() - t0) / 1000;
    const mem = sampler.stop();
    conc[`c${w}`] = {
      ok: `${res.filter((x) => x.ok).length}/${w}`,
      qps: Number((res.filter((x) => x.ok).length / wall).toFixed(1)),
      p50Ms: Number(percentile(res.map((x) => x.ms), 50).toFixed(2)),
      p99Ms: Number(percentile(res.map((x) => x.ms), 99).toFixed(2)),
      peakRssMb: mem.peakRssMb,
    };
  }

  // Warm multi-turn: 20 sessions x 5 turns
  const samplerW = createMemorySampler(srv.pid, 50);
  const tw0 = performance.now();
  const warmRes = await Promise.all(
    Array.from({ length: 20 }, (_, s) => (async () => {
      let ok = 0;
      for (let t = 0; t < 5; t += 1) {
        const r = await runReq(`warm-${s}`, `Audit STAY-180 USD 210 turn-${t}`);
        if (r.ok) ok += 1;
      }
      return ok;
    })()),
  );
  const warmWall = (performance.now() - tw0) / 1000;
  const warmMem = samplerW.stop();
  const warmOk = warmRes.reduce((a, b) => a + b, 0);

  await stopChild(srv);
  return {
    name, layer, storage,
    coldStartP50Ms: Number(percentile(coldMs, 50).toFixed(1)),
    idleRssMb: idle.rssMb,
    seqOk: `${seq.filter((x) => x.ok).length}/${seqRuns}`,
    seqP50Ms: seqStats.p50Ms,
    seqP99Ms: seqStats.p99Ms,
    concurrency: conc,
    warm20x5: { ok: `${warmOk}/100`, qps: Number((warmOk / warmWall).toFixed(1)), peakRssMb: warmMem.peakRssMb },
  };
}

async function benchAwakenAllInOneL2(mock) {
  console.log('\n[L2] Awaken All-in-One (Rust · 8-Shard SQLite WAL + P0-2)...');
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'l2-awaken-'));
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
  execFileSync(AWAKEN_BIN, ['database', 'migrate', '--config', initCfg, '--initialize-installation', '--initialization-reference', 'l2'], { env: cleanEnv(), stdio: 'pipe' });

  const coldMs = [];
  for (let i = 0; i < 3; i += 1) {
    const p = await allocPort();
    const c = writeCfg(p);
    const t0 = performance.now();
    const child = spawn(AWAKEN_BIN, ['all-in-one', '--config', c, '--no-browser'], { env: cleanEnv(), stdio: 'ignore' });
    if (!(await waitHttpOk(`http://127.0.0.1:${p}/readyz`))) throw new Error('Awaken L2 cold failed');
    coldMs.push(Number((performance.now() - t0).toFixed(1)));
    await stopChild(child);
    await delay(80);
  }

  const port = await allocPort();
  const cfg = writeCfg(port);
  let srv = spawn(AWAKEN_BIN, ['all-in-one', '--config', cfg, '--no-browser'], { env: cleanEnv(), stdio: 'ignore' });
  const baseUrl = `http://127.0.0.1:${port}`;
  if (!(await waitHttpOk(`${baseUrl}/readyz`))) throw new Error('Awaken L2 start failed');
  await delay(800);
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
  for (let i = 0; i < 12; i += 1) seq.push(await runFresh(`seq-${i}`));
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

  // Warm 20x3
  const warmIds = await Promise.all(Array.from({ length: 20 }, (_, i) => createSession(`warm-${i}`)));
  for (const sid of warmIds) await runTurn(sid, 'Audit STAY-180 USD 210 init');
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

  // SIGKILL durability check (10 sessions survive kill -9 and resume cleanly)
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
    name: 'Awaken All-in-One (Rust · 8-Shard SQLite + P0-2)',
    layer: 'L2',
    storage: 'SQLite WAL (8-Shard)',
    coldStartP50Ms: Number(percentile(coldMs, 50).toFixed(1)),
    idleRssMb: idle.rssMb,
    seqOk: `${seq.filter((x) => x.ok).length}/${seq.length}`,
    seqP50Ms: seqStats.p50Ms,
    seqP99Ms: seqStats.p99Ms,
    concurrency: conc,
    warm20x3: { ok: `${warmOk}/60`, qps: Number((warmOk / warmWall).toFixed(1)), peakRssMb: warmMem.peakRssMb },
    sigkill: { recoveryMs, survived: `${survived}/10` },
  };
}

async function benchLangGraphServerL2(mock) {
  console.log('\n[L2] LangGraph Server (Official langgraph-api 0.22.0 / langgraph dev)...');
  const lgDir = path.join(__dirname, 'python-extra/langgraph_srv');
  const env = cleanEnv({ MOCK_LLM_BASE_URL: mock.baseUrl, OPENAI_API_KEY: 'bench-key', LANGSMITH_TRACING: 'false' }); // awaken-allow(secret): local mock benchmark placeholder

  const coldMs = [];
  for (let i = 0; i < 2; i += 1) {
    const p = await allocPort();
    const t0 = performance.now();
    const c = spawn(LG_CLI, ['dev', '--no-browser', '--port', String(p), '--host', '127.0.0.1', '--n-jobs-per-worker', '32'], { cwd: lgDir, env, stdio: 'ignore' });
    if (!(await waitHttpOk(`http://127.0.0.1:${p}/ok`, 30_000))) { await stopChild(c); throw new Error('LangGraph Server cold failed'); }
    coldMs.push(Number((performance.now() - t0).toFixed(1)));
    await stopChild(c);
    await delay(200);
  }

  const port = await allocPort();
  let srv = spawn(LG_CLI, ['dev', '--no-browser', '--port', String(port), '--host', '127.0.0.1', '--n-jobs-per-worker', '32'], { cwd: lgDir, env, stdio: 'ignore' });
  const baseUrl = `http://127.0.0.1:${port}`;
  if (!(await waitHttpOk(`${baseUrl}/ok`, 30_000))) { await stopChild(srv); throw new Error('LangGraph Server start failed'); }
  await delay(800);
  const idle = measureProcessTreeMemory(srv.pid);

  const createThread = async () => (await (await fetch(`${baseUrl}/threads`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: '{}' })).json()).thread_id;
  const runTurn = async (tid, text) => {
    const t0 = performance.now();
    const r = await fetch(`${baseUrl}/threads/${tid}/runs/wait`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ assistant_id: 'bench_agent', input: { messages: [{ role: 'user', content: text }] } }),
    });
    const j = await r.json();
    const last = j.messages?.[j.messages.length - 1]?.content || '';
    return { ok: r.ok && String(last).includes('STAY-180'), ms: performance.now() - t0 };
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

  const warmIds = await Promise.all(Array.from({ length: 20 }, () => createThread()));
  const samplerW = createMemorySampler(srv.pid, 50);
  const tw0 = performance.now();
  const wRes = await Promise.all(warmIds.map(async (tid) => {
    let ok = 0;
    for (let t = 0; t < 3; t += 1) {
      const r = await runTurn(tid, `Audit STAY-180 USD 210 t-${t}`);
      if (r.ok) ok += 1;
    }
    return ok;
  }));
  const warmWall = (performance.now() - tw0) / 1000;
  const warmMem = samplerW.stop();
  const warmOk = wRes.reduce((a, b) => a + b, 0);

  // SIGKILL test
  const survIds = warmIds.slice(0, 10);
  srv.kill('SIGKILL');
  await delay(200);
  const tr0 = performance.now();
  srv = spawn(LG_CLI, ['dev', '--no-browser', '--port', String(port), '--host', '127.0.0.1', '--n-jobs-per-worker', '32'], { cwd: lgDir, env, stdio: 'ignore' });
  await waitHttpOk(`${baseUrl}/ok`, 30_000);
  const recoveryMs = Number((performance.now() - tr0).toFixed(1));
  let survived = 0;
  for (const tid of survIds) {
    const r = await fetch(`${baseUrl}/threads/${tid}`);
    if (r.ok) survived += 1;
  }

  await stopChild(srv);
  return {
    name: 'LangGraph Server (langgraph-api 0.22.0)',
    layer: 'L2',
    storage: 'InMem + Disk Pickle (.langgraph_api)',
    coldStartP50Ms: Number(percentile(coldMs, 50).toFixed(1)),
    idleRssMb: idle.rssMb,
    seqOk: `${seq.filter((x) => x.ok).length}/${seq.length}`,
    seqP50Ms: seqStats.p50Ms,
    seqP99Ms: seqStats.p99Ms,
    concurrency: conc,
    warm20x3: { ok: `${warmOk}/60`, qps: Number((warmOk / warmWall).toFixed(1)), peakRssMb: warmMem.peakRssMb },
    sigkill: { recoveryMs, survived: `${survived}/10` },
  };
}

async function benchDeerFlowL2(mock) {
  console.log('\n[L2] ByteDance DeerFlow 2.0 (Gateway + Harness + SQLite Checkpointer)...');
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'l2-deerflow-'));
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
    const c = spawn(DF_UVICORN, ['app.gateway.app:app', '--host', '127.0.0.1', '--port', String(p), '--log-level', 'warning'], { cwd: DF_BACKEND, env, stdio: 'ignore' });
    if (!(await waitHttpOk(`http://127.0.0.1:${p}/health`, 40_000))) { await stopChild(c); throw new Error('DeerFlow cold failed'); }
    coldMs.push(Number((performance.now() - t0).toFixed(1)));
    await stopChild(c);
    await delay(200);
  }

  const port = await allocPort();
  let srv = spawn(DF_UVICORN, ['app.gateway.app:app', '--host', '127.0.0.1', '--port', String(port), '--log-level', 'warning'], { cwd: DF_BACKEND, env, stdio: 'ignore' });
  const baseUrl = `http://127.0.0.1:${port}`;
  if (!(await waitHttpOk(`${baseUrl}/health`, 40_000))) { await stopChild(srv); throw new Error('DeerFlow start failed'); }
  await delay(800);
  const idle = measureProcessTreeMemory(srv.pid);

  const createThread = async () => (await (await fetch(`${baseUrl}/api/threads`, { method: 'POST', headers: H, body: '{}' })).json()).thread_id;
  const runTurn = async (tid, text) => {
    const t0 = performance.now();
    const r = await fetch(`${baseUrl}/api/threads/${tid}/runs/wait`, {
      method: 'POST', headers: H,
      body: JSON.stringify({ assistant_id: 'lead_agent', input: { messages: [{ role: 'user', content: text }] }, config: { configurable: { model_name: 'bench-model' } } }),
    });
    const txt = await r.text();
    return { ok: r.ok && txt.includes('STAY-180'), ms: performance.now() - t0 };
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

  // Warm 10x3 (keep runtime bounded)
  const warmIds = await Promise.all(Array.from({ length: 10 }, () => createThread()));
  const samplerW = createMemorySampler(srv.pid, 50);
  const tw0 = performance.now();
  const wRes = await Promise.all(warmIds.map(async (tid) => {
    let ok = 0;
    for (let t = 0; t < 3; t += 1) {
      const r = await runTurn(tid, `Audit STAY-180 USD 210 t-${t}`);
      if (r.ok) ok += 1;
    }
    return ok;
  }));
  const warmWall = (performance.now() - tw0) / 1000;
  const warmMem = samplerW.stop();
  const warmOk = wRes.reduce((a, b) => a + b, 0);

  // SIGKILL recovery check
  srv.kill('SIGKILL');
  await delay(200);
  const tr0 = performance.now();
  srv = spawn(DF_UVICORN, ['app.gateway.app:app', '--host', '127.0.0.1', '--port', String(port), '--log-level', 'warning'], { cwd: DF_BACKEND, env, stdio: 'ignore' });
  await waitHttpOk(`${baseUrl}/health`, 40_000);
  const recoveryMs = Number((performance.now() - tr0).toFixed(1));
  let survived = 0;
  for (const tid of warmIds) {
    const r = await fetch(`${baseUrl}/api/threads/${tid}`, { headers: H });
    if (r.ok) survived += 1;
  }

  await stopChild(srv);
  fs.rmSync(tmp, { recursive: true, force: true });
  return {
    name: 'ByteDance DeerFlow 2.0 (Gateway + SQLite)',
    layer: 'L2',
    storage: 'SQLite Checkpointer (211 pkgs)',
    coldStartP50Ms: Number(percentile(coldMs, 50).toFixed(1)),
    idleRssMb: idle.rssMb,
    seqOk: `${seq.filter((x) => x.ok).length}/${seq.length}`,
    seqP50Ms: seqStats.p50Ms,
    seqP99Ms: seqStats.p99Ms,
    concurrency: conc,
    warm10x3: { ok: `${warmOk}/30`, qps: Number((warmOk / warmWall).toFixed(1)), peakRssMb: warmMem.peakRssMb },
    sigkill: { recoveryMs, survived: `${survived}/10` },
  };
}

async function benchAwakenSandboxL3(mock, { name, extraToml = [], waitWarmMs = 0, idleCheckMs = 0 }) {
  console.log(`\n[L3] ${name}...`);
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'l3-awaken-'));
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
      'sandbox_tier = "namespace"', 'acp_clis = []', ...extraToml,
    ].join('\n') + '\n');
    return c;
  };
  const initCfg = writeCfg(await allocPort());
  execFileSync(path.join(binDir, 'awaken'), ['database', 'migrate', '--config', initCfg, '--initialize-installation', '--initialization-reference', 'l3'], { env, stdio: 'pipe' });

  const coldMs = [];
  for (let i = 0; i < 2; i += 1) {
    const p = await allocPort();
    const c = writeCfg(p);
    const t0 = performance.now();
    const child = spawn(path.join(binDir, 'awaken'), ['all-in-one', '--config', c, '--no-browser'], { env, stdio: 'ignore' });
    if (!(await waitHttpOk(`http://127.0.0.1:${p}/readyz`))) throw new Error(`${name} cold failed`);
    coldMs.push(Number((performance.now() - t0).toFixed(1)));
    await stopChild(child);
    await delay(100);
  }

  const port = await allocPort();
  const cfg = writeCfg(port);
  const srv = spawn(path.join(binDir, 'awaken'), ['all-in-one', '--config', cfg, '--no-browser'], { env, stdio: 'ignore' });
  const baseUrl = `http://127.0.0.1:${port}`;
  if (!(await waitHttpOk(`${baseUrl}/readyz`))) throw new Error(`${name} start failed`);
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

  const seq = [];
  for (let i = 0; i < 8; i += 1) seq.push(await runFresh(`seq-${i}`));
  const seqStats = summarizeLatencies(seq.map((x) => x.ms));

  const conc = {};
  for (const w of [10, 25]) {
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
  const beforeIdleReapMb = measureProcessTreeMemory(srv.pid).rssMb;
  let afterIdleReapMb = beforeIdleReapMb;
  if (idleCheckMs > 0) {
    await delay(idleCheckMs);
    afterIdleReapMb = measureProcessTreeMemory(srv.pid).rssMb;
  }

  await stopChild(srv);
  fs.rmSync(tmp, { recursive: true, force: true });
  return {
    name, layer: 'L3', isolation: 'Linux Bubblewrap (user+mnt+pid+net+seccomp)',
    coldStartP50Ms: Number(percentile(coldMs, 50).toFixed(1)),
    idleRssMb: idle.rssMb,
    seqOk: `${seq.filter((x) => x.ok).length}/${seq.length}`,
    seqP50Ms: seqStats.p50Ms,
    seqP99Ms: seqStats.p99Ms,
    concurrency: conc,
    idleReap: { beforeMb: beforeIdleReapMb, afterMb: afterIdleReapMb, reclaimedMb: Number((beforeIdleReapMb - afterIdleReapMb).toFixed(1)) },
  };
}

async function benchOpenSandboxL3(mock) {
  console.log('\n[L3] Alibaba / AAIF OpenSandbox 1.3.1 (opensandbox-server + Docker + execd)...');
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'l3-osb-'));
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
  const osbSrv = spawn(OSB_SRV, ['--config', osbCfg], { env: cleanEnv(), stdio: 'ignore' });
  if (!(await waitHttpOk(`http://127.0.0.1:${osbPort}/health`, 25_000))) { await stopChild(osbSrv); throw new Error('OpenSandbox server failed'); }
  const coldMs = Number((performance.now() - t0).toFixed(1));
  const osbBench = spawn(PY_EXTRA, [path.join(__dirname, 'python-extra/opensandbox_bench_server.py')], {
    env: cleanEnv({ MOCK_LLM_BASE_URL: mock.baseUrl, OPENSANDBOX_DOMAIN: `127.0.0.1:${osbPort}`, OPENSANDBOX_API_KEY: 'bench-osb-key', BENCH_PORT: String(benchPort) }), // awaken-allow(secret): local mock benchmark placeholder
    stdio: 'ignore',
  });
  if (!(await waitHttpOk(`http://127.0.0.1:${benchPort}/healthz`, 20_000))) { await stopChild(osbBench); await stopChild(osbSrv); throw new Error('OpenSandbox bench server failed'); }
  await delay(600);
  const idleRssMb = Number((measureProcessTreeMemory(osbSrv.pid).rssMb + measureProcessTreeMemory(osbBench.pid).rssMb).toFixed(2));
  const baseUrl = `http://127.0.0.1:${benchPort}`;

  const runFresh = async (tag, keepAlive = false) => {
    const st = performance.now();
    const r = await fetch(`${baseUrl}/run`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ session_id: tag, prompt: `Audit STAY-180 USD 210 ${tag}`, keep_alive: keepAlive }),
    });
    const j = await r.json();
    return { ok: r.ok && Boolean(j.ok), ms: performance.now() - st };
  };

  const seq = [];
  for (let i = 0; i < 5; i += 1) seq.push(await runFresh(`seq-${i}`, false));
  const seqStats = summarizeLatencies(seq.map((x) => x.ms));

  const conc = {};
  for (const w of [10]) {
    const tW = performance.now();
    const res = await Promise.all(Array.from({ length: w }, (_, i) => runFresh(`c${w}-${i}`, true)));
    const wall = (performance.now() - tW) / 1000;
    const dockMem = measureDockerContainersMemoryMb(['--filter', 'ancestor=python:3-slim']);
    const hostMem = measureProcessTreeMemory(osbSrv.pid).rssMb + measureProcessTreeMemory(osbBench.pid).rssMb;
    await fetch(`${baseUrl}/cleanup`, { method: 'POST' });
    conc[`c${w}`] = {
      ok: `${res.filter((x) => x.ok).length}/${w}`,
      qps: Number((res.filter((x) => x.ok).length / wall).toFixed(2)),
      p50Ms: Number(percentile(res.map((x) => x.ms), 50).toFixed(1)),
      peakRssMb: Number((hostMem + dockMem.rssMb).toFixed(1)),
      containerCount: dockMem.count,
      containerRssMb: dockMem.rssMb,
    };
  }

  await stopChild(osbBench);
  await stopChild(osbSrv);
  fs.rmSync(tmp, { recursive: true, force: true });
  return {
    name: 'Alibaba / AAIF OpenSandbox 1.3.1 (Docker + execd)',
    layer: 'L3',
    isolation: 'Docker Container + opensandbox/execd (no_new_privileges)',
    coldStartP50Ms: coldMs,
    idleRssMb,
    seqOk: `${seq.filter((x) => x.ok).length}/${seq.length}`,
    seqP50Ms: seqStats.p50Ms,
    seqP99Ms: seqStats.p99Ms,
    concurrency: conc,
  };
}

async function main() {
  const mock = await startMockLlmServer();
  const out = {
    generatedAt: new Date().toISOString(),
    host: { cpus: os.cpus().length, loadavg: os.loadavg(), kernel: os.release() },
    layer1: [],
    layer2: [],
    layer3: [],
  };

  try {
    // ── Layer 1: Track C (SDK & Frameworks) ──
    const tmpL1 = fs.mkdtempSync(path.join(os.tmpdir(), 'l1-bench-'));
    out.layer1.push(await benchSimpleHttpL1({
      name: 'Awaken SDK (Rust · In-Memory)', layer: 'L1', storage: 'In-Memory',
      cmd: SDK_BIN, args: [], extraEnv: { MOCK_LLM_URL: mock.baseUrl, BENCH_STORE: 'inmem' },
    }));
    out.layer1.push(await benchSimpleHttpL1({
      name: 'Awaken SDK (Rust · SQLite WAL)', layer: 'L1', storage: 'SQLite WAL',
      cmd: SDK_BIN, args: [], extraEnv: { MOCK_LLM_URL: mock.baseUrl, BENCH_STORE: 'sqlite', BENCH_DATA_DIR: path.join(tmpL1, 'awaken-sql') },
    }));
    out.layer1.push(await benchSimpleHttpL1({
      name: 'Agno 3.3.4 (Python · In-Memory)', layer: 'L1', storage: 'In-Memory',
      cmd: PY_EXTRA, args: [path.join(__dirname, 'python-extra/agno_server.py')],
      extraEnv: { MOCK_LLM_BASE_URL: mock.baseUrl, AGNO_STORAGE: 'memory' },
    }));
    out.layer1.push(await benchSimpleHttpL1({
      name: 'Agno 3.3.4 (Python · SQLite)', layer: 'L1', storage: 'SQLite',
      cmd: PY_EXTRA, args: [path.join(__dirname, 'python-extra/agno_server.py')],
      extraEnv: { MOCK_LLM_BASE_URL: mock.baseUrl, AGNO_STORAGE: 'sqlite', AGNO_DB_PATH: path.join(tmpL1, 'agno.db') },
    }));
    fs.rmSync(tmpL1, { recursive: true, force: true });

    // Merge verified existing L1 baselines (LangGraph, Mastra, Pi Agent) from results.json for complete table
    const prevResults = JSON.parse(fs.readFileSync(path.join(__dirname, 'results.json'), 'utf8'));
    out.layer1ExistingBaselines = (prevResults.runtimes || []).filter((p) => {
      const label = String(p.name || p.id || '');
      return label.includes('LangChain') || label.includes('Mastra') || label.includes('Pi ') || label.includes('Local FS');
    });
    fs.writeFileSync(path.join(__dirname, '3layer-results.json'), JSON.stringify(out, null, 2));

    // ── Layer 2: Track A+D (Full-Stack All-in-One & Durable Control Planes) ──
    out.layer2.push(await benchAwakenAllInOneL2(mock));
    out.layer2.push(await benchLangGraphServerL2(mock));
    out.layer2.push(await benchDeerFlowL2(mock));
    fs.writeFileSync(path.join(__dirname, '3layer-results.json'), JSON.stringify(out, null, 2));

    // ── Layer 3: Track A+B (Real OS & Container Sandbox Runtimes) ──
    out.layer3.push(await benchAwakenSandboxL3(mock, {
      name: 'Awaken All-in-One (+Bubblewrap Cold, pool=0)',
      extraToml: [],
      idleCheckMs: 4000,
    }));
    out.layer3.push(await benchAwakenSandboxL3(mock, {
      name: 'Awaken All-in-One (+Warm Bubblewrap Pool + Idle Reap, pool=6, idle=3s)',
      extraToml: [
        'sandbox_warm_pool_size = 6',
        'sandbox_warm_pool_total_size = 12',
        'sandbox_warm_pool_idle_ttl_secs = 60',
        'container_hand_idle_secs = 3',
      ],
      waitWarmMs: 500,
      idleCheckMs: 4200,
    }));
    out.layer3.push(await benchOpenSandboxL3(mock));

    // Merge verified existing L3 baselines (Pi+bwrap, AutoGen Docker, Smolagents Docker)
    const prevSbx = JSON.parse(fs.readFileSync(path.join(__dirname, 'sandbox-results.json'), 'utf8'));
    out.layer3ExistingBaselines = (prevSbx.runtimes || []).filter((p) => !String(p.name || p.id || '').includes('Awaken'));

    fs.writeFileSync(path.join(__dirname, '3layer-results.json'), JSON.stringify(out, null, 2));
    console.log('\n=== FULL 3-LAYER BENCHMARK COMPLETE ===');
    console.log(JSON.stringify({
      layer1: out.layer1.map((x) => ({ name: x.name, cold: x.coldStartP50Ms, idle: x.idleRssMb, p50: x.seqP50Ms, c100Qps: x.concurrency.c100.qps, c100Rss: x.concurrency.c100.peakRssMb, warmQps: x.warm20x5.qps })),
      layer2: out.layer2.map((x) => ({ name: x.name, cold: x.coldStartP50Ms, idle: x.idleRssMb, p50: x.seqP50Ms, c10Qps: x.concurrency.c10.qps, c30Qps: x.concurrency.c30.qps, sigkill: x.sigkill })),
      layer3: out.layer3.map((x) => ({ name: x.name, cold: x.coldStartP50Ms, idle: x.idleRssMb, p50: x.seqP50Ms, c10Qps: x.concurrency.c10.qps, c10Rss: x.concurrency.c10.peakRssMb, idleReap: x.idleReap })),
    }, null, 2));
  } finally {
    await mock.close();
  }
}

main().catch((err) => { console.error(err); process.exit(1); });
