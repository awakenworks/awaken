#!/usr/bin/env node
/**
 * Layer 4a Benchmark: Awaken on PostgreSQL 16 (Single-Node + Distributed 1/2/4 Remote Workers)
 *
 * Uses bench-guard.mjs for:
 *   - Cross-process lock + environment/PSI preflight + hardware fingerprint
 *   - Core pinning: Coordinator/SUT on CCD0 (0-7), Load-gen/MockLLM on CCD1 (8-11), Postgres on (12-15)
 *   - Denoised latency statistics (raw P50/P95/P99 + IQR trimmed mean + MAD + outliersDropped)
 *   - Real TLS 1.3 + signed AwakenWorker auth + RecipientKeyEnvelope for remote `awaken-worker` processes
 *   - Real Worker SIGKILL failover test + clean ephemeral Postgres teardown
 */
import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import https from 'node:https';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { performance } from 'node:perf_hooks';
import { setTimeout as delay } from 'node:timers/promises';

import { startMockLlmServer } from './mock-llm.mjs';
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
  resolveAwakenBinary,
  spawnPinned,
  summarizeDenoisedLatencies,
} from './bench-guard.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const AWAKEN_BIN = resolveAwakenBinary('awaken', 'AWAKEN_RELEASE_BIN');
const WORKER_BIN = resolveAwakenBinary('awaken-worker', 'AWAKEN_WORKER_BIN');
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

async function waitHttpOk(url, timeoutMs = 25_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const r = await fetch(url, { signal: AbortSignal.timeout(1500) });
      if (r.ok) return true;
    } catch {}
    await delay(30);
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

function generateSelfSignedCert(dir) {
  const caKey = path.join(dir, 'ca.key');
  const caCert = path.join(dir, 'ca.crt');
  const keyPath = path.join(dir, 'server.key');
  const csrPath = path.join(dir, 'server.csr');
  const certPath = path.join(dir, 'server.crt');
  const extPath = path.join(dir, 'leaf.ext');
  execFileSync('openssl', [
    'req', '-x509', '-newkey', 'rsa:2048', '-nodes',
    '-keyout', caKey, '-out', caCert, '-days', '1',
    '-subj', '/CN=AwakenBenchCA',
    '-addext', 'basicConstraints=critical,CA:TRUE',
    '-addext', 'keyUsage=critical,keyCertSign,cRLSign',
  ], { stdio: 'pipe' });
  execFileSync('openssl', [
    'req', '-newkey', 'rsa:2048', '-nodes',
    '-keyout', keyPath, '-out', csrPath,
    '-subj', '/CN=127.0.0.1',
  ], { stdio: 'pipe' });
  fs.writeFileSync(extPath, [
    'basicConstraints=critical,CA:FALSE',
    'keyUsage=critical,digitalSignature,keyEncipherment',
    'extendedKeyUsage=serverAuth',
    'subjectAltName=IP:127.0.0.1,DNS:localhost',
  ].join('\n') + '\n');
  execFileSync('openssl', [
    'x509', '-req', '-in', csrPath, '-CA', caCert, '-CAkey', caKey, '-CAcreateserial',
    '-out', certPath, '-days', '1', '-extfile', extPath,
  ], { stdio: 'pipe' });
  return { keyPath, certPath, caCertPath: caCert };
}

function startTlsReverseProxy(tlsPort, targetPort, keyPath, certPath) {
  const server = https.createServer({
    key: fs.readFileSync(keyPath),
    cert: fs.readFileSync(certPath),
  }, (req, res) => {
    const proxyReq = http.request({
      hostname: '127.0.0.1',
      port: targetPort,
      path: req.url,
      method: req.method,
      headers: req.headers,
    }, (proxyRes) => {
      res.writeHead(proxyRes.statusCode || 502, proxyRes.headers);
      proxyRes.pipe(res);
    });
    proxyReq.on('error', () => {
      if (!res.headersSent) res.writeHead(502);
      res.end('upstream unavailable');
    });
    req.pipe(proxyReq);
  });
  return new Promise((resolve, reject) => {
    server.on('error', reject);
    server.listen(tlsPort, '127.0.0.1', () => resolve(server));
  });
}

