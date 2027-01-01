#!/usr/bin/env node
/**
 * Layer 2 Benchmark: Restate 1.8.2 (Rust Durable Execution Engine) + restate-sdk 1.6.0
 * Measures: Cold start, combined idle RSS (restate-server + worker), Seq P50/P99,
 * Burst C=10/C=30 QPS, Warm 20x3 QPS, and real SIGKILL (kill -9) 10/10 durability recovery.
 */
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { performance } from 'node:perf_hooks';
import { setTimeout as delay } from 'node:timers/promises';

import { startMockLlmServer } from './mock-llm.mjs';
import {
  measureProcessTreeMemory,
  percentile,
} from './proc-metrics.mjs';
import {
  acquireBenchLock,
  checkEnvironmentConstraints,
  measureNoiseWindow,
  pinCurrentProcessToClientCores,
  spawnPinned,
  summarizeDenoisedLatencies,
} from './bench-guard.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const RESTATE_BIN = path.join(__dirname, 'restate-bench/restate-server-x86_64-unknown-linux-musl/restate-server');
const HYPERCORN_BIN = path.join(__dirname, 'letta-restate/.venv/bin/hypercorn');
const SVC_DIR = path.join(__dirname, 'letta-restate');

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

function combinedRssMb(pids) {
  let total = 0;
  for (const pid of pids) {
    if (pid) total += measureProcessTreeMemory(pid).rssMb;
  }
  return Number(total.toFixed(2));
}

function createMultiSampler(pids, intervalMs = 50) {
  let peak = combinedRssMb(pids);
  const timer = setInterval(() => {
    const cur = combinedRssMb(pids);
    if (cur > peak) peak = cur;
  }, intervalMs);
  return {
    stop() {
      clearInterval(timer);
      const cur = combinedRssMb(pids);
      if (cur > peak) peak = cur;
      return { peakRssMb: peak };
    },
  };
}

function writeRestateConfig(dir, ingressPort, adminPort, nodePort) {
  const cfgPath = path.join(dir, 'restate.toml');
  fs.writeFileSync(cfgPath, [
    `base-dir = "${path.join(dir, 'data')}"`,
    `node-name = "bench-node"`,
    `[ingress]`,
    `bind-address = "127.0.0.1:${ingressPort}"`,
    `[admin]`,
    `bind-address = "127.0.0.1:${adminPort}"`,
    `[bifrost]`,
    `default-provider = "local"`,
  ].join('\n') + '\n');
  return cfgPath;
}

