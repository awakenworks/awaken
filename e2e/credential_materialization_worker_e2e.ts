// Production Worker process E2E: the real `awaken-worker` artifact owns no authority
// database or seal key. A recipient-bound CSI-style projection supplies only the
// exact credential material pinned by its dispatch; Resource reads use the same
// authenticated Worker upstream and the result commits through the claim fence.
//
// Cause/effect decision table:
// P0 an ordinary Run carrying a frozen Session projection -> the same real
// Session and its Work fence remain required even without session_thread_id;
// P1 exact recipient + live expiry + payload marker + target + claim -> one
// provider call, one committed reply; P2 changed envelope/target dimensions
// fail in that same Worker without another provider call; P3 no
// authority DB/seal configuration -> Worker starts and leaves no authority
// files; P5 the current seed owner commits its exact Run as Ended
// and receives a durable receipt before terminal observation and Done removal;
// P6 remote upstream + registered installed capabilities -> the per-Thread
// Worker revalidates the SAME evidence before materialization; transport presence
// must not erase it. The concrete resolver owns the full unit decision table;
// this process test selects its four cross-boundary rejection causes.

import assert from 'node:assert/strict';
import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process';
import fs, { mkdtempSync } from 'node:fs';
import type { Server as HttpsServer } from 'node:https';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { deploymentEnv, spawnServer, stopServer, waitForPort, waitForValue } from './harness.mjs';
// @ts-ignore -- shared JavaScript fixture intentionally serves TS scenarios.
import { withoutAmbientProviderKeys } from './process_environment.mjs';
import { startFakeAnthropic } from './fixtures/fake_anthropic_fixture.mjs';
import {
  nativeProviderCandidateFixture,
  providerCredentialTargetFixture,
} from './fixtures/provider_candidate_fixture.mjs';
import { ordinaryRunDispatchFixture } from './fixtures/run_dispatch_fixture.mjs';
import {
  claimedCommitRequestFixture,
  terminalThreadCommitFixture,
} from './fixtures/thread_commit_fixture.mjs';
import {
  workdirWorkerManifestFixture,
  replaceHostModelCapabilitiesFixture,
  WORKER_INHERITED_TOOLSETS_CAPABILITY,
  WORKER_TOOL_RESULT_JOURNAL_CAPABILITY,
} from './fixtures/worker_manifest_fixture.mjs';
import { createTlsIdentityFixture } from './fixtures/tls_identity_fixture.mjs';
import { startTlsProxy, stopTlsProxy } from './fixtures/tls_proxy_fixture.mjs';
import { stableFingerprintFixture } from './fixtures/stable_fingerprint_fixture.mjs';
import { sqliteDatabaseForThread, sqliteScalar } from './sqlite.mjs';
// @ts-expect-error The shared Cargo artifact resolver is intentionally JavaScript.
import { WORKER_BIN_ENV, cargoExecutable } from './cargo_binary.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const PORT = Number(process.env.E2E_PORT ?? 38823);
const CONFIG_PORT = Number(process.env.E2E_CONFIG_PORT ?? 40823);
const TLS_PORT = Number(process.env.E2E_WORKER_PORT ?? 39824);
const BASE = `http://127.0.0.1:${PORT}`;
const CONFIG_BASE = `http://127.0.0.1:${CONFIG_PORT}`;
const WORKER_BASE = `https://127.0.0.1:${TLS_PORT}`;
const THREAD = 'credential-materialization-worker';
const SEAL_KEY = '1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef';
const PROVIDER_KEY = 'sk-worker-materialization-e2e'; // awaken-allow(secret):

function hexComponent(value: string): string {
  return Buffer.from(value).toString('hex');
}

function workerBinary(): string {
  return cargoExecutable({
    cwd: ROOT,
    packageName: 'awaken-worker',
    targetName: 'awaken-worker',
    prebuiltEnvironmentName: WORKER_BIN_ENV,
  });
}

