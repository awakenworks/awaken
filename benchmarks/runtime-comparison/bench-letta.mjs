#!/usr/bin/env node
/**
 * Layer 2 Benchmark: Letta 0.16.8 Server (Stateful Agent Runtime + SQLite)
 * Uses bench-guard.mjs for CCD0/CCD1 core pinning, environment preflight,
 * denoised IQR/MAD latency stats, and SIGKILL (kill -9) 10/10 durability check.
 */
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { performance } from 'node:perf_hooks';
import { setTimeout as delay } from 'node:timers/promises';

import {
  measureProcessTreeMemory,
  createMemorySampler,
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
const LETTA_BIN = path.join(__dirname, 'letta-srv/.venv/bin/letta');
const LETTA_PY = path.join(__dirname, 'letta-srv/.venv/bin/python');

async function startEphemeralPgVector(name, pgPort) {
  execFileSync('docker', [
    'run', '-d', '--rm',
    '--name', name,
    '--cpuset-cpus', '12-15',
    '-e', 'POSTGRES_USER=letta',
    '-e', 'POSTGRES_PASSWORD=letta_bench_pw',
    '-e', 'POSTGRES_DB=letta',
    '-p', `127.0.0.1:${pgPort}:5432`,
    'pgvector/pgvector:0.8.7-pg17',
    'postgres', '-c', 'max_connections=200', '-c', 'shared_buffers=256MB',
  ], { stdio: 'pipe' });

  const deadline = Date.now() + 25_000;
  while (Date.now() < deadline) {
    try {
      execFileSync('docker', ['exec', name, 'psql', '-h', '127.0.0.1', '-U', 'letta', '-d', 'letta', '-c', 'SELECT 1'], { stdio: 'pipe' });
      execFileSync('docker', ['exec', name, 'psql', '-h', '127.0.0.1', '-U', 'letta', '-d', 'letta', '-c', 'CREATE EXTENSION IF NOT EXISTS vector;'], { stdio: 'pipe' });
      return `postgresql://letta:letta_bench_pw@127.0.0.1:${pgPort}/letta?ssl=disable`;
    } catch {}
    await delay(250);
  }
  throw new Error('Letta pgvector container did not become ready');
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

async function waitHttpOk(url, timeoutMs = 45_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const r = await fetch(url, { signal: AbortSignal.timeout(1500) });
      if (r.ok) return true;
    } catch {}
    await delay(50);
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

async function startOpenAiMock() {
  const server = http.createServer((req, res) => {
    const chunks = [];
    req.on('data', (c) => chunks.push(c));
    req.on('end', () => {
      const raw = Buffer.concat(chunks).toString('utf8');
      let body = {};
      try { body = JSON.parse(raw); } catch {}
      if (process.env.LETTA_BENCH_DEBUG === '1') {
        console.error(`[MOCK] ${req.method} ${req.url} stream=${Boolean(body.stream)}`);
      }
      if (req.url?.includes('/models')) {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ object: 'list', data: [{ id: 'bench-model', object: 'model' }] }));
        return;
      }
      if (req.url?.includes('/embeddings')) {
        const inputs = Array.isArray(body.input) ? body.input : [body.input || ''];
        const vec = new Array(1536).fill(0.01);
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({
          object: 'list',
          data: inputs.map((_, i) => ({ object: 'embedding', index: i, embedding: vec })),
          model: body.model || 'text-embedding-3-small',
          usage: { prompt_tokens: 4, total_tokens: 4 },
        }));
        return;
      }
      if (req.url?.includes('/chat/completions')) {
        const tools = Array.isArray(body.tools) ? body.tools : [];
        const sendMsgTool = tools.find((t) => t?.function?.name === 'send_message');
        const message = sendMsgTool
          ? {
              role: 'assistant',
              content: null,
              tool_calls: [{
                id: 'call_1',
                type: 'function',
                function: {
                  name: 'send_message',
                  arguments: JSON.stringify({ message: 'Verified STAY-180: total USD 210.' }),
                },
              }],
            }
          : { role: 'assistant', content: 'Verified STAY-180: total USD 210.' };
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({
          id: 'chatcmpl-bench',
          object: 'chat.completion',
          created: Math.floor(Date.now() / 1000),
          model: body.model || 'bench-model',
          choices: [{ index: 0, message, finish_reason: sendMsgTool ? 'tool_calls' : 'stop' }],
          usage: { prompt_tokens: 40, completion_tokens: 18, total_tokens: 58 },
        }));
        return;
      }
      res.writeHead(404);
      res.end('not found');
    });
  });
  server.keepAliveTimeout = 65_000;
  server.headersTimeout = 66_000;
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  return {
    baseUrl: `http://127.0.0.1:${server.address().port}`,
    close: () => new Promise((r) => server.close(r)),
  };
}

