/**
 * Layer-3 Real OS & Container Sandbox Parity Benchmark Suite:
 *   1. Awaken All-in-One (Rust · SQLite + Per-Session Bubblewrap Linux Namespace Sandbox)
 *   2. Pi Coding Agent + Anthropic @anthropic-ai/sandbox-runtime (Node.js · Bubblewrap)
 *   3. Microsoft AutoGen 0.7 (Python · Official DockerCommandLineCodeExecutor, per-session container)
 *   4. HuggingFace Smolagents 1.26 (Python · Per-Session Docker Container Sandbox, --network=none --cap-drop=ALL)
 *
 * Captures BOTH host process-tree VmRSS (/proc/<pid>/status) AND live Docker container
 * cgroup memory (`docker stats --no-stream`) so container RAM is never hidden behind dockerd.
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
const PY_SBX_BIN = path.join(__dirname, 'python-sandbox/.venv/bin/python');
const AUTOGEN_SERVER = path.join(__dirname, 'python-sandbox/autogen_docker_server.py');
const SMOL_SERVER = path.join(__dirname, 'python-sandbox/smolagents_docker_server.py');
const PI_BWRAP_SERVER = path.join(__dirname, 'node-pi/server-bwrap.mjs');

const COLD_RUNS = 3;
const SEQ_RUNS = 10;
const WAVES = [10, 25];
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

async function waitHttpOk(url, timeoutMs = 25_000) {
  const deadline = performance.now() + timeoutMs;
  while (performance.now() < deadline) {
    try {
      const r = await fetch(url, { signal: AbortSignal.timeout(1500) });
      if (r.ok) return true;
    } catch {}
    await delay(20);
  }
  return false;
}

async function stopChild(child) {
  if (!child || child.exitCode !== null) return;
  child.kill('SIGTERM');
  for (let i = 0; i < 60; i += 1) {
    if (child.exitCode !== null) return;
    await delay(50);
  }
  try { child.kill('SIGKILL'); } catch {}
}

function parseDockerMemToMb(str) {
  // e.g. "12.45MiB / 60.5GiB" -> 12.45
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

/** Measures total live memory (MB) of all running Docker containers matching a filter prefix/label. */
function measureDockerContainersMemoryMb(filterArgs = []) {
  try {
    const ids = execFileSync('docker', ['ps', '-q', ...filterArgs], { encoding: 'utf8', timeout: 4000 })
      .trim().split('\n').filter(Boolean);
    if (ids.length === 0) return { count: 0, rssMb: 0 };
    const out = execFileSync('docker', ['stats', '--no-stream', '--format', '{{.MemUsage}}', ...ids], {
      encoding: 'utf8',
      timeout: 8000,
    });
    const totalMb = out.trim().split('\n').filter(Boolean).reduce((acc, line) => acc + parseDockerMemToMb(line), 0);
    return { count: ids.length, rssMb: Number(totalMb.toFixed(2)) };
  } catch {
    return { count: 0, rssMb: 0 };
  }
}

function cleanupDockerByFilter(filterArgs) {
  try {
    const ids = execFileSync('docker', ['ps', '-aq', ...filterArgs], { encoding: 'utf8', timeout: 5000 })
      .trim().split('\n').filter(Boolean);
    if (ids.length > 0) {
      execFileSync('docker', ['rm', '-f', ...ids], { stdio: 'ignore', timeout: 15_000 });
    }
  } catch {}
}