async function request(
  method: string,
  pathname: string,
  body?: unknown,
  worker?: string,
  base = BASE,
) {
  const headers: Record<string, string> = {};
  if (body !== undefined) headers['content-type'] = 'application/json';
  if (worker) headers['x-awaken-worker-id'] = worker;
  const response = await fetch(`${base}${pathname}`, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await response.text();
  let json: any = null;
  try { json = text ? JSON.parse(text) : null; } catch { /* retain text for diagnostics */ }
  return { status: response.status, json, text };
}

async function seedIdentity() {
  const id = 'materialization-seed';
  const registered = await request('POST', '/v1/worker/register', {
    registration: {
      worker_id: id,
      incarnation_id: `${id}-${process.pid}`,
      manifest: workdirWorkerManifestFixture({
        buildDigest: id,
        // The server-created root freezes the child-toolset format. This seed
        // only claims it, but must still present the exact placement evidence.
        capabilities: [
          'host-executor/v1', 'native-runtime', 'session-resources/v1',
          WORKER_INHERITED_TOOLSETS_CAPABILITY,
          // The frozen Native root carries this exact journal codec.
          WORKER_TOOL_RESULT_JOURNAL_CAPABILITY,
        ],
      }),
    },
  }, id);
  assert.equal(registered.status, 200, registered.text);
  const identity = registered.json.worker.snapshot.identity;
  const heartbeat = await request('POST', '/v1/worker/heartbeat', {
    identity,
    heartbeat: { sequence: 1, ready: true, in_flight: 0 },
  }, id);
  assert.equal(heartbeat.status, 200, heartbeat.text);
  return { id, identity };
}

async function waitForReply(timeoutMs = 30_000) {
  const deadline = Date.now() + timeoutMs;
  let messages: any[] = [];
  while (Date.now() <= deadline) {
    const response = await request('GET', `/v1/durable/threads/${THREAD}/messages`);
    if (response.status === 200) {
      messages = response.json.messages ?? [];
      if (messages.some((message: any) => String(message.text ?? '').includes('FAKE:seed activation'))) {
        return messages;
      }
    }
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  throw new Error(`provider reply was not committed: ${JSON.stringify(messages)}`);
}

async function waitForRejectedRun(database: string, runId: string, expected: RegExp) {
  const phase: any = await waitForValue(() => {
    const serialized = sqliteScalar(
      database, 'SELECT phase FROM runtime_run_record WHERE run_id = ?', runId,
    );
    return serialized ? JSON.parse(String(serialized)) : null;
  }, (value: any) => Boolean(value?.Ended), `${runId} committed terminal Run`, {
    timeoutMs: 30_000, pollMs: 50,
  });
  assert.equal(phase?.Ended?.Error?.Inference?.code, 'binding_rejected',
    `${runId} must be rejected by the claimed Worker before execution: ${JSON.stringify(phase)}`);
  assert.match(phase.Ended.Error.Inference.message, expected, runId);
  await waitForValue(async () => {
    const observed = await request('GET', `/v1/durable/threads/${THREAD}/dispatches`);
    assert.equal(observed.status, 200, observed.text);
    return observed.json.dispatches.find((entry: any) => entry.run_id === runId);
  }, (row: any) => row === undefined, `${runId} exact dispatch settlement`, {
    timeoutMs: 30_000, pollMs: 50,
  });
}

async function assertIneligibleRun(runId: string) {
  // The canonical admission keeps a non-executable credential in the durable
  // queue for an exact renewed delivery. A placement reservation may show as
  // Leased, but it cannot start a physical attempt or call the provider.
  const row: any = await waitForValue(async () => {
    const observed = await request('GET', `/v1/durable/threads/${THREAD}/dispatches`);
    assert.equal(observed.status, 200, observed.text);
    return observed.json.dispatches.find((entry: any) => entry.run_id === runId);
  }, (value: any) => Boolean(value), `${runId} durable admission row`, {
    timeoutMs: 5_000, pollMs: 50,
  });
  assert.ok(['Pending', 'Leased'].includes(row.status),
    `${runId} must stay before execution: ${JSON.stringify(row)}`);
  assert.equal(row.attempts, 0, `${runId} started a physical attempt: ${JSON.stringify(row)}`);
}

async function main() {
  const storage = mkdtempSync(path.join(tmpdir(), 'awaken-materialization-worker-'));
  // TLS fixture rule T1: explicit IP SAN + the projected private CA lets the
  // production Worker reach only this HTTPS edge. T2: product admission and
  // certificate validation remain owned by WorkerUpstream/reqwest; this shared
  // fixture creates bytes but supplies no trust default or bypass.
  const tlsIdentity = createTlsIdentityFixture(storage, {
    caCommonName: 'Awaken E2E Worker CA',
    serverCommonName: '127.0.0.1',
    subjectAltNames: ['IP:127.0.0.1'],
  });
  const upstream = await startFakeAnthropic(PROVIDER_KEY);
  const management = spawnServer(
    'management',
    CONFIG_PORT,
    {
      ...deploymentEnv(storage, { identityMode: 'no-login', controlSealKey: SEAL_KEY }),
      // spawnServer runs the scenario composition, whose one explicit fixture
      // input is SESSION_DEPLOYMENT_STORAGE_DIR. HOME above configures the
      // management stores; this value configures its Coordinator runtime.
      SESSION_DEPLOYMENT_STORAGE_DIR: storage,
    },
  ).server;
  const cell = spawnServer('echo', PORT, {
    SESSION_DEPLOYMENT_INGRESS: 'durable',
    SESSION_DEPLOYMENT_STORAGE_DIR: storage,
    SESSION_DEPLOYMENT_DISABLE_LOCAL_POOL: '1',
  }).server;
  let worker: ChildProcessWithoutNullStreams | undefined;
  let tlsProxy: HttpsServer | undefined;
  let output = '';
  try {
    await waitForPort(CONFIG_PORT);
    await waitForPort(PORT);
    tlsProxy = await startTlsProxy(
      TLS_PORT,
      PORT,
      tlsIdentity.serverCertificate,
      tlsIdentity.serverKey,
    );
    // Causes: C1 the management installation resolves one local Workspace;
    // C2 credential authoring uses that exact context. Effect: E1 the vault
    // credential enters the scope this Worker will later consume. A forged
    // Workspace claim belongs to the config API's negative admission tests,
    // not this materialization path. Rule C1+C2=>E1.
    const workspaceContext = await request(
      'GET', '/v1/config/workspace-context', undefined, undefined, CONFIG_BASE,
    );
    assert.equal(workspaceContext.status, 200, workspaceContext.text);
    const workspace = workspaceContext.json?.workspace_id;
    assert.ok(workspace, 'management resolves a trusted Workspace');
    const credential = await request('POST', '/v1/config/credentials', {
      workspace_id: workspace,
      kind: 'vault',
      provider_id: 'anthropic',
      env_key: null,
      secret: PROVIDER_KEY,
    }, undefined, CONFIG_BASE);
    assert.equal(credential.status, 201, credential.text);

    const seed = await seedIdentity();
    assert.equal((await request(
      'POST', `/v1/durable/threads/${THREAD}/submit_background`, { text: 'seed activation' },
    )).status, 200);
    const claim = await request(
      'POST', '/v1/worker/dispatch/claim', { identity: seed.identity }, seed.id,
    );
    assert.equal(claim.status, 200, claim.text);
    const claimed = claim.json.claimed;
    assert.ok(claimed, 'seed activation claimed');

    const dispatch = ordinaryRunDispatchFixture(
      claimed.request,
      `${claimed.request.activation.run_id}-materialized`,
      THREAD,
    );
    // Resource-realization decision rule: C1 the seed carries the exact
    // Resource envelope; C2 Session command ownership is detached. R1=C1+C2
    // => E1 the ordinary cold Worker may prove Empty -> desired without a
    // coordinator-created sandbox. Missing C1 must fail before credential or
    // provider execution rather than infer a physical generation.
    assert.ok(
      dispatch.session_resources,
      'R1/E1 ordinary cold execution retains its exact Resource transition proof',
    );
    assert.ok(
      dispatch.session_runtime,
      'R1/E1 ordinary cold execution retains its frozen Runtime projection',
    );
    // The seed selected `echo-model`; this scenario replaces the complete
    // publication candidate with `fake-worker-model`. Keeping the old override
    // would correctly select outside the frozen candidate set and fail before
    // credential materialization. No override => use the new primary exactly.
    dispatch.activation.model_ref_override = null;
    // This fixture exercises an ordinary durable Run, not a Managed Session.
    // Its activation thread remains the commit/history boundary; inventing a
    // Session pointer would correctly require a corresponding Control record.
    // Raw Provider prerequisite: C-1 every required route coordinate is explicit
    // and the Anthropic dialect agrees with its adapter -> E-1 typed ingress can
    // enqueue the candidate for the materialization decision table below.
    // Constraint/K: the fixture has no defaults or validator; Rust candidate
    // deserialization owns structural validity. Rule P-1=C-1=>E-1; incomplete
    // route bytes are owned by worker_transport, not duplicated at Worker use.
    const publishedCandidate = nativeProviderCandidateFixture({
      binding: {
        ...structuredClone(dispatch.activation.snapshot.resolved_spec.model_binding),
        provider_identity_ref: 'anthropic',
        model_ref: 'fake-worker-model',
        backend_ref: 'genai',
      },
      providerRef: 'anthropic@1',
      routeRef: 'fake-endpoint@1',
      accessKind: 'direct',
      scopeId: credential.json.workspace_id,
      credential: {
        credential: { id: credential.json.id, revision: credential.json.version },
        material_source: 'control_plane_reference',
        envelope: {
          type: 'sealed_for_worker',
          envelope_ref: {
            id: 'materialization-envelope',
            payload_fingerprint: 'sha256:materialization-payload',
          },
          recipient: 'awaken.worker',
          expires_at_unix_ms: Date.now() + 120_000,
        },
        target: providerCredentialTargetFixture('anthropic'),
        usage: { type: 'provider_adapter' },
        policy: {
          allowed_plaintext_holders: [
            { boundary: 'worker', trust_domain: 'awaken.worker' },
            { boundary: 'workload', trust_domain: 'awaken.workload.acp' },
          ],
          model_exposure: 'forbidden',
        },
      },
      adapterKind: 'anthropic',
      apiDialect: 'anthropic_messages',
      baseUrl: `${upstream.url}/v1/`,
      upstreamModel: 'fake-worker-model',
    });
    dispatch.activation.snapshot.resolved_spec.model_binding = publishedCandidate;
    dispatch.activation.snapshot.resolved_spec.model_candidates = [];
    dispatch.inference_plaintext_holder = {
      boundary: 'worker', trust_domain: 'awaken.worker',
    };
    // Replace the seed's Host model demand with this explicit Provider
    // realization; retain every independent frozen codec and Resource demand.
    dispatch.placement.required_capabilities = replaceHostModelCapabilitiesFixture(
      dispatch.placement.required_capabilities, ['credential-source/v1', 'native-runtime'],
    );

    assert.equal((await request('POST', '/v1/worker/dispatch/enqueue', { request: dispatch }, seed.id)).status, 200);

    // P5: enqueueing the cloned materialization Run does not commit the seed
    // Run. Preserve the canonical commit -> durable receipt -> Done ordering;
    // negative recovery partitions remain owned by the Rust settlement table.
    const seedCommit = claimedCommitRequestFixture({
      claimed,
      commit: terminalThreadCommitFixture({
        runId: claimed.lease.run_id,
        threadId: claimed.request.activation.thread_id,
        messageId: `seed-terminal-${claimed.lease.run_id}`,
        text: 'seed ownership completed before credential materialization',
      }),
      ordinal: 0,
      expectedThreadVersion: 0,
    });
    const seedCommitted = await request(
      'POST',
      '/v1/worker/commit-claimed',
      { ...seedCommit, identity: seed.identity },
      seed.id,
    );
    assert.equal(seedCommitted.status, 200, seedCommitted.text);
    assert.ok(
      typeof seedCommitted.json.commit_sequence === 'number',
      'P5 durable seed receipt precedes Done settlement',
    );
    const settled = await request('POST', '/v1/worker/dispatch/settle', {
      run_id: claimed.lease.run_id,
      epoch: claimed.lease.epoch,
      outcome: 'Done',
      consumed: [],
      identity: seed.identity,
    }, seed.id);
    assert.equal(settled.json.settled, true, settled.text);

    const materialRoot = path.join(storage, 'projected-worker-credentials');
    const targetUseFingerprint = stableFingerprintFixture([
      [publishedCandidate.provisioning.provider_ref, publishedCandidate.provisioning.endpoint],
      (publishedCandidate.provisioning.credential as { usage: unknown }).usage,
    ]);
    const materialDirectory = path.join(
      materialRoot,
      'envelopes',
      hexComponent(publishedCandidate.provisioning.credential.envelope.envelope_ref.id),
      hexComponent(
        publishedCandidate.provisioning.credential.envelope.envelope_ref.payload_fingerprint,
      ),
      hexComponent(credential.json.id),
      String(credential.json.version),
      hexComponent(credential.json.workspace_id),
      hexComponent(targetUseFingerprint),
    );
    fs.mkdirSync(materialDirectory, { recursive: true });
    fs.writeFileSync(
      path.join(materialDirectory, 'payload_fingerprint'),
      `${publishedCandidate.provisioning.credential.envelope.envelope_ref.payload_fingerprint}\n`,
    );
    fs.writeFileSync(path.join(materialDirectory, 'secret'), PROVIDER_KEY);

    const workerConfig = path.join(storage, 'worker.toml');
    const workerRequestCredential = path.join(storage, 'worker-request-credential.json');
    fs.writeFileSync(workerRequestCredential, JSON.stringify({
      worker_id: 'materialization-worker',
      key_id: 'materialization-key',
      credential_id: 'materialization-request-credential',
      secret_base64: Buffer.from('materialization-worker-request-secret').toString('base64'),
    }));
    fs.writeFileSync(workerConfig, [
      `data_dir = ${JSON.stringify(path.join(storage, 'worker'))}`,
      'worker_id = "materialization-worker"',
      `worker_request_credential_file = ${JSON.stringify(workerRequestCredential)}`,
      `worker_server_ca_certificate_file = ${JSON.stringify(tlsIdentity.caCertificate)}`,
      `worker_credential_material_root = ${JSON.stringify(materialRoot)}`,
      'worker_admin_listen = "127.0.0.1:39823"',
      // Credential envelope materialization is this scenario's subject. The
      // test explicitly chooses the unsafe local tier so host bwrap support is
      // not an unrelated precondition; production remains Namespace by default.
      'sandbox_tier = "local"',
    ].join('\n'));
    worker = spawn(workerBinary(), ['--config', workerConfig, '--server', WORKER_BASE], {
      cwd: ROOT,
      env: {
        ...withoutAmbientProviderKeys(process.env),
        AWAKEN_E2E_SHUTDOWN_ON_STDIN_EOF: '1',
      },
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    worker.stdout.on('data', (chunk) => (output += chunk.toString()));
    worker.stderr.on('data', (chunk) => (output += chunk.toString()));
    const messages = await waitForReply().catch((error) => {
      throw new Error(`${error instanceof Error ? error.message : error}\nworker output:\n${output}`);
    });
    assert.equal(messages.filter((message: any) => String(message.text ?? '').includes('FAKE:seed activation')).length, 1);
    assert.ok(!output.includes(PROVIDER_KEY), 'plaintext provider credential never entered worker logs');
    assert.equal(
      upstream.requests.length,
      1,
      `only the valid pin reached the provider endpoint: ${JSON.stringify(upstream.requests)}`,
    );
    const runDatabase = sqliteDatabaseForThread(storage, THREAD, 'runtime_message');
    // G43-P02/P03 decision table. The same real Worker and same published
    // projection process every row; only one cause changes per row. P2's
    // binding_rejected terminal receipt proves the Worker rejected a claimed
    // attempt. P3 stays queued without a physical attempt so a future exact
    // delivery may renew it. Provider-request count proves both fences
    // precede external I/O.
    //
    // | Rule | Marker | Target | Expiry | Recipient | Effect |
    // | P1 | exact | exact | live | exact | one committed reply / one I/O |
    // | P2a | forged | exact | live | exact | payload rejection / no I/O |
    // | P2b | exact | changed | live | exact | target rejection / no I/O |
    // | P3a | exact | exact | expired | exact | no attempt / no I/O |
    // | P3b | exact | exact | live | wrong | no attempt / no I/O |
    const marker = path.join(materialDirectory, 'payload_fingerprint');
    const exactMarker = fs.readFileSync(marker);
    const otherTargetUseFingerprint = stableFingerprintFixture([
      [publishedCandidate.provisioning.provider_ref, {
        ...publishedCandidate.provisioning.endpoint,
        upstream_model: 'other-target-model',
      }],
      (publishedCandidate.provisioning.credential as { usage: unknown }).usage,
    ]);
    const otherTargetDirectory = path.join(
      path.dirname(materialDirectory), hexComponent(otherTargetUseFingerprint),
    );
    const rejectionCases: {
      rule: string;
      mutate: (candidate: any) => void;
      restore?: () => void;
      expected?: RegExp;
    }[] = [
      {
        rule: 'P2a',
        mutate: (_request: any) => fs.writeFileSync(marker, 'sha256:forged-payload\n'),
        expected: /credential material payload fingerprint mismatch/u,
      },
      {
        rule: 'P2b',
        mutate: (_candidate: any) => fs.renameSync(materialDirectory, otherTargetDirectory),
        restore: () => fs.renameSync(otherTargetDirectory, materialDirectory),
        expected: /credential material unavailable/u,
      },
      {
        rule: 'P3a',
        mutate: (candidate: any) => { candidate.provisioning.credential.envelope.expires_at_unix_ms = Date.now() - 1; },
      },
      {
        rule: 'P3b',
        mutate: (candidate: any) => { candidate.provisioning.credential.envelope.recipient = 'other.worker'; },
      },
    ];
    for (const { rule, mutate, restore, expected } of rejectionCases) {
      fs.writeFileSync(marker, exactMarker);
      const rejected = structuredClone(dispatch);
      const runId = `${dispatch.activation.run_id}-${rule}`;
      rejected.activation.run_id = runId;
      mutate(rejected.activation.snapshot.resolved_spec.model_binding);
      const enqueued = await request(
        'POST', '/v1/worker/dispatch/enqueue', { request: rejected }, seed.id,
      );
      assert.equal(enqueued.status, 200, `${rule} must reach the claimed Worker: ${enqueued.text}`);
      if (expected) await waitForRejectedRun(runDatabase, runId, expected);
      else await assertIneligibleRun(runId);
      assert.equal(worker.exitCode, null, `${rule} stopped the Worker`);
      assert.equal(upstream.requests.length, 1, `${rule} reached provider I/O`);
      restore?.();
    }
    const afterRejections = await request('GET', `/v1/durable/threads/${THREAD}/messages`);
    assert.equal(afterRejections.status, 200, afterRejections.text);
    assert.equal(afterRejections.json.messages.filter(
      (message: any) => String(message.text ?? '').includes('FAKE:seed activation'),
    ).length, 1, 'negative rows commit no second provider reply');
    for (const forbidden of [
      'credential.db', 'files.db', 'memory_fs.db', 'resources.db', 'control-seal.key',
    ]) {
      // Flat and V2 structured paths are both negative controls: a Worker
      // cannot become a credential or Resource authority after rollout.
      for (const stateRoot of [path.join(storage, 'worker'), path.join(storage, 'worker', 'state')]) {
        assert.equal(
          fs.existsSync(path.join(stateRoot, forbidden)),
          false,
          `${forbidden} must not become Worker authority`,
        );
      }
    }
    assert.equal(fs.existsSync(path.join(storage, 'worker', 'identity', 'control-seal.key')), false,
      'current-layout Control seal must not reach Worker');
    console.log('CREDENTIAL MATERIALIZATION WORKER TS E2E PASS: one exact Worker projection called the provider and committed once; payload and target replays were rejected after claim, while expired and wrong-recipient envelopes started no physical attempt; none reached provider I/O.');
  } finally {
    if (worker) await stopServer(worker).catch(() => {});
    if (tlsProxy) await stopTlsProxy(tlsProxy).catch(() => {});
    await stopServer(cell).catch(() => {});
    await stopServer(management).catch(() => {});
    upstream.close();
    fs.rmSync(storage, { recursive: true, force: true });
  }
}

main().catch((error) => {
  console.error('CREDENTIAL MATERIALIZATION WORKER TS E2E FAIL:', error);
  process.exitCode = 1;
});