async function main() {
  const lock = await acquireBenchLock();
  pinCurrentProcessToClientCores();
  const envAudit = await checkEnvironmentConstraints({ waitQuietSec: 5 });
  const mock = await startMockLlmServer();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'l2-restate-'));
  let srv = null;
  let svc = null;
  try {
    // 1. Cold start benchmark of restate-server
    const coldMs = [];
    for (let i = 0; i < 3; i += 1) {
      const cdir = path.join(tmp, `cold-${i}`);
      fs.mkdirSync(cdir, { recursive: true });
      const ip = await allocPort();
      const ap = await allocPort();
      const np = await allocPort();
      const cfg = writeRestateConfig(cdir, ip, ap, np);
      const t0 = performance.now();
      const child = spawnPinned(RESTATE_BIN, ['--config-file', cfg], { stdio: 'ignore' });
      if (!(await waitHttpOk(`http://127.0.0.1:${ap}/health`, 20_000))) {
        await stopChild(child);
        throw new Error('Restate cold start failed');
      }
      coldMs.push(Number((performance.now() - t0).toFixed(1)));
      await stopChild(child);
      await delay(100);
    }

    // 2. Start Restate server + Python VirtualObject service
    const runDir = path.join(tmp, 'run');
    fs.mkdirSync(runDir, { recursive: true });
    const ingressPort = await allocPort();
    const adminPort = await allocPort();
    const nodePort = await allocPort();
    const svcPort = await allocPort();
    const cfg = writeRestateConfig(runDir, ingressPort, adminPort, nodePort);

    svc = spawnPinned(HYPERCORN_BIN, ['--bind', `127.0.0.1:${svcPort}`, 'restate_agent:app'], {
      cwd: SVC_DIR,
      env: { ...process.env, MOCK_LLM_BASE_URL: mock.baseUrl, NO_PROXY: '127.0.0.1,localhost' },
      stdio: 'ignore',
    });
    await delay(1200);

    srv = spawnPinned(RESTATE_BIN, ['--config-file', cfg], { stdio: 'ignore' });
    if (!(await waitHttpOk(`http://127.0.0.1:${adminPort}/health`, 20_000))) {
      throw new Error('Restate server failed to become healthy');
    }

    // Register service deployment
    const reg = await fetch(`http://127.0.0.1:${adminPort}/deployments`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ uri: `http://127.0.0.1:${svcPort}` }),
    });
    if (!reg.ok) {
      throw new Error(`Restate deployment registration failed: ${reg.status} ${await reg.text()}`);
    }
    await delay(300);

    const idleServerMb = measureProcessTreeMemory(srv.pid).rssMb;
    const idleWorkerMb = measureProcessTreeMemory(svc.pid).rssMb;
    const idleCombinedMb = Number((idleServerMb + idleWorkerMb).toFixed(2));

    const runTurn = async (sid, text) => {
      const t0 = performance.now();
      const r = await fetch(`http://127.0.0.1:${ingressPort}/AgentSession/${encodeURIComponent(sid)}/run_turn`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(text),
      });
      const j = r.ok ? await r.json() : null;
      return { ok: Boolean(r.ok && j?.reply && String(j.reply).includes('STAY-180')), ms: performance.now() - t0 };
    };

    await runTurn('warmup-0', 'Audit STAY-180 USD 210 warmup');

    const seq = [];
    for (let i = 0; i < 10; i += 1) {
      seq.push(await runTurn(`seq-${i}`, `Audit STAY-180 USD 210 seq-${i}`));
    }
    const seqStats = summarizeDenoisedLatencies(seq.map((x) => x.ms));

    const conc = {};
    for (const w of [10, 30]) {
      const sampler = createMultiSampler([srv.pid, svc.pid], 50);
      const t0 = performance.now();
      const res = await Promise.all(
        Array.from({ length: w }, (_, i) => runTurn(`c${w}-${i}`, `Audit STAY-180 USD 210 c${w}-${i}`))
      );
      const wall = (performance.now() - t0) / 1000;
      const mem = sampler.stop();
      conc[`c${w}`] = {
        ok: `${res.filter((x) => x.ok).length}/${w}`,
        qps: Number((res.filter((x) => x.ok).length / wall).toFixed(1)),
        p50Ms: Number(percentile(res.map((x) => x.ms), 50).toFixed(1)),
        peakRssMb: mem.peakRssMb,
      };
    }

    const warmIds = Array.from({ length: 20 }, (_, i) => `warm-${i}`);
    const samplerW = createMultiSampler([srv.pid, svc.pid], 50);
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

    // SIGKILL durability check
    const survIds = warmIds.slice(0, 10);
    srv.kill('SIGKILL');
    await delay(200);
    const tr0 = performance.now();
    srv = spawnPinned(RESTATE_BIN, ['--config-file', cfg], { stdio: 'ignore' });
    if (!(await waitHttpOk(`http://127.0.0.1:${adminPort}/health`, 20_000))) {
      throw new Error('Restate SIGKILL recovery failed');
    }
    // Wait until ingress can serve a real read (partition ready), then check all 10 sessions
    let survived = 0;
    let lastProbeStatus = 0;
    let lastProbeText = '';
    for (let attempt = 0; attempt < 40; attempt += 1) {
      const probe = await fetch(`http://127.0.0.1:${ingressPort}/AgentSession/${encodeURIComponent(survIds[0])}/get_history`, {
        method: 'POST',
      });
      lastProbeStatus = probe.status;
      lastProbeText = await probe.text();
      if (probe.ok) break;
      await delay(50);
    }
    const recoveryMs = Number((performance.now() - tr0).toFixed(1));
    for (const sid of survIds) {
      const r = await fetch(`http://127.0.0.1:${ingressPort}/AgentSession/${encodeURIComponent(sid)}/get_history`, {
        method: 'POST',
      });
      if (r.ok) {
        const j = await r.json();
        if (j?.exists) survived += 1;
      }
    }
    if (survived === 0) console.error('Restate probe debug:', lastProbeStatus, lastProbeText);

    const result = {
      name: 'Restate 1.8.2 (Rust Server + Python SDK VirtualObject)',
      layer: 'L2',
      storage: 'RocksDB + Bifrost Durable Log',
      envAudit,
      noiseWindow: measureNoiseWindow(envAudit.environment),
      coldStartP50Ms: Number(percentile(coldMs, 50).toFixed(1)),
      idleRssMb: idleCombinedMb,
      idleBreakdownMb: { restateServer: idleServerMb, pythonWorker: idleWorkerMb },
      seqOk: `${seq.filter((x) => x.ok).length}/${seq.length}`,
      seqStats,
      seqP50Ms: seqStats.p50Ms,
      seqP99Ms: seqStats.p99Ms,
      concurrency: conc,
      warm20x3: { ok: `${warmOk}/60`, qps: Number((warmOk / warmWall).toFixed(1)), peakRssMb: warmMem.peakRssMb },
      sigkill: { recoveryMs, survived: `${survived}/10` },
    };
    console.log(JSON.stringify(result, null, 2));
    fs.writeFileSync(path.join(__dirname, 'restate-results.json'), JSON.stringify(result, null, 2) + '\n');
  } finally {
    await stopChild(srv);
    await stopChild(svc);
    await mock.close();
    fs.rmSync(tmp, { recursive: true, force: true });
    lock.release();
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