async function benchmarkAwakenSandbox(mock) {
  console.log('\n[Layer 3] Benchmarking Awaken All-in-One (Rust · SQLite + Bubblewrap Namespace Sandbox)...');
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'sbx-awaken-'));
  const binDir = path.join(tmp, 'bin');
  const dataDir = path.join(tmp, 'data');
  fs.mkdirSync(binDir, { recursive: true });
  fs.mkdirSync(dataDir, { recursive: true });
  fs.symlinkSync(AWAKEN_BIN, path.join(binDir, 'awaken'));
  fs.symlinkSync(SANDBOX_BIN, path.join(binDir, 'awaken-sandbox'));
  const env = { ...process.env, PATH: `${binDir}:${process.env.PATH}` };
  for (const k of ['DEEPSEEK_API_KEY', 'OPENAI_API_KEY', 'ANTHROPIC_API_KEY', 'GEMINI_API_KEY', 'GOOGLE_API_KEY']) delete env[k];

  const writeCfg = (p) => {
    const cfg = path.join(tmp, `awaken-${p}.toml`);
    fs.writeFileSync(cfg, [
      'mode = "local"', 'role = "all-in-one"', `bind = "127.0.0.1:${p}"`,
      'no_browser = true', 'identity_mode = "no-login"', `data_dir = "${dataDir}"`,
      'sandbox_tier = "namespace"', 'acp_clis = []',
    ].join('\n') + '\n');
    return cfg;
  };

  const initCfg = writeCfg(await allocPort());
  execFileSync(path.join(binDir, 'awaken'), [
    'database', 'migrate', '--config', initCfg,
    '--initialize-installation', '--initialization-reference', 'sbx-bench',
  ], { env, stdio: 'pipe' });

  const coldStarts = [];
  for (let i = 0; i < COLD_RUNS; i += 1) {
    const p = await allocPort();
    const c = writeCfg(p);
    const t0 = performance.now();
    const child = spawn(path.join(binDir, 'awaken'), ['all-in-one', '--config', c, '--no-browser'], { env, stdio: 'ignore' });
    if (!(await waitHttpOk(`http://127.0.0.1:${p}/readyz`))) throw new Error('Awaken cold start failed');
    coldStarts.push(Number((performance.now() - t0).toFixed(1)));
    await stopChild(child);
    await delay(100);
  }

  const port = await allocPort();
  const cfg = writeCfg(port);
  const srv = spawn(path.join(binDir, 'awaken'), ['all-in-one', '--config', cfg, '--no-browser'], { env, stdio: 'ignore' });
  const baseUrl = `http://127.0.0.1:${port}`;
  if (!(await waitHttpOk(`${baseUrl}/readyz`))) throw new Error('Awaken start failed');
  await delay(1000);
  const idleMem = measureProcessTreeMemory(srv.pid);

  const ws = await (await fetch(`${baseUrl}/v1/config/workspace-context`)).json();
  await fetch(`${baseUrl}/v1/config/provider-connections`, {
    method: 'POST', headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      idempotency_key: `sbx-conn-${Date.now()}`, workspace_id: ws.workspace_id,
      provider_id: 'anthropic', display_name: 'Mock', dialect: 'anthropic_messages',
      base_url: mock.baseUrl, timeout_secs: 30, secret: 'bench-key', // awaken-allow(secret): local mock benchmark placeholder
    }),
  });
  await fetch(`${baseUrl}/v1/config/agents/bench-agent`, {
    method: 'PUT', headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      id: 'bench-agent', name: 'Bench Auditor', description: 'Sandbox bench',
      model: { id: 'bench-model' }, system: 'Verify STAY-180 using read.',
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

  const runFresh = async (label) => {
    const t0 = performance.now();
    const s = await (await fetch(`${baseUrl}/v1/sessions`, {
      method: 'POST', headers: MANAGED_HEADERS,
      body: JSON.stringify({ agent: 'bench-agent', environment_id: envId, title: label }),
    })).json();
    await fetch(`${baseUrl}/v1/sessions/${s.id}/events`, {
      method: 'POST', headers: MANAGED_HEADERS,
      body: JSON.stringify({ events: [{ type: 'user.message', content: [{ type: 'text', text: `Audit STAY-180 USD 210 ${label}` }] }] }),
    });
    const sr = await fetch(`${baseUrl}/v1/sessions/${s.id}/events/stream`, {
      headers: { ...MANAGED_HEADERS, accept: 'text/event-stream' },
    });
    const rd = sr.body.getReader();
    const dec = new TextDecoder();
    let buf = ''; let ok = false;
    try {
      while (true) {
        const { value, done } = await rd.read();
        if (done) break;
        buf += dec.decode(value, { stream: true });
        if (buf.includes('session.status_idle')) { ok = buf.includes('BENCH_OK'); break; }
        if (buf.includes('session.status_terminated')) break;
      }
    } finally { rd.cancel().catch(() => {}); }
    return { ok, ms: performance.now() - t0, sessionId: s.id };
  };

  const runWarm = async (sid, expectedIdles, label) => {
    const t0 = performance.now();
    await fetch(`${baseUrl}/v1/sessions/${sid}/events`, {
      method: 'POST', headers: MANAGED_HEADERS,
      body: JSON.stringify({ events: [{ type: 'user.message', content: [{ type: 'text', text: `Warm STAY-180 USD 210 ${label}` }] }] }),
    });
    const sr = await fetch(`${baseUrl}/v1/sessions/${sid}/events/stream`, {
      headers: { ...MANAGED_HEADERS, accept: 'text/event-stream' },
    });
    const rd = sr.body.getReader();
    const dec = new TextDecoder();
    let buf = ''; let ok = false;
    try {
      while (true) {
        const { value, done } = await rd.read();
        if (done) break;
        buf += dec.decode(value, { stream: true });
        if ((buf.match(/session\.status_idle/g) || []).length >= expectedIdles) { ok = buf.includes('BENCH_OK'); break; }
        if (buf.includes('session.status_terminated')) break;
      }
    } finally { rd.cancel().catch(() => {}); }
    return { ok, ms: performance.now() - t0 };
  };

  await runFresh('warmup-0');

  const seqLat = [];
  const warmIds = [];
  for (let i = 0; i < SEQ_RUNS; i += 1) {
    const r = await runFresh(`seq-${i}`);
    if (r.ok) { seqLat.push(r.ms); warmIds.push(r.sessionId); }
  }

  // Warm multi-turn (10 already-created sandboxes x 5 turns = 50 turns)
  const wSampler = createMemorySampler(srv.pid, 50);
  const wT0 = performance.now();
  const wRes = (await Promise.all(
    warmIds.slice(0, 10).map(async (sid, i) => {
      const out = [];
      for (let r = 0; r < 5; r += 1) out.push(await runWarm(sid, r + 2, `w-${i}-${r}`));
      return out;
    }),
  )).flat();
  const wTotalMs = performance.now() - wT0;
  const wMem = wSampler.stop();
  const wOk = wRes.filter((r) => r.ok);

  // Concurrent fresh isolated sandbox waves (C=10, C=25)
  const waves = [];
  for (const c of WAVES) {
    const sampler = createMemorySampler(srv.pid, 50);
    const t0 = performance.now();
    const list = await Promise.all(
      Array.from({ length: c }, (_, i) => runFresh(`c${c}-${i}`).catch(() => ({ ok: false, ms: 0 }))),
    );
    const totalMs = performance.now() - t0;
    const mem = sampler.stop();
    const okList = list.filter((r) => r.ok);
    const totalPeakMb = mem.peakRssMb;
    waves.push({
      concurrency: c,
      successCount: okList.length,
      successRatePct: Number(((okList.length / c) * 100).toFixed(1)),
      totalMs: Number(totalMs.toFixed(1)),
      throughputPerSec: Number(((okList.length / totalMs) * 1000).toFixed(2)),
      latency: summarizeLatencies(okList.map((r) => r.ms)),
      hostPeakRssMb: mem.peakRssMb,
      containerRssMb: 0,
      totalPeakRssMb: totalPeakMb,
      mbPerSandbox: Number((Math.max(0, totalPeakMb - idleMem.rssMb) / Math.max(1, okList.length)).toFixed(1)),
    });
    console.log(`  Awaken +Sandbox C=${c}: ok=${okList.length}/${c}, peakRSS=${totalPeakMb} MB (${waves.at(-1).mbPerSandbox} MB/sbx), p50=${waves.at(-1).latency.p50Ms}ms, tps=${waves.at(-1).throughputPerSec}/s`);
    await delay(300);
  }

  await stopChild(srv);
  fs.rmSync(tmp, { recursive: true, force: true });

  return {
    id: 'awaken-namespace',
    name: 'Awaken All-in-One (Rust · Bubblewrap Sandbox)',
    isolation: 'Per-session Bubblewrap Linux Namespace (awaken-sandbox) + SQLite WAL durable sessions',
    coldStartMedianMs: percentile(coldStarts, 50),
    idleRssMb: idleMem.rssMb,
    seqFreshSandbox: { runs: SEQ_RUNS, ok: seqLat.length, latency: summarizeLatencies(seqLat) },
    warmMultiTurn: {
      turns: wRes.length, ok: wOk.length,
      throughputPerSec: Number(((wOk.length / wTotalMs) * 1000).toFixed(2)),
      latency: summarizeLatencies(wOk.map((r) => r.ms)),
      peakRssMb: wMem.peakRssMb,
    },
    waves,
  };
}

async function benchmarkSandboxedHttp({ id, name, isolation, cmd, args, mock, fixturePath, dockerFilterArgs = null }) {
  console.log(`\n[Layer 3] Benchmarking ${name}...`);
  const coldStarts = [];
  for (let i = 0; i < COLD_RUNS; i += 1) {
    const p = await allocPort();
    const env = { ...process.env, MOCK_LLM_URL: mock.baseUrl, BENCH_PORT: String(p), BENCH_FIXTURE_PATH: fixturePath };
    const t0 = performance.now();
    const child = spawn(cmd, args, { env, stdio: 'ignore' });
    if (!(await waitHttpOk(`http://127.0.0.1:${p}/healthz`))) {
      await stopChild(child);
      throw new Error(`${name} cold start failed`);
    }
    coldStarts.push(Number((performance.now() - t0).toFixed(1)));
    await stopChild(child);
    await delay(100);
  }

  const port = await allocPort();
  const baseUrl = `http://127.0.0.1:${port}`;
  const env = { ...process.env, MOCK_LLM_URL: mock.baseUrl, BENCH_PORT: String(port), BENCH_FIXTURE_PATH: fixturePath };
  let errBuf = '';
  const srv = spawn(cmd, args, { env, stdio: ['ignore', 'ignore', 'pipe'] });
  srv.stderr.on('data', (d) => { errBuf += String(d); });
  if (!(await waitHttpOk(`${baseUrl}/healthz`))) {
    await stopChild(srv);
    throw new Error(`${name} failed to start: ${errBuf.slice(-400)}`);
  }
  await delay(1000);
  const idleMem = measureProcessTreeMemory(srv.pid);

  const runTurn = async (sessionId, prompt) => {
    const t0 = performance.now();
    const r = await fetch(`${baseUrl}/run`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ session_id: sessionId, prompt }),
      signal: AbortSignal.timeout(60_000),
    });
    const ms = performance.now() - t0;
    if (!r.ok) return { ok: false, ms };
    const body = await r.json();
    return { ok: Boolean(body.ok && String(body.output || '').includes('BENCH_OK')), ms };
  };

  const cleanup = async () => {
    await fetch(`${baseUrl}/cleanup`, { method: 'POST', signal: AbortSignal.timeout(30_000) }).catch(() => {});
    if (dockerFilterArgs) cleanupDockerByFilter(dockerFilterArgs(srv.pid));
    await delay(300);
  };

  // Warmup 1
  const w0 = await runTurn('warmup-0', 'Warmup STAY-180 USD 210');
  if (!w0.ok) throw new Error(`${name} warmup failed: ${errBuf.slice(-300)}`);
  await cleanup();

  // Sequential 10 fresh isolated sandboxes
  const seqLat = [];
  for (let i = 0; i < SEQ_RUNS; i += 1) {
    const r = await runTurn(`seq-${i}`, `Audit STAY-180 USD 210 #${i}`);
    if (r.ok) seqLat.push(r.ms);
  }
  const seqContainerMem = dockerFilterArgs ? measureDockerContainersMemoryMb(dockerFilterArgs(srv.pid)) : { count: 0, rssMb: 0 };

  // Warm multi-turn (reuse the 10 already-created sandboxes x 5 turns = 50 turns)
  const wSampler = createMemorySampler(srv.pid, 50);
  const wT0 = performance.now();
  const wRes = (await Promise.all(
    Array.from({ length: 10 }, async (_, i) => {
      const out = [];
      for (let r = 0; r < 5; r += 1) out.push(await runTurn(`seq-${i}`, `Warm STAY-180 USD 210 ${i}-${r}`));
      return out;
    }),
  )).flat();
  const wTotalMs = performance.now() - wT0;
  const wMem = wSampler.stop();
  const wOk = wRes.filter((r) => r.ok);
  const warmTotalPeakMb = Number((wMem.peakRssMb + seqContainerMem.rssMb).toFixed(2));
  await cleanup();

  // Concurrent fresh isolated sandbox waves (C=10, C=25)
  const waves = [];
  for (const c of WAVES) {
    const sampler = createMemorySampler(srv.pid, 50);
    const t0 = performance.now();
    const list = await Promise.all(
      Array.from({ length: c }, (_, i) => runTurn(`c${c}-${i}`, `Concurrent STAY-180 USD 210 c${c}-${i}`).catch(() => ({ ok: false, ms: 0 }))),
    );
    const totalMs = performance.now() - t0;
    const mem = sampler.stop();
    const cMem = dockerFilterArgs ? measureDockerContainersMemoryMb(dockerFilterArgs(srv.pid)) : { count: 0, rssMb: 0 };
    const okList = list.filter((r) => r.ok);
    const totalPeakMb = Number((mem.peakRssMb + cMem.rssMb).toFixed(2));
    waves.push({
      concurrency: c,
      successCount: okList.length,
      successRatePct: Number(((okList.length / c) * 100).toFixed(1)),
      totalMs: Number(totalMs.toFixed(1)),
      throughputPerSec: Number(((okList.length / totalMs) * 1000).toFixed(2)),
      latency: summarizeLatencies(okList.map((r) => r.ms)),
      hostPeakRssMb: mem.peakRssMb,
      containerRssMb: cMem.rssMb,
      liveContainers: cMem.count,
      totalPeakRssMb: totalPeakMb,
      mbPerSandbox: Number((Math.max(0, totalPeakMb - idleMem.rssMb) / Math.max(1, okList.length)).toFixed(1)),
    });
    console.log(`  ${name} C=${c}: ok=${okList.length}/${c}, hostRSS=${mem.peakRssMb} MB + containerRSS=${cMem.rssMb} MB (${cMem.count} containers) = ${totalPeakMb} MB, p50=${waves.at(-1).latency.p50Ms}ms, tps=${waves.at(-1).throughputPerSec}/s`);
    await cleanup();
  }

  await stopChild(srv);
  return {
    id,
    name,
    isolation,
    coldStartMedianMs: percentile(coldStarts, 50),
    idleRssMb: idleMem.rssMb,
    seqFreshSandbox: { runs: SEQ_RUNS, ok: seqLat.length, latency: summarizeLatencies(seqLat) },
    warmMultiTurn: {
      turns: wRes.length, ok: wOk.length,
      throughputPerSec: Number(((wOk.length / wTotalMs) * 1000).toFixed(2)),
      latency: summarizeLatencies(wOk.map((r) => r.ms)),
      peakRssMb: warmTotalPeakMb,
    },
    waves,
  };
}

