#!/usr/bin/env node
/**
 * Comprehensive Competitor-Parity + Production-Realism Benchmark & Profiler Suite.
 *
 * Extends the `4LAYER_REPORT.md` L1/L2 contract with all 6 production dimensions:
 *   1. Track 1 (0ms Mock LLM): Cold start, Idle RSS, Seq P50/P95/P99/TrimmedMean/MAD,
 *      C=10/30/50/100 Burst QPS & Peak RSS, Warm 20x5 / 20x3 QPS & Peak RSS, SIGKILL recovery.
 *   2. Track 2 (Slow-Streaming LLM): TTFT=250ms + 10 chunks x 15ms under high concurrency;
 *      measures Effective QPS, TTFT Overhead (observed - mock), and Active Session Memory Density (MB / 100 sessions).
 *   3. Track 3 (Long-History Scaling): 25-turn L1 / 12-turn L2 single-session scaling slope
 *      (first-5 vs last-5 P50 ratio), event replay list P50, and RSS growth per 100 turns.
 *   4. Track 4 (Tail Latency & Resource Efficiency): P99/P50 jitter ratio, QPS/core (8 pinned cores),
 *      and Disk Write Amplification (WAL/DB KB/turn + /proc/<pid>/io wchar KB/turn).
 *   5. Track 5 (Resilience & Governance): Mid-inference `user.interrupt` Cancel Latency (ms),
 *      Idempotency-Key deduplication accuracy, and zero-orphan child check.
 *   6. Track 6 (Large Tool Output & Multi-Session Scale): 64 KB tool output turn P50 & Peak RSS,
 *      and paginated `GET /v1/sessions?limit=20` latency over 100+ durable sessions.
 *
 * Usage:
 *   node benchmarks/runtime-comparison/bench-comprehensive.mjs \
 *     --bin-dir <dir> --label <name> --out <json> [--profile-dir <dir>]
 */
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { execFileSync, spawn } from 'node:child_process';
import { performance } from 'node:perf_hooks';
import { setTimeout as delay } from 'node:timers/promises';

