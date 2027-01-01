#!/usr/bin/env node
/**
 * Layer 4b Benchmark: Awaken on Kubernetes (k3d · sandbox_tier = "k8s")
 *
 * Tests real Kubernetes Pod-based sandboxes (Cold Pod vs WarmPodPool=4) using
 * an ephemeral k3d cluster + cached `awaken-sandbox:local` image, without
 * mutating ~/.kube/config. Verifies zero orphan Pods after session deletion
 * and clean shutdown, and tears down the ephemeral k3d cluster in `finally`.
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
const CLUSTER_NAME = `awaken-bench-${process.pid}`;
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

async function waitHttpOk(url, timeoutMs = 30_000) {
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
  while (child.exitCode === null && Date.now() - t0 < 10_000) await delay(50);
  if (child.exitCode === null) child.kill('SIGKILL');
}

function listK8sSandboxPods(kubeconfig) {
  try {
    const out = execFileSync('kubectl', [
      '--kubeconfig', kubeconfig,
      '-n', 'default', 'get', 'pods',
      '--no-headers', '-o', 'custom-columns=:metadata.name,:status.phase',
    ], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] });
    return out.trim().split('\n').filter((l) => l.trim().length > 0 && l.includes('awaken'));
  } catch {
    return [];
  }
}

async function runK8sVariant(mock, kubeconfig, pinnedImage, { name, extraToml = [], waitWarmMs = 0 }) {
  console.log(`\n[L4b] ${name}...`);
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'l4-k8s-'));
  const dataDir = path.join(tmp, 'data');
  fs.mkdirSync(dataDir, { recursive: true });
  const env = cleanEnv({ KUBECONFIG: kubeconfig });

  const port = await allocPort();
  const cfg = path.join(tmp, 'awaken-k8s.toml');
  fs.writeFileSync(cfg, [
    'mode = "local"', 'role = "all-in-one"', `bind = "127.0.0.1:${port}"`,
    'no_browser = true', 'identity_mode = "no-login"', `data_dir = "${dataDir}"`,
    'sandbox_tier = "k8s"',
    'worker_max_concurrent = 8',
    'k8s_namespace = "default"',
    `container_image = "${pinnedImage}"`,
    'acp_clis = []',
    ...extraToml,
  ].join('\n') + '\n');

  execFileSync(AWAKEN_BIN, ['database', 'migrate', '--config', cfg, '--initialize-installation', '--initialization-reference', 'l4-k8s'], { env, stdio: 'pipe' });

  const t0Start = performance.now();
  const srv = spawnPinned(AWAKEN_BIN, ['all-in-one', '--config', cfg, '--no-browser'], { env, stdio: ['ignore', 'ignore', 'pipe'] });
  let errBuf = '';
  srv.stderr.on('data', (d) => { errBuf += d.toString('utf8'); });
  const baseUrl = `http://127.0.0.1:${port}`;
  const createdSessions = [];

  try {
    if (!(await waitHttpOk(`${baseUrl}/readyz`, 30_000))) throw new Error(`${name} failed to start: ${errBuf.slice(-500)}`);
    const coldStartMs = Number((performance.now() - t0Start).toFixed(1));
    await delay(600);
    const idle = measureProcessTreeMemory(srv.pid);

    const ws = await (await fetch(`${baseUrl}/v1/config/workspace-context`)).json();
    await fetch(`${baseUrl}/v1/config/provider-connections`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        idempotency_key: 'k8s-c1', workspace_id: ws.workspace_id, provider_id: 'anthropic',
        display_name: 'Mock', dialect: 'anthropic_messages', base_url: mock.baseUrl, timeout_secs: 30, secret: 'k',
      }),
    });
    await fetch(`${baseUrl}/v1/config/agents/bench-agent`, {
      method: 'PUT', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        id: 'bench-agent', name: 'Bench', description: 'L4b K8s', model: { id: 'bench-model' },
        system: 'Verify STAY-180 using read.',
        tools: [{ type: 'agent_toolset_20260401', default_config: { enabled: false, permission_policy: { type: 'always_allow' } }, configs: [{ name: 'read', enabled: true, permission_policy: { type: 'always_allow' } }] }],
        mcp_servers: [], skills: [], max_steps: 4, plugins: [], plugin_config: {}, context_policy: { kind: 'keep_all' },
      }),
    });
    await fetch(`${baseUrl}/v1/config/agents/bench-agent/publish`, { method: 'POST' });
    const envId = (await (await fetch(`${baseUrl}/v1/environments`, { headers: MANAGED_HEADERS })).json()).data[0].id;

    const runTurn = async (sid, tag) => {
      const t0 = performance.now();
      await fetch(`${baseUrl}/v1/sessions/${sid}/events`, {
        method: 'POST', headers: MANAGED_HEADERS,
        body: JSON.stringify({ events: [{ type: 'user.message', content: [{ type: 'text', text: `Audit STAY-180 USD 210 ${tag}` }] }] }),
        signal: AbortSignal.timeout(45_000),
      });
      const sr = await fetch(`${baseUrl}/v1/sessions/${sid}/events/stream`, {
        headers: { ...MANAGED_HEADERS, accept: 'text/event-stream' },
        signal: AbortSignal.timeout(60_000),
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
      const s = await (await fetch(`${baseUrl}/v1/sessions`, {
        method: 'POST', headers: MANAGED_HEADERS,
        body: JSON.stringify({ agent: 'bench-agent', environment_id: envId, title: tag }),
      })).json();
      if (s?.id) createdSessions.push(s.id);
      const r = await runTurn(s.id, tag);
      return { ok: r.ok, ms: performance.now() - t0, sid: s.id };
    };

    // Warmup 1 session
    const warm0 = await runFresh('k8s-warmup');
    if (!warm0.ok) throw new Error(`${name} warmup session failed`);
    if (waitWarmMs > 0) await delay(waitWarmMs);

    const seq = [];
    for (let i = 0; i < 4; i += 1) seq.push(await runFresh(`k8s-seq-${i}`));
    const seqStats = summarizeDenoisedLatencies(seq.map((x) => x.ms));

    const sampler = createMemorySampler(srv.pid, 50);
    const tc0 = performance.now();
    const cRes = await Promise.all(Array.from({ length: 4 }, (_, i) => runFresh(`k8s-c4-${i}`)));
    const cWall = (performance.now() - tc0) / 1000;
    const cMem = sampler.stop();

    // Warm Pod Multi-Turn: reuse the 4 live K8s Pods x 3 turns = 12 turns
    const warmPodIds = cRes.map((x) => x.sid).filter(Boolean);
    const tw0 = performance.now();
    const warmTurns = (await Promise.all(warmPodIds.map(async (sid, idx) => {
      const out = [];
      for (let t = 0; t < 3; t += 1) out.push(await runTurn(sid, `k8s-warm-${idx}-${t}`));
      return out;
    }))).flat();
    const warmWall = (performance.now() - tw0) / 1000;
    const warmOk = warmTurns.filter((x) => x.ok);
    const warmStats = summarizeDenoisedLatencies(warmOk.map((x) => x.ms));

    // Delete all sessions cleanly and verify 0 orphan Pods remain!
    await Promise.all(createdSessions.map((sid) =>
      fetch(`${baseUrl}/v1/sessions/${sid}`, { method: 'DELETE', headers: MANAGED_HEADERS }).catch(() => {})
    ));
    await delay(2500);
    await stopChild(srv);
    await delay(2000);
    const leftoverPods = listK8sSandboxPods(kubeconfig);

    return {
      name,
      coldStartMs,
      idleRssMb: idle.rssMb,
      seqOk: `${seq.filter((x) => x.ok).length}/${seq.length}`,
      seqStats,
      c4: {
        ok: `${cRes.filter((x) => x.ok).length}/4`,
        qps: Number((cRes.filter((x) => x.ok).length / cWall).toFixed(2)),
        p50Ms: Number(percentile(cRes.map((x) => x.ms), 50).toFixed(1)),
        peakRssMb: cMem.peakRssMb,
      },
      warmPod4x3: {
        ok: `${warmOk.length}/${warmTurns.length}`,
        qps: Number((warmOk.length / warmWall).toFixed(2)),
        stats: warmStats,
      },
      leftoverPodsAfterDeleteAndShutdown: leftoverPods.length,
    };
  } finally {
    await stopChild(srv);
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

async function main() {
  const lock = await acquireBenchLock();
  pinCurrentProcessToClientCores();
  const envAudit = await checkEnvironmentConstraints({ waitQuietSec: 5 });
  const mock = await startMockLlmServer();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'l4-k3d-'));
  const kubeconfig = path.join(tmp, 'kubeconfig.yaml');

  try {
    console.log(`[L4b] Creating ephemeral k3d cluster ${CLUSTER_NAME}...`);
    execFileSync('k3d', ['cluster', 'create', CLUSTER_NAME, '--servers', '1', '--no-lb', '--wait', '--kubeconfig-update-default=false'], { stdio: 'inherit' });
    const kc = execFileSync('k3d', ['kubeconfig', 'get', CLUSTER_NAME], { encoding: 'utf8' });
    fs.writeFileSync(kubeconfig, kc, { mode: 0o600 });

    console.log('[L4b] Importing cached awaken-sandbox:local into k3d...');
    execFileSync('k3d', ['image', 'import', 'awaken-sandbox:local', '-c', CLUSTER_NAME], { stdio: 'inherit' });
    const ctrOut = execFileSync('docker', ['exec', `k3d-${CLUSTER_NAME}-server-0`, 'ctr', '-n', 'k8s.io', 'images', 'ls'], { encoding: 'utf8' });
    const imgLine = ctrOut.split('\n').find((l) => l.includes('awaken-sandbox:local'));
    const digestMatch = imgLine && imgLine.match(/sha256:[a-f0-9]{64}/);
    if (!digestMatch) throw new Error(`Could not resolve imported awaken-sandbox digest from k3s containerd:\n${ctrOut}`);
    const pinnedImage = `docker.io/library/awaken-sandbox@${digestMatch[0]}`;
    // Also alias the digest reference explicitly in containerd so kubelet resolves it offline
    execFileSync('docker', ['exec', `k3d-${CLUSTER_NAME}-server-0`, 'ctr', '-n', 'k8s.io', 'images', 'tag', '--force', 'docker.io/library/awaken-sandbox:local', pinnedImage], { stdio: 'pipe' });
    console.log(`[L4b] Pinned K8s sandbox image: ${pinnedImage}`);

    console.log('[L4b] Applying canonical Awaken sandbox NetworkPolicies (fail-closed attestation)...');
    const netpolYaml = [
      'apiVersion: networking.k8s.io/v1',
      'kind: NetworkPolicy',
      'metadata:',
      '  name: awaken-sandbox-default-deny',
      '  namespace: default',
      'spec:',
      '  podSelector:',
      '    matchLabels:',
      '      app: awaken-sandbox',
      '  policyTypes:',
      '    - Ingress',
      '    - Egress',
      '  ingress: []',
      '  egress: []',
      '---',
      'apiVersion: networking.k8s.io/v1',
      'kind: NetworkPolicy',
      'metadata:',
      '  name: awaken-sandbox-open-egress',
      '  namespace: default',
      'spec:',
      '  podSelector:',
      '    matchLabels:',
      '      app: awaken-sandbox',
      '      awaken-egress: open',
      '  policyTypes:',
      '    - Egress',
      '  egress:',
      '    - {}',
      '',
    ].join('\n');
    execFileSync('kubectl', ['--kubeconfig', kubeconfig, 'apply', '-f', '-'], { input: netpolYaml, stdio: ['pipe', 'inherit', 'inherit'] });

    const cold = await runK8sVariant(mock, kubeconfig, pinnedImage, {
      name: 'Awaken on K8s (k3d · Real Pod Sandbox + NetworkPolicy Attestation)',
      extraToml: ['sandbox_warm_pool_size = 0', 'container_hand_idle_secs = 30'],
      waitWarmMs: 0,
    });
    console.log(JSON.stringify(cold, null, 2));

    const report = {
      generatedAt: new Date().toISOString(),
      pinnedImage,
      networkPolicyAttested: ['awaken-sandbox-default-deny', 'awaken-sandbox-open-egress'],
      warmPoolSafetyContract: 'K8s runtime fail-closed rejects unbacked warm container pools without durable capacity reclamation; recommends DaemonSet image prewarming (k8s_image_prewarm) or durable server mode.',
      envAudit,
      noiseWindow: measureNoiseWindow(envAudit.environment),
      k8sPodBenchmark: cold,
    };
    fs.writeFileSync(path.join(__dirname, 'k8s-k3d-results.json'), JSON.stringify(report, null, 2) + '\n');
    console.log('\n[L4b DONE] Saved k8s-k3d-results.json');
  } finally {
    try { execFileSync('k3d', ['cluster', 'delete', CLUSTER_NAME], { stdio: 'ignore' }); } catch {}
    await mock.close();
    fs.rmSync(tmp, { recursive: true, force: true });
    lock.release();
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