async function main() {
  const lock = await acquireBenchLock();
  pinCurrentProcessToClientCores();
  const envAudit = await checkEnvironmentConstraints({ waitQuietSec: 5 });
  const mock = await startOpenAiMock();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'l2-letta-'));
  const pgName = `awaken-bench-letta-pg-${process.pid}`;
  const pgPort = await allocPort();
  let srv = null;

  try {
    const pgUri = await startEphemeralPgVector(pgName, pgPort);
    const cleanBase = { ...process.env };
    for (const k of Object.keys(cleanBase)) {
      if (/(PROXY|proxy|OPENAI_|ANTHROPIC_|GEMINI_)/.test(k)) delete cleanBase[k];
    }
    const lettaEnv = {
      ...cleanBase,
      HOME: tmp,
      LETTA_DIR: path.join(tmp, '.letta'),
      LETTA_PG_URI: pgUri,
      LETTA_DISABLE_TRACING: 'true',
      LETTA_TRACK_PROVIDER_TRACE: 'false',
      LETTA_LLM_API_LOGGING: 'false',
      OPENAI_API_KEY: 'bench-key', // awaken-allow(secret): local mock benchmark placeholder
      OPENAI_BASE_URL: `${mock.baseUrl}/v1`,
      NO_PROXY: '127.0.0.1,localhost',
      no_proxy: '127.0.0.1,localhost',
    };

    // Initialize PostgreSQL schema via Letta SQLAlchemy ORM metadata + messages sequence_id default
    execFileSync(LETTA_PY, [
      '-c',
      'import asyncio, letta.orm; from sqlalchemy import text; from letta.orm import Base; from letta.server.db import engine\nasync def init():\n  async with engine.begin() as conn:\n    await conn.run_sync(Base.metadata.create_all)\n    await conn.execute(text("CREATE SEQUENCE IF NOT EXISTS messages_sequence_id_seq"))\n    await conn.execute(text("ALTER TABLE messages ALTER COLUMN sequence_id SET DEFAULT nextval(\'messages_sequence_id_seq\')"))\n  await engine.dispose()\nasyncio.run(init())',
    ], { env: lettaEnv, stdio: 'pipe' });

    // 1. Cold start (2 trials)
    const coldMs = [];
    for (let i = 0; i < 2; i += 1) {
      const p = await allocPort();
      const t0 = performance.now();
      const child = spawnPinned(LETTA_BIN, ['server', '--host', '127.0.0.1', '--port', String(p)], {
        env: lettaEnv,
        stdio: ['ignore', 'ignore', 'pipe'],
      });
      let errBuf = '';
      child.stderr.on('data', (d) => { errBuf += d.toString('utf8'); });
      if (!(await waitHttpOk(`http://127.0.0.1:${p}/v1/health/`, 60_000))) {
        await stopChild(child);
        throw new Error(`Letta cold start failed: ${errBuf.slice(-800)}`);
      }
      coldMs.push(Number((performance.now() - t0).toFixed(1)));
      await stopChild(child);
      await delay(200);
    }

    // 2. Main benchmark server
    const port = await allocPort();
    const baseUrl = `http://127.0.0.1:${port}`;
    srv = spawnPinned(LETTA_BIN, ['server', '--host', '127.0.0.1', '--port', String(port)], {
      env: lettaEnv,
      stdio: process.env.LETTA_BENCH_DEBUG === '1' ? ['ignore', 'ignore', 'inherit'] : 'ignore',
    });
    if (!(await waitHttpOk(`${baseUrl}/v1/health/`, 60_000))) {
      throw new Error('Letta main start failed');
    }
    await delay(800);
    const idle = measureProcessTreeMemory(srv.pid);

    const createAgent = async (name) => {
      const r = await fetch(`${baseUrl}/v1/agents/`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({
          name,
          agent_type: 'letta_v1_agent',
          include_base_tools: false,
          system: 'Verify STAY-180.',
          llm_config: {
            model: 'bench-model',
            model_endpoint_type: 'openai',
            model_endpoint: `${mock.baseUrl}/v1`,
            context_window: 16384,
          },
          embedding_config: {
            embedding_endpoint_type: 'openai',
            embedding_endpoint: `${mock.baseUrl}/v1`,
            embedding_model: 'text-embedding-3-small',
            embedding_dim: 1536,
            embedding_chunk_size: 300,
          },
        }),
      });
      if (!r.ok) {
        const txt = await r.text();
        throw new Error(`Letta create agent failed: ${r.status} ${txt}`);
      }
      const j = await r.json();
      return j.id;
    };

    const runTurn = async (aid, text) => {
      const t0 = performance.now();
      const r = await fetch(`${baseUrl}/v1/agents/${aid}/messages`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ messages: [{ role: 'user', content: text }] }),
      });
      const txt = await r.text();
      return { ok: r.ok && txt.includes('STAY-180'), ms: performance.now() - t0 };
    };

    const runFresh = async (tag) => {
      const t0 = performance.now();
      const aid = await createAgent(tag);
      const r = await runTurn(aid, `Audit STAY-180 USD 210 ${tag}`);
      return { ok: r.ok, ms: performance.now() - t0, aid };
    };

    // Warmup
    await runFresh('warmup-0');

    // Sequential 8 fresh agent sessions
    const seq = [];
    for (let i = 0; i < 8; i += 1) seq.push(await runFresh(`seq-${i}`));
    const seqStats = summarizeDenoisedLatencies(seq.map((x) => x.ms));

    // Concurrent C=10 (fresh agents)
    const conc = {};
    for (const w of [10, 20]) {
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

    // Warm 10x3 turns
    const warmIds = await Promise.all(Array.from({ length: 10 }, (_, i) => createAgent(`warm-${i}`)));
    const samplerW = createMemorySampler(srv.pid, 50);
    const tw0 = performance.now();
    const wRes = await Promise.all(warmIds.map(async (aid) => {
      let ok = 0;
      for (let t = 0; t < 3; t += 1) {
        const r = await runTurn(aid, `Audit STAY-180 USD 210 t-${t}`);
        if (r.ok) ok += 1;
      }
      return ok;
    }));
    const warmWall = (performance.now() - tw0) / 1000;
    const warmMem = samplerW.stop();
    const warmOk = wRes.reduce((a, b) => a + b, 0);

    // SIGKILL durability check
    srv.kill('SIGKILL');
    await delay(250);
    const tr0 = performance.now();
    srv = spawnPinned(LETTA_BIN, ['server', '--host', '127.0.0.1', '--port', String(port)], {
      env: lettaEnv,
      stdio: 'ignore',
    });
    if (!(await waitHttpOk(`${baseUrl}/v1/health/`, 60_000))) {
      throw new Error('Letta SIGKILL recovery failed');
    }
    const recoveryMs = Number((performance.now() - tr0).toFixed(1));
    let survived = 0;
    for (const aid of warmIds) {
      const r = await fetch(`${baseUrl}/v1/agents/${aid}`);
      if (r.ok) survived += 1;
    }

    const result = {
      name: 'Letta 0.16.8 Server (Python · PostgreSQL + pgvector · 251 pkgs)',
      layer: 'L2',
      storage: 'PostgreSQL 17 + pgvector (asyncpg; SQLite removed in 0.16.x)',
      envAudit,
      noiseWindow: measureNoiseWindow(envAudit.environment),
      coldStartP50Ms: Number(percentile(coldMs, 50).toFixed(1)),
      idleRssMb: idle.rssMb,
      seqOk: `${seq.filter((x) => x.ok).length}/${seq.length}`,
      seqStats,
      concurrency: conc,
      warm10x3: { ok: `${warmOk}/30`, qps: Number((warmOk / warmWall).toFixed(1)), peakRssMb: warmMem.peakRssMb },
      sigkill: { recoveryMs, survived: `${survived}/10` },
    };
    console.log(JSON.stringify(result, null, 2));
    fs.writeFileSync(path.join(__dirname, 'letta-results.json'), JSON.stringify(result, null, 2) + '\n');
  } finally {
    await stopChild(srv);
    try { execFileSync('docker', ['rm', '-f', pgName], { stdio: 'ignore' }); } catch {}
    await mock.close();
    fs.rmSync(tmp, { recursive: true, force: true });
    lock.release();
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