async function startEphemeralPostgres(name, pgPort) {
  execFileSync('docker', [
    'run', '-d', '--rm',
    '--name', name,
    '--cpuset-cpus', '12-15',
    '-e', 'POSTGRES_USER=awaken',
    '-e', 'POSTGRES_PASSWORD=awaken_bench_pw',
    '-e', 'POSTGRES_DB=awaken_bench',
    '-p', `127.0.0.1:${pgPort}:5432`,
    'postgres:16-alpine',
    'postgres', '-c', 'max_connections=200', '-c', 'shared_buffers=256MB',
  ], { stdio: 'pipe' });

  const deadline = Date.now() + 25_000;
  while (Date.now() < deadline) {
    try {
      execFileSync('docker', ['exec', name, 'psql', '-h', '127.0.0.1', '-U', 'awaken', '-d', 'awaken_bench', '-c', 'SELECT 1'], { stdio: 'pipe' });
      return `postgres://awaken:awaken_bench_pw@127.0.0.1:${pgPort}/awaken_bench`;
    } catch {}
    await delay(250);
  }
  throw new Error('Postgres container did not become ready');
}

function createFreshDatabase(pgContainer, dbName) {
  execFileSync('docker', ['exec', pgContainer, 'psql', '-U', 'awaken', '-d', 'awaken_bench', '-c', `DROP DATABASE IF EXISTS ${dbName};`], { stdio: 'pipe' });
  execFileSync('docker', ['exec', pgContainer, 'psql', '-U', 'awaken', '-d', 'awaken_bench', '-c', `CREATE DATABASE ${dbName};`], { stdio: 'pipe' });
}

async function setupAgent(baseUrl, mockUrl, suffix) {
  const ws = await (await fetch(`${baseUrl}/v1/config/workspace-context`)).json();
  await fetch(`${baseUrl}/v1/config/provider-connections`, {
    method: 'POST', headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      idempotency_key: `pg-c-${suffix}`, workspace_id: ws.workspace_id, provider_id: 'anthropic',
      display_name: 'Mock', dialect: 'anthropic_messages', base_url: mockUrl, timeout_secs: 30, secret: 'k',
    }),
  });
  await fetch(`${baseUrl}/v1/config/agents/bench-agent`, {
    method: 'PUT', headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      id: 'bench-agent', name: 'Bench', description: 'L4a', model: { id: 'bench-model' },
      system: 'Verify STAY-180.', tools: [], mcp_servers: [], skills: [], max_steps: 4,
      plugins: [], plugin_config: {}, context_policy: { kind: 'keep_all' },
    }),
  });
  await fetch(`${baseUrl}/v1/config/agents/bench-agent/publish`, { method: 'POST' });
  return (await (await fetch(`${baseUrl}/v1/environments`, { headers: MANAGED_HEADERS })).json()).data[0].id;
}