import { startMockLlmServer } from './mock-llm.mjs';
import {
  createMemorySampler,
  measureDiskBytes,
  measureProcessTreeMemory,
  percentile,
  readProcIoBytes,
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

const args = process.argv.slice(2);
const getArg = (flag, def = null) => {
  const idx = args.indexOf(flag);
  return idx >= 0 && idx + 1 < args.length ? args[idx + 1] : def;
};

const BIN_DIR = getArg('--bin-dir', null);
const LABEL = getArg('--label', 'awaken');
const OUT_JSON = getArg('--out', path.join(os.tmpdir(), `awaken-comprehensive-${Date.now()}.json`));
const PROFILE_DIR = getArg('--profile-dir', null);

const AWAKEN_BIN = BIN_DIR ? path.join(BIN_DIR, 'awaken') : resolveAwakenBinary('awaken', 'AWAKEN_RELEASE_BIN');
const SANDBOX_BIN = BIN_DIR ? path.join(BIN_DIR, 'awaken-sandbox') : resolveAwakenBinary('awaken-sandbox', 'AWAKEN_SANDBOX_BIN');
const SDK_BIN = BIN_DIR ? path.join(BIN_DIR, 'sdk_bench_server') : resolveAwakenBinary('examples/sdk_bench_server', 'AWAKEN_SDK_BIN');

const SUT_CORES = 8; // CCD0 0-7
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

async function waitHttpOk(url, timeoutMs = 30_000) {
  const deadline = performance.now() + timeoutMs;
  while (performance.now() < deadline) {
    try {
      const r = await fetch(url, { signal: AbortSignal.timeout(1500) });
      if (r.ok) return true;
    } catch {}
    await delay(15);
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

function startPerfAttach(pid, dataFile) {
  const proc = spawn('perf', ['record', '-F', '999', '-g', '--call-graph', 'dwarf,16384', '-p', String(pid), '-o', dataFile], {
    stdio: 'ignore',
  });
  return async () => {
    try { proc.kill('SIGINT'); } catch {}
    for (let i = 0; i < 80; i += 1) {
      if (proc.exitCode !== null) break;
      await delay(50);
    }
    try {
      const selfTxt = execFileSync('perf', ['report', '--stdio', '--no-children', '--percent-limit', '0.8', '-i', dataFile], {
        encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'], maxBuffer: 16 * 1024 * 1024,
      });
      fs.writeFileSync(dataFile.replace(/\.data$/, '.self.txt'), selfTxt.split('\n').slice(0, 80).join('\n'));
      const childTxt = execFileSync('perf', ['report', '--stdio', '--children', '--percent-limit', '1.5', '-i', dataFile], {
        encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'], maxBuffer: 16 * 1024 * 1024,
      });
      fs.writeFileSync(dataFile.replace(/\.data$/, '.children.txt'), childTxt.split('\n').slice(0, 120).join('\n'));
    } catch (e) {
      console.warn('perf report warning:', e.message);
    }
  };
}

async function benchL1({ name, storeMode, mock, fixturePath, largeFixturePath, profileTag }) {
  console.log(`\n[L1 · ${LABEL}] ${name}...`);
  const beforeEnv = captureEnvironmentFingerprint();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), `awaken-comp-l1-${storeMode}-`));
  const baseEnv = {
    MOCK_LLM_URL: mock.baseUrl,
    MOCK_LLM_BASE_URL: mock.baseUrl,
    BENCH_FIXTURE_PATH: fixturePath,
    BENCH_STORE: storeMode,
    BENCH_DATA_DIR: tmp,
  };

  try {
    const coldMs = [];
    for (let i = 0; i < 3; i += 1) {
      const p = await allocPort();
      const t0 = performance.now();
      const c = spawnPinned(SDK_BIN, [], { env: cleanEnv({ ...baseEnv, BENCH_PORT: String(p) }), stdio: 'ignore' });
      if (!(await waitHttpOk(`http://127.0.0.1:${p}/healthz`, 30_000))) {
        await stopChild(c);
        throw new Error(`${name} cold failed`);
      }
      coldMs.push(Number((performance.now() - t0).toFixed(1)));
      await stopChild(c);
      await delay(50);
    }

    const port = await allocPort();
    const srv = spawnPinned(SDK_BIN, [], { env: cleanEnv({ ...baseEnv, BENCH_PORT: String(port) }), stdio: 'ignore' });
    const baseUrl = `http://127.0.0.1:${port}`;
    let stopPerf = null;
    try {
      if (!(await waitHttpOk(`${baseUrl}/healthz`, 30_000))) throw new Error(`${name} start failed`);
      await delay(400);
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
        return { ok: Boolean(j.ok) || bodyStr.includes('STAY-180') || bodyStr.includes('BENCH_OK'), ms };
      };

      const w0 = await runReq('warmup-0', 'Audit hotel USD 210 against STAY-180');
      if (!w0.ok) throw new Error(`${name} warmup failed`);

      const ioBeforeSeq = readProcIoBytes(srv.pid);
      const diskBeforeSeq = measureDiskBytes(tmp);
      const seq = [];
      for (let i = 0; i < 20; i += 1) seq.push(await runReq(`seq-${i}`, `Audit hotel USD 210 against STAY-180 seq-${i}`));
      const ioAfterSeq = readProcIoBytes(srv.pid);
      const diskAfterSeq = measureDiskBytes(tmp);
      const seqStats = summarizeDenoisedLatencies(seq.map((x) => x.ms));

      if (PROFILE_DIR && profileTag) {
        fs.mkdirSync(PROFILE_DIR, { recursive: true });
        stopPerf = startPerfAttach(srv.pid, path.join(PROFILE_DIR, `perf-${profileTag}.data`));
        await delay(100);
      }

      const conc = {};
      for (const w of [10, 50, 100]) {
        const sampler = createMemorySampler(srv.pid, 50);
        const t0 = performance.now();
        const res = await Promise.all(Array.from({ length: w }, (_, i) =>
          runReq(`c${w}-${i}`, `Audit hotel USD 210 against STAY-180 c${w}-${i}`).catch(() => ({ ok: false, ms: 0 }))
        ));
        const wall = (performance.now() - t0) / 1000;
        const mem = sampler.stop();
        const okList = res.filter((x) => x.ok);
        const p50 = percentile(okList.map((x) => x.ms), 50);
        const p99 = percentile(okList.map((x) => x.ms), 99);
        const qps = Number((okList.length / wall).toFixed(1));
        conc[`c${w}`] = {
          ok: `${okList.length}/${w}`,
          qps,
          qpsPerCore: Number((qps / SUT_CORES).toFixed(2)),
          p50Ms: Number(p50.toFixed(2)),
          p99Ms: Number(p99.toFixed(2)),
          p99ToP50Ratio: p50 > 0 ? Number((p99 / p50).toFixed(2)) : 0,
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

      // Track 3: Long-history single-session 25 turns (Turn 1-5 vs Turn 21-25 scaling slope)
      const rssBeforeLong = measureProcessTreeMemory(srv.pid).rssMb;
      const tl0 = performance.now();
      let longOk = 0;
      const longLats = [];
      for (let t = 0; t < 25; t += 1) {
        const r = await runReq('long-session-0', `Audit hotel USD 210 against STAY-180 long-${t}`);
        if (r.ok) { longOk += 1; longLats.push(r.ms); }
      }
      const longWall = (performance.now() - tl0) / 1000;
      const rssAfterLong = measureProcessTreeMemory(srv.pid).rssMb;
      const first5P50 = percentile(longLats.slice(0, 5), 50);
      const last5P50 = percentile(longLats.slice(-5), 50);

      if (stopPerf) {
        await stopPerf();
        stopPerf = null;
      }

      // Track 2: Realistic Slow-Streaming LLM (TTFT=200ms, 10 chunks x 15ms) under C=100 concurrency
      mock.setStreamingProfile({ firstTokenMs: 200, streamChunks: 10, interTokenMs: 15 });
      const rssBeforeSlow = measureProcessTreeMemory(srv.pid).rssMb;
      const samplerSlow = createMemorySampler(srv.pid, 50);
      const ts0 = performance.now();
      const slowRes = await Promise.all(Array.from({ length: 100 }, (_, i) =>
        runReq(`slow100-${i}`, `Audit hotel USD 210 against STAY-180 slow-${i}`).catch(() => ({ ok: false, ms: 0 }))
      ));
      const slowWall = (performance.now() - ts0) / 1000;
      const slowMem = samplerSlow.stop();
      const slowOk = slowRes.filter((x) => x.ok);
      mock.setStreamingProfile({ firstTokenMs: 0, streamChunks: 1, interTokenMs: 0 });

      // Track 6 (L1): Large 64KB tool output
      mock.setFixturePath(largeFixturePath);
      const samplerLarge = createMemorySampler(srv.pid, 50);
      const largeLats = [];
      let largeOk = 0;
      for (let i = 0; i < 10; i += 1) {
        const r = await runReq(`large-${i}`, `Audit large 64KB fixture #${i}`);
        if (r.ok) { largeOk += 1; largeLats.push(r.ms); }
      }
      const largeMem = samplerLarge.stop();
      mock.setFixturePath(fixturePath);

      const warmQps = Number((warmOk / warmWall).toFixed(1));
      const row = {
        name,
        layer: 'L1',
        storage: storeMode,
        noiseWindow: measureNoiseWindow(beforeEnv),
        coldStartP50Ms: Number(percentile(coldMs, 50).toFixed(1)),
        idleRssMb: idle.rssMb,
        seqOk: `${seq.filter((x) => x.ok).length}/20`,
        seqStats,
        writeAmpPerTurn: {
          diskGrowthKb: Number((Math.max(0, diskAfterSeq - diskBeforeSeq) / 1024 / 20).toFixed(2)),
          procWcharKb: Number((Math.max(0, ioAfterSeq.wcharBytes - ioBeforeSeq.wcharBytes) / 1024 / 20).toFixed(2)),
          writeSyscallsPerTurn: Number((Math.max(0, ioAfterSeq.writeSyscalls - ioBeforeSeq.writeSyscalls) / 20).toFixed(1)),
        },
        concurrency: conc,
        warm20x5: {
          ok: `${warmOk}/100`,
          qps: warmQps,
          qpsPerCore: Number((warmQps / SUT_CORES).toFixed(2)),
          peakRssMb: warmMem.peakRssMb,
        },
        longHistory25: {
          ok: `${longOk}/25`,
          qps: Number((longOk / longWall).toFixed(1)),
          first5P50Ms: Number(first5P50.toFixed(2)),
          last5P50Ms: Number(last5P50.toFixed(2)),
          scalingSlope: first5P50 > 0 ? Number((last5P50 / first5P50).toFixed(2)) : 0,
          p50Ms: Number(percentile(longLats, 50).toFixed(2)),
          p95Ms: Number(percentile(longLats, 95).toFixed(2)),
          rssGrowthMbPer100Turns: Number((Math.max(0, rssAfterLong - rssBeforeLong) * 4).toFixed(2)),
        },
        slowStreamC100: {
          profile: 'TTFT=200ms, 10 chunks x 15ms',
          ok: `${slowOk.length}/100`,
          wallSec: Number(slowWall.toFixed(2)),
          qps: Number((slowOk.length / slowWall).toFixed(1)),
          p50Ms: Number(percentile(slowOk.map((x) => x.ms), 50).toFixed(1)),
          p99Ms: Number(percentile(slowOk.map((x) => x.ms), 99).toFixed(1)),
          peakRssMb: slowMem.peakRssMb,
          deltaRssMbPer100Sessions: Number(Math.max(0, slowMem.peakRssMb - rssBeforeSlow).toFixed(2)),
        },
        largeToolOutput64Kb: {
          ok: `${largeOk}/10`,
          p50Ms: Number(percentile(largeLats, 50).toFixed(2)),
          p95Ms: Number(percentile(largeLats, 95).toFixed(2)),
          peakRssMb: largeMem.peakRssMb,
        },
      };
      console.log(`  => cold=${row.coldStartP50Ms}ms idle=${row.idleRssMb}MB seqP50=${seqStats.p50Ms}ms (trim=${seqStats.trimmedMeanMs}ms) C100=${conc.c100.qps}/s warm20x5=${warmQps}/s long25=${row.longHistory25.first5P50Ms}->${row.longHistory25.last5P50Ms}ms (${row.longHistory25.scalingSlope}x) slowC100=${row.slowStreamC100.qps}/s (+${row.slowStreamC100.deltaRssMbPer100Sessions}MB) large64KB=${row.largeToolOutput64Kb.p50Ms}ms`);
      return row;
    } finally {
      if (stopPerf) await stopPerf();
      await stopChild(srv);
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

async function benchL2({ mock, fixturePath, largeFixturePath }) {
  console.log(`\n[L2 · ${LABEL}] Awaken All-in-One (8-Shard SQLite WAL)...`);
  const beforeEnv = captureEnvironmentFingerprint();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-comp-l2-'));
  const binDir = path.join(tmp, 'bin');
  const dataDir = path.join(tmp, 'data');
  fs.mkdirSync(binDir, { recursive: true });
  fs.mkdirSync(dataDir, { recursive: true });
  fs.symlinkSync(AWAKEN_BIN, path.join(binDir, 'awaken'));
  if (fs.existsSync(SANDBOX_BIN)) fs.symlinkSync(SANDBOX_BIN, path.join(binDir, 'awaken-sandbox'));

  const env = cleanEnv({ PATH: `${binDir}:${process.env.PATH}` });
  const writeCfg = (p) => {
    const c = path.join(tmp, `awaken-${p}.toml`);
    fs.writeFileSync(c, [
      'mode = "local"', 'role = "all-in-one"', `bind = "127.0.0.1:${p}"`,
      'no_browser = true', 'identity_mode = "no-login"', `data_dir = "${dataDir}"`,
      'sandbox_tier = "local"', 'acp_clis = []',
    ].join('\n') + '\n');
    return c;
  };

  let srv = null;
  let stopPerf = null;
  try {
    const initCfg = writeCfg(await allocPort());
    execFileSync(AWAKEN_BIN, [
      'database', 'migrate', '--config', initCfg,
      '--initialize-installation', '--initialization-reference', 'comp-l2',
    ], { env, stdio: 'pipe' });

    const coldMs = [];
    for (let i = 0; i < 3; i += 1) {
      const p = await allocPort();
      const c = writeCfg(p);
      const t0 = performance.now();
      const child = spawnPinned(AWAKEN_BIN, ['all-in-one', '--config', c, '--no-browser'], { env, stdio: 'ignore' });
      if (!(await waitHttpOk(`http://127.0.0.1:${p}/readyz`, 30_000))) {
        await stopChild(child);
        throw new Error('Awaken L2 cold failed');
      }
      coldMs.push(Number((performance.now() - t0).toFixed(1)));
      await stopChild(child);
      await delay(80);
    }

    const port = await allocPort();
    const cfg = writeCfg(port);
    srv = spawnPinned(AWAKEN_BIN, ['all-in-one', '--config', cfg, '--no-browser'], { env, stdio: 'ignore' });
    const baseUrl = `http://127.0.0.1:${port}`;
    if (!(await waitHttpOk(`${baseUrl}/readyz`, 30_000))) throw new Error('Awaken L2 start failed');
    await delay(500);
    const idle = measureProcessTreeMemory(srv.pid);

    const ws = await (await fetch(`${baseUrl}/v1/config/workspace-context`)).json();
    await fetch(`${baseUrl}/v1/config/provider-connections`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        idempotency_key: 'comp-l2-c1', workspace_id: ws.workspace_id, provider_id: 'anthropic',
        display_name: 'Mock', dialect: 'anthropic_messages', base_url: mock.baseUrl,
        timeout_secs: 30, secret: 'k',
      }),
    });
    await fetch(`${baseUrl}/v1/config/agents/bench-agent`, {
      method: 'PUT', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        id: 'bench-agent', name: 'Bench', description: 'L2', model: { id: 'bench-model' },
        system: 'Verify STAY-180 using read.',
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

    const createSession = async (title) => (await (await fetch(`${baseUrl}/v1/sessions`, {
      method: 'POST', headers: MANAGED_HEADERS,
      body: JSON.stringify({ agent: 'bench-agent', environment_id: envId, title }),
    })).json()).id;

    const runTurn = async (sid, expectedIdles, text) => {
      const t0 = performance.now();
      let ttftMs = null;
      const postRes = await fetch(`${baseUrl}/v1/sessions/${sid}/events`, {
        method: 'POST', headers: MANAGED_HEADERS,
        body: JSON.stringify({ events: [{ type: 'user.message', content: [{ type: 'text', text }] }] }),
        signal: AbortSignal.timeout(30_000),
      });
      if (!postRes.ok) return { ok: false, ms: performance.now() - t0, ttftMs: null };
      const sr = await fetch(`${baseUrl}/v1/sessions/${sid}/events/stream`, {
        headers: { ...MANAGED_HEADERS, accept: 'text/event-stream' },
        signal: AbortSignal.timeout(30_000),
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
          if (ttftMs === null && (buf.includes('agent.message') || buf.includes('agent.tool_use'))) {
            ttftMs = performance.now() - t0;
          }
          const idleCount = (buf.match(/session\.status_idle/g) || []).length;
          if (idleCount >= expectedIdles) {
            ok = buf.includes('STAY-180') || buf.includes('BENCH_OK');
            break;
          }
          if (buf.includes('session.status_terminated')) break;
        }
      } catch { ok = false; } finally { try { rd.cancel(); } catch {} }
      return { ok, ms: performance.now() - t0, ttftMs };
    };

    const runFresh = async (tag) => {
      const t0 = performance.now();
      const sid = await createSession(tag);
      const r = await runTurn(sid, 1, `Audit STAY-180 USD 210 ${tag}`);
      return { ok: r.ok, ms: performance.now() - t0, sid };
    };

    for (let w = 0; w < 2; w += 1) {
      const r = await runFresh(`warmup-${w}`);
      if (!r.ok) throw new Error('Awaken L2 warmup failed');
    }

    // Track 1: Sequential 12 turns + Disk Write Amplification
    const ioBeforeSeq = readProcIoBytes(srv.pid);
    const diskBeforeSeq = measureDiskBytes(dataDir);
    const seq = [];
    for (let i = 0; i < 12; i += 1) seq.push(await runFresh(`seq-${i}`));
    const ioAfterSeq = readProcIoBytes(srv.pid);
    const diskAfterSeq = measureDiskBytes(dataDir);
    const seqStats = summarizeDenoisedLatencies(seq.map((x) => x.ms));

    // Attach perf for C=10, C=30, Warm 20x3, and 60-turn Soak!
    if (PROFILE_DIR) {
      fs.mkdirSync(PROFILE_DIR, { recursive: true });
      stopPerf = startPerfAttach(srv.pid, path.join(PROFILE_DIR, 'perf-l2-all-in-one.data'));
      await delay(100);
    }

    const conc = {};
    let burstIds = [];
    for (const w of [10, 30]) {
      const sampler = createMemorySampler(srv.pid, 50);
      const t0 = performance.now();
      const res = await Promise.all(Array.from({ length: w }, (_, i) => runFresh(`c${w}-${i}`)));
      const wall = (performance.now() - t0) / 1000;
      const mem = sampler.stop();
      const okList = res.filter((x) => x.ok);
      if (w === 30) burstIds = okList.map((x) => x.sid);
      const p50 = percentile(okList.map((x) => x.ms), 50);
      const p95 = percentile(okList.map((x) => x.ms), 95);
      const p99 = percentile(okList.map((x) => x.ms), 99);
      const qps = Number((okList.length / wall).toFixed(1));
      conc[`c${w}`] = {
        ok: `${okList.length}/${w}`,
        qps,
        qpsPerCore: Number((qps / SUT_CORES).toFixed(2)),
        p50Ms: Number(p50.toFixed(1)),
        p95Ms: Number(p95.toFixed(1)),
        p99Ms: Number(p99.toFixed(1)),
        p99ToP50Ratio: p50 > 0 ? Number((p99 / p50).toFixed(2)) : 0,
        peakRssMb: mem.peakRssMb,
      };
    }

    // Warm 20x3 = 60 REAL multi-turn turns
    const warmIds = burstIds.slice(0, 20);
    const samplerW = createMemorySampler(srv.pid, 50);
    const tw0 = performance.now();
    const wRes = await Promise.all(warmIds.map(async (sid, i) => {
      let ok = 0;
      for (let t = 0; t < 3; t += 1) {
        if ((await runTurn(sid, t + 2, `Warm STAY-180 USD 210 #${i}-${t}`)).ok) ok += 1;
      }
      return ok;
    }));
    const warmWall = (performance.now() - tw0) / 1000;
    const warmMem = samplerW.stop();
    const warmOk = wRes.reduce((a, b) => a + b, 0);

    // 60-turn soak (turns 5, 6, 7 across 20 sessions)
    const soakT0 = performance.now();
    let soakOk = 0;
    const soakRoundP50 = [];
    for (let round = 1; round <= 3; round += 1) {
      const rres = await Promise.all(warmIds.map((sid) => runTurn(sid, round + 4, `Soak STAY-180 r-${round}`)));
      const okR = rres.filter((x) => x.ok);
      soakOk += okR.length;
      soakRoundP50.push(Number(percentile(okR.map((x) => x.ms), 50).toFixed(1)));
    }
    const soakWall = (performance.now() - soakT0) / 1000;
    const soakEndMem = measureProcessTreeMemory(srv.pid);
    const soakEndFds = countOpenFds(srv.pid);
    const soakEndWalKb = Number((totalWalBytes(dataDir) / 1024).toFixed(1));

    // Track 3 (L2): Single-session 12-turn scaling + event-list replay latency
    const longSid = await createSession('long-12');
    const longLats = [];
    for (let t = 1; t <= 12; t += 1) {
      const r = await runTurn(longSid, t, `Long STAY-180 turn-${t}`);
      if (r.ok) longLats.push(r.ms);
    }
    const replayLats = [];
    for (let i = 0; i < 10; i += 1) {
      const rt0 = performance.now();
      const lr = await fetch(`${baseUrl}/v1/sessions/${longSid}/events?limit=100`, { headers: MANAGED_HEADERS });
      if (lr.ok) { await lr.json(); replayLats.push(performance.now() - rt0); }
    }

    if (stopPerf) {
      await stopPerf();
      stopPerf = null;
    }

    // Track 2 (L2): Slow-Streaming LLM (TTFT=250ms, 10 chunks x 15ms) under C=30 concurrency
    mock.setStreamingProfile({ firstTokenMs: 250, streamChunks: 10, interTokenMs: 15 });
    const slowSessionIds = await Promise.all(Array.from({ length: 30 }, (_, i) => createSession(`slow-${i}`)));
    const rssBeforeSlow = measureProcessTreeMemory(srv.pid).rssMb;
    const samplerSlow = createMemorySampler(srv.pid, 50);
    const ts0 = performance.now();
    const slowRes = await Promise.all(slowSessionIds.map((sid, i) =>
      runTurn(sid, 1, `Slow STAY-180 USD 210 #${i}`)
    ));
    const slowWall = (performance.now() - ts0) / 1000;
    const slowMem = samplerSlow.stop();
    const slowOk = slowRes.filter((x) => x.ok);
    const slowTtfts = slowOk.map((x) => x.ttftMs).filter((x) => typeof x === 'number');

    // Track 5: Mid-Inference Cancel Latency (TTFT=1500ms -> send user.interrupt after 100ms)
    mock.setStreamingProfile({ firstTokenMs: 1500, streamChunks: 5, interTokenMs: 20 });
    const cancelSid = await createSession('cancel-test');
    const cancelTurnPromise = runTurn(cancelSid, 1, 'Cancel me mid-inference');
    await delay(120);
    const tc0 = performance.now();
    const intRes = await fetch(`${baseUrl}/v1/sessions/${cancelSid}/events`, {
      method: 'POST', headers: MANAGED_HEADERS,
      body: JSON.stringify({ events: [{ type: 'user.interrupt' }] }),
    });
    const cancelAckMs = Number((performance.now() - tc0).toFixed(1));
    await cancelTurnPromise.catch(() => {});
    const cancelTotalMs = Number((performance.now() - tc0).toFixed(1));
    mock.setStreamingProfile({ firstTokenMs: 0, streamChunks: 1, interTokenMs: 0 });

    // Track 5b: Idempotency-Key deduplication check
    const idemSid = await createSession('idem-test');
    const idemKey = `idem-${Date.now()}`;
    const reqBeforeIdem = mock.getRequestCount();
    const idemHeaders = { ...MANAGED_HEADERS, 'idempotency-key': idemKey };
    const idemBody = JSON.stringify({ events: [{ type: 'user.message', content: [{ type: 'text', text: 'Idempotent check STAY-180' }] }] });
    const [r1, r2] = await Promise.all([
      fetch(`${baseUrl}/v1/sessions/${idemSid}/events`, { method: 'POST', headers: idemHeaders, body: idemBody }),
      fetch(`${baseUrl}/v1/sessions/${idemSid}/events`, { method: 'POST', headers: idemHeaders, body: idemBody }),
    ]);
    await delay(300);
    const idemLlmCalls = mock.getRequestCount() - reqBeforeIdem;

    // Track 6: Large 64KB tool output + Multi-session paginated catalog list (100+ sessions exist now)
    mock.setFixturePath(largeFixturePath);
    const largeLats = [];
    for (let i = 0; i < 5; i += 1) {
      const r = await runFresh(`large64k-${i}`);
      if (r.ok) largeLats.push(r.ms);
    }
    mock.setFixturePath(fixturePath);

    const listLats = [];
    for (let i = 0; i < 15; i += 1) {
      const lt0 = performance.now();
      const lr = await fetch(`${baseUrl}/v1/sessions?limit=20`, { headers: MANAGED_HEADERS });
      if (lr.ok) { await lr.json(); listLats.push(performance.now() - lt0); }
    }

    // SIGKILL recovery
    const survIds = warmIds.slice(0, 10);
    srv.kill('SIGKILL');
    await delay(150);
    const tr0 = performance.now();
    srv = spawnPinned(AWAKEN_BIN, ['all-in-one', '--config', cfg, '--no-browser'], { env, stdio: 'ignore' });
    if (!(await waitHttpOk(`${baseUrl}/readyz`, 30_000))) throw new Error('Awaken L2 SIGKILL recovery failed');
    const recoveryMs = Number((performance.now() - tr0).toFixed(1));
    let survived = 0;
    for (const sid of survIds) {
      if ((await fetch(`${baseUrl}/v1/sessions/${sid}`, { headers: MANAGED_HEADERS })).ok) survived += 1;
    }

    const warmQps = Number((warmOk / warmWall).toFixed(1));
    const first4P50 = percentile(longLats.slice(0, 4), 50);
    const last4P50 = percentile(longLats.slice(-4), 50);
    const row = {
      name: `Awaken All-in-One (${LABEL})`,
      layer: 'L2',
      storage: 'SQLite WAL (8-Shard)',
      noiseWindow: measureNoiseWindow(beforeEnv),
      coldStartP50Ms: Number(percentile(coldMs, 50).toFixed(1)),
      idleRssMb: idle.rssMb,
      seqOk: `${seq.filter((x) => x.ok).length}/12`,
      seqStats,
      writeAmpPerTurn: {
        diskGrowthKb: Number((Math.max(0, diskAfterSeq - diskBeforeSeq) / 1024 / 12).toFixed(2)),
        procWcharKb: Number((Math.max(0, ioAfterSeq.wcharBytes - ioBeforeSeq.wcharBytes) / 1024 / 12).toFixed(2)),
        writeSyscallsPerTurn: Number((Math.max(0, ioAfterSeq.writeSyscalls - ioBeforeSeq.writeSyscalls) / 12).toFixed(1)),
      },
      concurrency: conc,
      warm20x3: {
        ok: `${warmOk}/60`,
        qps: warmQps,
        qpsPerCore: Number((warmQps / SUT_CORES).toFixed(2)),
        peakRssMb: warmMem.peakRssMb,
      },
      soak60: {
        ok: `${soakOk}/60`,
        qps: Number((soakOk / soakWall).toFixed(1)),
        roundP50Ms: soakRoundP50,
        rssMb: soakEndMem.rssMb,
        openFds: soakEndFds,
        childPids: countChildPids(srv.pid),
        walKb: soakEndWalKb,
      },
      longHistory12: {
        ok: `${longLats.length}/12`,
        first4P50Ms: Number(first4P50.toFixed(1)),
        last4P50Ms: Number(last4P50.toFixed(1)),
        scalingSlope: first4P50 > 0 ? Number((last4P50 / first4P50).toFixed(2)) : 0,
        eventReplayP50Ms: Number(percentile(replayLats, 50).toFixed(2)),
      },
      slowStreamC30: {
        profile: 'TTFT=250ms, 10 chunks x 15ms',
        ok: `${slowOk.length}/30`,
        wallSec: Number(slowWall.toFixed(2)),
        qps: Number((slowOk.length / slowWall).toFixed(1)),
        p50Ms: Number(percentile(slowOk.map((x) => x.ms), 50).toFixed(1)),
        p95Ms: Number(percentile(slowOk.map((x) => x.ms), 95).toFixed(1)),
        ttftP50Ms: slowTtfts.length ? Number(percentile(slowTtfts, 50).toFixed(1)) : null,
        ttftOverheadP50Ms: slowTtfts.length ? Number((percentile(slowTtfts, 50) - 250).toFixed(1)) : null,
        peakRssMb: slowMem.peakRssMb,
        deltaRssMbPer100Sessions: Number((Math.max(0, slowMem.peakRssMb - rssBeforeSlow) * (100 / 30)).toFixed(2)),
      },
      resilience: {
        cancelAckMs,
        cancelSettleMs: cancelTotalMs,
        cancelHttpOk: intRes.ok,
        idempotencyStatuses: [r1.status, r2.status],
        idempotencyLlmCalls: idemLlmCalls,
        idempotencyDeduplicated: idemLlmCalls <= 2,
      },
      scaleAndPayload: {
        largeToolOutput64KbP50Ms: Number(percentile(largeLats, 50).toFixed(1)),
        sessionCatalogPageP50Ms: Number(percentile(listLats, 50).toFixed(2)),
        sessionCatalogPageP95Ms: Number(percentile(listLats, 95).toFixed(2)),
      },
      sigkill: { recoveryMs, survived: `${survived}/10` },
    };
    console.log(`  => cold=${row.coldStartP50Ms}ms idle=${row.idleRssMb}MB seqP50=${seqStats.p50Ms}ms (trim=${seqStats.trimmedMeanMs}ms) C10=${conc.c10.qps}/s C30=${conc.c30.qps}/s warm20x3=${warmQps}/s soak60=${row.soak60.qps}/s long12=${row.longHistory12.first4P50Ms}->${row.longHistory12.last4P50Ms}ms (replay=${row.longHistory12.eventReplayP50Ms}ms) slowC30=${row.slowStreamC30.qps}/s cancel=${cancelAckMs}/${cancelTotalMs}ms large64K=${row.scaleAndPayload.largeToolOutput64KbP50Ms}ms listPage=${row.scaleAndPayload.sessionCatalogPageP50Ms}ms SIGKILL=${recoveryMs}ms`);
    return row;
  } finally {
    if (stopPerf) await stopPerf();
    await stopChild(srv);
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

async function main() {
  const lock = await acquireBenchLock();
  try {
    pinCurrentProcessToClientCores();
    const envAudit = await checkEnvironmentConstraints({ waitQuietSec: 5 });
    console.log(`[COMPREHENSIVE-BENCH ${LABEL}] env:`, JSON.stringify({
      quiet: envAudit.quiet, warnings: envAudit.warnings, loadavg: envAudit.environment.loadavg,
    }));

    const fix = path.join(os.tmpdir(), `awaken-comp-fix-${process.pid}.txt`);
    const largeFix = path.join(os.tmpdir(), `awaken-comp-large64k-${process.pid}.txt`);
    fs.writeFileSync(fix, 'Policy STAY-180: max USD 180/night.\n');
    fs.writeFileSync(largeFix, 'Policy STAY-180: max USD 180/night.\n' + 'Audit detail line for STAY-180 policy verification and compliance review.\n'.repeat(900));

    const mock = await startMockLlmServer({ port: 0, firstTokenMs: 0, fixturePath: fix });
    try {
      const l1Inmem = await benchL1({
        name: `Awaken SDK InMem (${LABEL})`,
        storeMode: 'inmem',
        mock,
        fixturePath: fix,
        largeFixturePath: largeFix,
        profileTag: PROFILE_DIR ? 'l1-inmem' : null,
      });
      const l1Sqlite = await benchL1({
        name: `Awaken SDK SQLite (${LABEL})`,
        storeMode: 'sqlite',
        mock,
        fixturePath: fix,
        largeFixturePath: largeFix,
        profileTag: PROFILE_DIR ? 'l1-sqlite' : null,
      });
      const l2 = await benchL2({ mock, fixturePath: fix, largeFixturePath: largeFix });

      const out = {
        label: LABEL,
        timestamp: new Date().toISOString(),
        env: envAudit,
        l1Inmem,
        l1Sqlite,
        l2,
      };
      fs.mkdirSync(path.dirname(OUT_JSON), { recursive: true });
      fs.writeFileSync(OUT_JSON, JSON.stringify(out, null, 2));
      console.log(`[COMPREHENSIVE-BENCH ${LABEL}] Saved -> ${OUT_JSON}`);
    } finally {
      await mock.close();
      fs.rmSync(fix, { force: true });
      fs.rmSync(largeFix, { force: true });
    }
  } finally {
    lock.release();
  }
}

main().catch((err) => {
  console.error('COMPREHENSIVE_BENCH_ERROR:', err);
  process.exit(1);
});