function renderSandboxReport(data) {
  const lines = [
    '# Layer 3 · 真实 OS 与容器沙箱同维基准实测报告',
    '',
    `- **测试时间**：${data.recordedAt}`,
    `- **对比对象**：Awaken (Rust · Bubblewrap Namespace) vs Pi + Anthropic \`@anthropic-ai/sandbox-runtime\` (Bubblewrap) vs Microsoft AutoGen 0.7 (\`DockerCommandLineCodeExecutor\`) vs HuggingFace Smolagents 1.26 (Docker Container Sandbox)`,
    '- **内存统计口径**：宿主机根进程及全部子进程树 `/proc/<pid>/status` (`VmRSS`) **+** 全部存活 Docker 容器真实 cgroup 内存（`docker stats --no-stream`），杜绝把容器内存藏在 `dockerd` 后。',
    '',
    '| 沙箱框架 | 隔离机制 | 进程冷启动 | 空闲 RSS | 顺序新建沙箱 P50 / P99 | C=10 新建沙箱 (总峰值 RSS / P50 / QPS) | C=25 新建沙箱 (总峰值 RSS / P50 / QPS) | 热沙箱多轮 10×5 (P50 / QPS) | 成功率 |',
    '| :--- | :--- | ---: | ---: | ---: | :--- | :--- | :--- | ---: |',
    ...data.runtimes.map((rt) => {
      const w10 = rt.waves.find((w) => w.concurrency === 10);
      const w25 = rt.waves.find((w) => w.concurrency === 25);
      const minSucc = Math.min(...rt.waves.map((w) => w.successRatePct), (rt.warmMultiTurn.ok / rt.warmMultiTurn.turns) * 100);
      return `| **${rt.name}** | ${rt.isolation} | **${rt.coldStartMedianMs} ms** | **${rt.idleRssMb} MB** | **${rt.seqFreshSandbox.latency.p50Ms} / ${rt.seqFreshSandbox.latency.p99Ms} ms** | ${w10.totalPeakRssMb} MB · ${w10.latency.p50Ms}ms · **${w10.throughputPerSec}/s** | ${w25.totalPeakRssMb} MB · ${w25.latency.p50Ms}ms · **${w25.throughputPerSec}/s** | ${rt.warmMultiTurn.latency.p50Ms}ms · **${rt.warmMultiTurn.throughputPerSec}/s** | ${minSucc.toFixed(0)}% |`;
    }),
    '',
  ];
  return lines.join('\n');
}