function makeTurnHelpers(baseUrl, envId) {
  const createSession = async (title) => (await (await fetch(`${baseUrl}/v1/sessions`, {
    method: 'POST', headers: MANAGED_HEADERS,
    body: JSON.stringify({ agent: 'bench-agent', environment_id: envId, title }),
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
      signal: AbortSignal.timeout(45_000),
    });
    const rd = sr.body.getReader(); const dec = new TextDecoder(); let buf = ''; let ok = false;
    try {
      while (true) {
        const { value, done } = await rd.read(); if (done) break;
        buf += dec.decode(value, { stream: true });
        if (buf.includes('session.status_idle')) { ok = buf.includes('STAY-180'); break; }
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
  return { createSession, runTurn, runFresh };
}

async function benchAllInOnePostgres(mock, pgContainer, pgPort) {
  console.log('\n[L4a-1] Awaken All-in-One on PostgreSQL 16 (CCD0 0-7 pinned)...');
  createFreshDatabase(pgContainer, 'awaken_aio');
  const dbUrl = `postgres://awaken:awaken_bench_pw@127.0.0.1:${pgPort}/awaken_aio`;
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'l4-pg-aio-'));
  const dataDir = path.join(tmp, 'data');
  fs.mkdirSync(dataDir, { recursive: true });
  const mgmtUrlFile = path.join(tmp, 'mgmt-db.url');
  fs.writeFileSync(mgmtUrlFile, dbUrl, { mode: 0o600 });

  const writeCfg = (p) => {
    const c = path.join(tmp, `aio-${p}.toml`);
    fs.writeFileSync(c, [
      'mode = "local"', 'role = "all-in-one"', `bind = "127.0.0.1:${p}"`,
      'no_browser = true', 'identity_mode = "no-login"', `data_dir = "${dataDir}"`,
      `runtime_database_url = "${dbUrl}"`,
      `management_database_url_file = "${mgmtUrlFile}"`,
      'expected_platform_workspace_id = "ws-bench-pg"',
      'postgres_max_connections = 32',
      'sandbox_tier = "local"', 'acp_clis = []',
    ].join('\n') + '\n');
    return c;
  };
  const initCfg = writeCfg(await allocPort());
  execFileSync(AWAKEN_BIN, ['database', 'migrate', '--config', initCfg, '--initialize-installation', '--initialization-reference', 'l4-pg-aio'], { env: cleanEnv(), stdio: 'pipe' });

  const port = await allocPort();
  const cfg = writeCfg(port);
  const t0Start = performance.now();
  let srv = spawnPinned(AWAKEN_BIN, ['all-in-one', '--config', cfg, '--no-browser'], { env: cleanEnv(), stdio: 'ignore' });
  const baseUrl = `http://127.0.0.1:${port}`;
  if (!(await waitHttpOk(`${baseUrl}/readyz`))) throw new Error('Awaken PG All-in-One failed to start');
  const coldStartMs = Number((performance.now() - t0Start).toFixed(1));
  await delay(500);
  const idle = measureProcessTreeMemory(srv.pid);

  const envId = await setupAgent(baseUrl, mock.baseUrl, 'aio');
  const { createSession, runTurn, runFresh } = makeTurnHelpers(baseUrl, envId);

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

  const warmIds = await Promise.all(Array.from({ length: 20 }, (_, i) => createSession(`warm-${i}`)));
  const samplerW = createMemorySampler(srv.pid, 50);
  const tw0 = performance.now();
  const wRes = await Promise.all(warmIds.map(async (sid) => {
    let ok = 0;
    for (let t = 0; t < 3; t += 1) {
      if ((await runTurn(sid, `Audit STAY-180 USD 210 t-${t}`)).ok) ok += 1;
    }
    return ok;
  }));
  const warmWall = (performance.now() - tw0) / 1000;
  const warmMem = samplerW.stop();
  const warmOk = wRes.reduce((a, b) => a + b, 0);

  // SIGKILL recovery
  const survIds = warmIds.slice(0, 10);
  srv.kill('SIGKILL');
  await delay(200);
  const tr0 = performance.now();
  srv = spawnPinned(AWAKEN_BIN, ['all-in-one', '--config', cfg, '--no-browser'], { env: cleanEnv(), stdio: 'ignore' });
  if (!(await waitHttpOk(`${baseUrl}/readyz`))) throw new Error('Awaken PG SIGKILL recovery failed');
  const recoveryMs = Number((performance.now() - tr0).toFixed(1));
  let survived = 0;
  for (const sid of survIds) {
    if ((await fetch(`${baseUrl}/v1/sessions/${sid}`, { headers: MANAGED_HEADERS })).ok) survived += 1;
  }

  await stopChild(srv);
  fs.rmSync(tmp, { recursive: true, force: true });
  return {
    name: 'Awaken All-in-One (PostgreSQL 16 · Single-Node)',
    coldStartMs,
    idleRssMb: idle.rssMb,
    seqOk: `${seq.filter((x) => x.ok).length}/${seq.length}`,
    seqStats,
    concurrency: conc,
    warm20x3: { ok: `${warmOk}/60`, qps: Number((warmOk / warmWall).toFixed(1)), peakRssMb: warmMem.peakRssMb },
    sigkill: { recoveryMs, survived: `${survived}/10` },
  };
}

async function benchDistributedWorkers(mock, pgContainer, pgPort, workerCounts = [1, 2, 4]) {
  console.log('\n[L4a-2] Awaken Distributed (Coordinator + PostgreSQL 16 + TLS + Signed Auth + 1/2/4 Remote Workers)...');
  createFreshDatabase(pgContainer, 'awaken_dist');
  const dbUrl = `postgres://awaken:awaken_bench_pw@127.0.0.1:${pgPort}/awaken_dist`;
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'l4-pg-dist-'));
  const dataDir = path.join(tmp, 'coord-data');
  fs.mkdirSync(dataDir, { recursive: true });
  const mgmtUrlFile = path.join(tmp, 'mgmt-db.url');
  fs.writeFileSync(mgmtUrlFile, dbUrl, { mode: 0o600 });

  const { keyPath, certPath, caCertPath } = generateSelfSignedCert(tmp);
  const envKeyFile = path.join(tmp, 'envelope-keys.json');
  fs.writeFileSync(envKeyFile, JSON.stringify({
    ttl_seconds: 3600,
    keys: [{
      id: 'k-worker-bench',
      holder: { boundary: 'worker', trust_domain: 'awaken.worker' },
      key_base64: crypto.randomBytes(32).toString('base64'),
    }],
  }), { mode: 0o600 });

  const maxW = Math.max(...workerCounts);
  const allCreds = [];
  const workerCredFiles = {};
  for (let i = 1; i <= maxW; i += 1) {
    const cred = {
      worker_id: `dist-worker-${i}`,
      key_id: `k-${i}`,
      credential_id: `cred-${i}`,
      secret_base64: crypto.randomBytes(32).toString('base64'),
    };
    allCreds.push(cred);
    const f = path.join(tmp, `worker-${i}.json`);
    fs.writeFileSync(f, JSON.stringify(cred), { mode: 0o600 });
    workerCredFiles[i] = f;
  }
  const trustCredsFile = path.join(tmp, 'trust-workers.json');
  fs.writeFileSync(trustCredsFile, JSON.stringify(allCreds), { mode: 0o600 });

  const pubPort = await allocPort();
  const intPort = await allocPort();
  const tlsPort = await allocPort();
  const coordCfg = path.join(tmp, 'coordinator.toml');
  fs.writeFileSync(coordCfg, [
    'mode = "local"', 'role = "all-in-one"',
    `bind = "127.0.0.1:${pubPort}"`,
    `internal_bind = "127.0.0.1:${intPort}"`,
    'run_local_pool = false',
    'no_browser = true', 'identity_mode = "no-login"',
    `data_dir = "${dataDir}"`,
    `runtime_database_url = "${dbUrl}"`,
    `management_database_url_file = "${mgmtUrlFile}"`,
    'expected_platform_workspace_id = "ws-bench-pg"',
    'postgres_max_connections = 48',
    `worker_trust_credentials_file = "${trustCredsFile}"`,
    `worker_request_credential_file = "${workerCredFiles[1]}"`,
    `credential_envelope_keys_file = "${envKeyFile}"`,
    'sandbox_tier = "local"', 'acp_clis = []',
  ].join('\n') + '\n');

  execFileSync(AWAKEN_BIN, ['database', 'migrate', '--config', coordCfg, '--initialize-installation', '--initialization-reference', 'l4-pg-dist'], { env: cleanEnv(), stdio: 'pipe' });

  const tlsProxy = await startTlsReverseProxy(tlsPort, intPort, keyPath, certPath);
  const coord = spawnPinned(AWAKEN_BIN, ['all-in-one', '--config', coordCfg, '--no-browser'], {
    cores: '0-3', env: cleanEnv(), stdio: 'ignore',
  });
  const baseUrl = `http://127.0.0.1:${pubPort}`;
  const workers = [];

  try {
    if (!(await waitHttpOk(`${baseUrl}/readyz`))) throw new Error('Distributed Coordinator failed to start');
    const envId = await setupAgent(baseUrl, mock.baseUrl, 'dist');
    const { createSession, runTurn, runFresh } = makeTurnHelpers(baseUrl, envId);

    const spawnWorker = async (idx) => {
      const wDir = path.join(tmp, `w-${idx}`);
      fs.mkdirSync(wDir, { recursive: true });
      const adminPort = await allocPort();
      const wCfg = path.join(tmp, `worker-${idx}.toml`);
      fs.writeFileSync(wCfg, [
        'mode = "server"', 'role = "worker"',
        `data_dir = "${wDir}"`,
        `worker_id = "dist-worker-${idx}"`,
        `worker_admin_listen = "127.0.0.1:${adminPort}"`,
        `worker_server = "https://127.0.0.1:${tlsPort}"`,
        `worker_server_ca_certificate_file = "${caCertPath}"`,
        `worker_request_credential_file = "${workerCredFiles[idx]}"`,
        `credential_envelope_keys_file = "${envKeyFile}"`,
        'worker_max_concurrent = 16',
        'sandbox_tier = "local"', 'acp_clis = []',
      ].join('\n') + '\n');
      const child = spawnPinned(WORKER_BIN, ['--config', wCfg], {
        cores: '4-7', env: cleanEnv(), stdio: ['ignore', 'ignore', 'pipe'],
      });
      let errBuf = '';
      child.stderr.on('data', (d) => { errBuf += d.toString('utf8'); });
      workers.push(child);
      if (!(await waitHttpOk(`http://127.0.0.1:${adminPort}/readyz`, 15_000))) {
        throw new Error(`dist-worker-${idx} failed to become ready (exit=${child.exitCode}): ${errBuf.slice(-500)}`);
      }
      return child;
    };

    const scaling = {};
    for (const targetCount of workerCounts) {
      while (workers.length < targetCount) {
        await spawnWorker(workers.length + 1);
      }
      await delay(1000); // allow worker registration & heartbeat
      if (targetCount === 1) await runFresh('dist-warmup');

      // Burst C=30 fresh sessions
      const t0 = performance.now();
      const bRes = await Promise.all(Array.from({ length: 30 }, (_, i) => runFresh(`w${targetCount}-c30-${i}`)));
      const bWall = (performance.now() - t0) / 1000;
      const bOk = bRes.filter((x) => x.ok);

      // Warm 20x3
      const wIds = await Promise.all(Array.from({ length: 20 }, (_, i) => createSession(`w${targetCount}-warm-${i}`)));
      const tw0 = performance.now();
      const wRes = await Promise.all(wIds.map(async (sid) => {
        let ok = 0;
        for (let t = 0; t < 3; t += 1) {
          if ((await runTurn(sid, `Audit STAY-180 USD 210 w${targetCount}-t${t}`)).ok) ok += 1;
        }
        return ok;
      }));
      const wWall = (performance.now() - tw0) / 1000;
      const wOk = wRes.reduce((a, b) => a + b, 0);

      scaling[`workers_${targetCount}`] = {
        workers: targetCount,
        burstC30Ok: `${bOk.length}/30`,
        burstC30Qps: Number((bOk.length / bWall).toFixed(1)),
        burstC30P50Ms: Number(percentile(bRes.map((x) => x.ms), 50).toFixed(1)),
        warm20x3Ok: `${wOk}/60`,
        warm20x3Qps: Number((wOk / wWall).toFixed(1)),
      };
      console.log(`  [Distributed ${targetCount} Worker(s)]:`, JSON.stringify(scaling[`workers_${targetCount}`]));
    }

    // Worker SIGKILL Failover test: kill 2 of 4 workers mid-burst, verify 10/10 still complete!
    const failoverSessions = await Promise.all(Array.from({ length: 10 }, (_, i) => createSession(`failover-${i}`)));
    workers[0].kill('SIGKILL');
    workers[1].kill('SIGKILL');
    const tf0 = performance.now();
    const fRes = await Promise.all(failoverSessions.map((sid, i) => runTurn(sid, `Failover STAY-180 ${i}`)));
    const failoverMs = Number((performance.now() - tf0).toFixed(1));
    const failoverOk = fRes.filter((x) => x.ok).length;

    return {
      name: 'Awaken Distributed (Coordinator + PostgreSQL 16 + TLS + Signed Workers)',
      scaling,
      workerSigkillFailover: { killedWorkers: 2, survivingWorkers: workers.length - 2, ok: `${failoverOk}/10`, wallMs: failoverMs },
    };
  } finally {
    for (const w of workers) await stopChild(w);
    await stopChild(coord);
    await new Promise((r) => tlsProxy.close(r));
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

async function main() {
  const lock = await acquireBenchLock();
  pinCurrentProcessToClientCores();
  const envAudit = await checkEnvironmentConstraints({ waitQuietSec: 5 });
  const mock = await startMockLlmServer();
  const pgName = `awaken-bench-pg-${process.pid}`;
  const pgPort = await allocPort();

  try {
    await startEphemeralPostgres(pgName, pgPort);
    const aioPg = await benchAllInOnePostgres(mock, pgName, pgPort);
    console.log('[L4a-1 RESULT]', JSON.stringify(aioPg, null, 2));
    const distPg = await benchDistributedWorkers(mock, pgName, pgPort, [1, 2, 4]);

    const report = {
      generatedAt: new Date().toISOString(),
      envAudit,
      noiseWindow: measureNoiseWindow(envAudit.environment),
      allInOnePostgres: aioPg,
      distributedPostgres: distPg,
    };
    console.log('\n[L4a SUMMARY]\n' + JSON.stringify(report, null, 2));
    fs.writeFileSync(path.join(__dirname, 'distributed-pg-results.json'), JSON.stringify(report, null, 2) + '\n');
  } finally {
    try { execFileSync('docker', ['rm', '-f', pgName], { stdio: 'ignore' }); } catch {}
    await mock.close();
    lock.release();
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