async function main() {
  const fixturePath = path.join(os.tmpdir(), `sbx-bench-policy-${process.pid}.txt`);
  fs.writeFileSync(fixturePath, 'Policy STAY-180: max USD 180/night tax included; escalate overage to manual review.\n');
  const mock = await startMockLlmServer({ port: 0, firstTokenMs: 0, fixturePath });

  try {
    const runtimes = [];
    runtimes.push(await benchmarkAwakenSandbox(mock));
    runtimes.push(await benchmarkSandboxedHttp({
      id: 'pi-anthropic-bwrap',
      name: 'Pi Agent + Anthropic sandbox-runtime (bwrap)',
      isolation: 'Per-tool Bubblewrap Linux Namespace (@anthropic-ai/sandbox-runtime) + JSONL files',
      cmd: process.execPath,
      args: [PI_BWRAP_SERVER],
      mock,
      fixturePath,
    }));
    runtimes.push(await benchmarkSandboxedHttp({
      id: 'autogen-docker',
      name: 'Microsoft AutoGen 0.7 (DockerCommandLineCodeExecutor)',
      isolation: 'Per-session Docker container (python:3-slim) via AutoGen DockerCommandLineCodeExecutor',
      cmd: PY_SBX_BIN,
      args: [AUTOGEN_SERVER],
      mock,
      fixturePath,
      dockerFilterArgs: (pid) => ['--filter', `name=bench-autogen-${pid}-`],
    }));
    runtimes.push(await benchmarkSandboxedHttp({
      id: 'smolagents-docker',
      name: 'HuggingFace Smolagents 1.26 (Docker Sandbox)',
      isolation: 'Per-session Docker container (python:3-slim, --network=none, --cap-drop=ALL)',
      cmd: PY_SBX_BIN,
      args: [SMOL_SERVER],
      mock,
      fixturePath,
      dockerFilterArgs: (pid) => ['--filter', `label=bench_owner=smolagents-${pid}`],
    }));

    const out = { recordedAt: new Date().toISOString(), runtimes };
    const jsonPath = path.join(__dirname, 'sandbox-results.json');
    const mdPath = path.join(__dirname, 'SANDBOX_REPORT.md');
    fs.writeFileSync(jsonPath, `${JSON.stringify(out, null, 2)}\n`);
    fs.writeFileSync(mdPath, renderSandboxReport(out));
    console.log(`\n[SANDBOX BENCHMARK DONE] Wrote:\n  - ${jsonPath}\n  - ${mdPath}`);
  } finally {
    await mock.close();
    try { fs.rmSync(fixturePath, { force: true }); } catch {}
  }
}

main().catch((err) => {
  console.error('SANDBOX_BENCHMARK_FAILED:', err);
  process.exit(1);
});
