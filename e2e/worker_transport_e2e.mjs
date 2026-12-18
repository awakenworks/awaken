// The cross-node worker HTTP surface, end to end over the real server binary.
//
// A database-less worker drives runs and commits facts over HTTP — never opening
// the store. This exercises the two worker-facing seams the server now mounts:
//   - commit ingest  (POST /v1/worker/commit-claimed): the Worker pushes a
//     claim-fenced ThreadCommit,
//     the server (single writer) applies it; the fact reads back from the store,
//     and a redelivery is idempotent (at-least-once -> exactly-once effect).
//   - dispatch transport (POST /v1/worker/dispatch/claim): a worker claims runs
//     from the shared durable queue over HTTP; the endpoint is live and wired to
//     the real store (full enqueue->claim->settle semantics are proven in Rust).
//
// Run: node e2e/worker_transport_e2e.mjs

import assert from 'node:assert/strict';
import Anthropic from '@anthropic-ai/sdk';
import { sqliteRun, stringifyDurableJson } from './sqlite.mjs';
import { sessionResourceEnvelope } from './fixtures/session_resource_activation.mjs';
import { mkdtempSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import {
  pass,
  spawnServer,
  stopServer,
  waitForPort,
} from './harness.mjs';
import {
  nativeProviderCandidateFixture,
  providerCredentialTargetFixture,
} from './fixtures/provider_candidate_fixture.mjs';
import {
  claimedCommitRequestFixture,
  terminalThreadCommitFixture,
} from './fixtures/thread_commit_fixture.mjs';
import {
  workdirWorkerManifestFixture,
  replaceHostModelCapabilitiesFixture,
  WORKER_PROVIDER_CREDENTIAL_CAPABILITY,
  WORKER_INHERITED_TOOLSETS_CAPABILITY,
  WORKER_TOOL_RESULT_JOURNAL_CAPABILITY,
} from './fixtures/worker_manifest_fixture.mjs';

const PORT = Number(process.env.E2E_PORT ?? 38812);
const BASE = `http://127.0.0.1:${PORT}`;
const THREAD = 'worker-transport-1';
const ENV = {
  SESSION_DEPLOYMENT_INGRESS: 'durable',
  SESSION_DEPLOYMENT_STORAGE_DIR: mkdtempSync(path.join(tmpdir(), 'awaken-worker-transport-')),
  // Keep queued work available for this external worker instead of racing the
  // scenario host's in-process drain pool.
  SESSION_DEPLOYMENT_DISABLE_LOCAL_POOL: '1',
};
const WORKER = 'ts-worker-1';
let workerIdentity;

function claimedCommitRequest(claimed, text, expectedThreadVersion = 0) {
  const runId = claimed.lease.run_id;
  return claimedCommitRequestFixture({
    claimed,
    commit: terminalThreadCommitFixture({
      runId,
      threadId: claimed.request.activation.thread_id,
      messageId: `a-${runId}`,
      text,
    }),
    ordinal: 0,
    expectedThreadVersion,
  });
}

async function postJson(pathname, body, worker = WORKER) {
  const headers = { 'content-type': 'application/json' };
  if (worker !== null) headers['x-awaken-worker-id'] = worker;
  const payload = worker === WORKER && workerIdentity && pathname !== '/v1/worker/register'
    ? { ...body, identity: body.identity ?? workerIdentity }
    : body;
  const res = await fetch(`${BASE}${pathname}`, {
    method: 'POST',
    headers,
    body: JSON.stringify(payload),
  });
  const text = await res.text();
  let json;
  try {
    json = JSON.parse(text);
  } catch {
    json = null;
  }
  return { status: res.status, json, text };
}

async function postArtifact(claim, logicalPath) {
  // The empty-input BLAKE3 vector is pinned by awaken-resource-contract. Using
  // it here avoids introducing a second JavaScript digest implementation while
  // still proving that the real HTTP adapter verifies the canonical content id.
  // These effect ids are golden outputs of the authoritative Rust
  // `harvest_idempotency_key(thread, path, content_id)` codec; keeping only its
  // outputs here avoids a parallel JavaScript implementation of that protocol.
  const effectIds = {
    'reports/worker-result.bin': 'bd6621118ab6791fcaad701974515e5b69b5df0e15af8fb7b143ed71acd6ebfe',
    'reports/late-result.bin': '45ee230c33ddf619c3287b49c030f52bf751f680fe9a8251cfc33db8924aa68c',
  };
  assert.equal(claim.request.activation.thread_id, 'worker-dispatch-auth-1');
  assert.ok(effectIds[logicalPath], `missing canonical artifact effect fixture for ${logicalPath}`);
  const metadata = {
    claim: {
      run_id: claim.lease.run_id,
      owner: claim.lease.owner,
      epoch: claim.lease.epoch,
    },
    identity: workerIdentity,
    workspace_id: claim.request.execution_scope,
    session_id: claim.request.activation.thread_id,
    logical_path: logicalPath,
    mime_type: 'application/octet-stream',
    content_id: 'af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262',
    effect_id: effectIds[logicalPath],
  };
  const response = await fetch(`${BASE}/v1/worker/resources/files/artifacts`, {
    method: 'POST',
    headers: {
      'content-type': 'application/octet-stream',
      'x-awaken-worker-id': WORKER,
      'x-awaken-artifact-publication': Buffer.from(JSON.stringify(metadata)).toString('base64url'),
    },
    body: Buffer.alloc(0),
  });
  const text = await response.text();
  let json;
  try {
    json = JSON.parse(text);
  } catch {
    json = null;
  }
  return { status: response.status, json, text };
}

async function registerReadyWorker() {
  const registration = await postJson('/v1/worker/register', {
    registration: {
      worker_id: WORKER,
      incarnation_id: `${WORKER}-${process.pid}`,
      manifest: workdirWorkerManifestFixture({
        buildDigest: 'worker-transport-e2e',
        capabilities: [
          'credential-source/v1',
          'host-executor/v1',
          'native-runtime',
          // The fresh root activation freezes the child-toolset format. The
          // shipped Worker advertises this same capability; this transport
          // fixture claims and commits without executing the inherited tools.
          WORKER_INHERITED_TOOLSETS_CAPABILITY,
          // The frozen Native root carries this exact journal codec.
          WORKER_TOOL_RESULT_JOURNAL_CAPABILITY,
          // This fixture claims a Session-owned root. The placement contract
          // therefore requires the Worker to realize its frozen Resources;
          // omitting this capability must yield no claim, not a local bypass.
          'session-resources/v1',
          WORKER_PROVIDER_CREDENTIAL_CAPABILITY,
        ],
      }),
    },
  });
  assert.equal(registration.status, 200, `worker registered: ${registration.text}`);
  workerIdentity = registration.json?.worker?.snapshot?.identity;
  assert.ok(workerIdentity, 'registration returns an incarnation-bound identity');
  const heartbeat = await postJson('/v1/worker/heartbeat', {
    heartbeat: { sequence: 1, ready: true, in_flight: 0 },
  });
  assert.equal(heartbeat.status, 200, `worker heartbeat accepted: ${heartbeat.text}`);
  assert.equal(heartbeat.json?.mutation, 'applied');
}

async function threadMessages(threadId = THREAD) {
  const res = await fetch(`${BASE}/v1/durable/threads/${threadId}/messages`);
  assert.equal(res.status, 200, 'durable thread messages readable');
  return (await res.json()).messages ?? [];
}

async function main() {
  const { server } = spawnServer('echo', PORT, ENV);
  try {
    await waitForPort(PORT, 180_000, server);

    // Every worker route is authenticated. The local composition uses the
    // compatibility identity header; cloud replaces the authenticator with a
    // WorkerLease/mTLS implementation behind the same port.
    const anonymous = await postJson('/v1/worker/commit-claimed', {}, null);
    assert.equal(anonymous.status, 401, `anonymous worker is rejected: ${anonymous.text}`);
    pass('worker transport rejects a request with no authenticated identity');
    await registerReadyWorker();

    // Session-realization authority cause graph:
    // C1 authenticated identity is current
    //   -> C2 asserted owner + Runtime incarnation are exact
    //   -> C3 asserted/requested expiries are live and monotonic
    //   -> C4 requested expiry is capped by the registry lease
    //   -> E1 invoke the one SessionRealizationControl port.
    // Any failed cause stops before Session-domain lookup or effects.
    //
    // | Rule | owner/incarnation | asserted/requested expiry | Result |
    // | S1 | wrong owner | live/monotonic | reject at C2 |
    // | S2 | wrong incarnation | live/monotonic | reject at C2 |
    // | S3 | exact | asserted zero sentinel (0) | reject at C2 |
    // | S4 | exact | requested expired | reject at C3 |
    // | S5 | exact | requested regresses | reject at C3 |
    // | S6 | exact | beyond registry | cap at C4; reaches Control |
    // | S7 | exact | bounded | reaches Control |
    // | S8 | exact | non-zero historical asserted (1) | reaches Control (Root decides liveness) |
    const incarnation = `${workerIdentity.worker_id}:${workerIdentity.generation}:${workerIdentity.incarnation_id}`;
    const boundedExpiry = Date.now() + 5_000;
    const renewCommand = (leaseOverrides = {}, requestedExpiresAt = boundedExpiry + 1_000) => ({
      session_id: 'sesn_worker_authority_probe',
      asserted_lease: {
        owner: workerIdentity.worker_id,
        runtime_incarnation: incarnation,
        epoch: 1,
        expires_at_unix_ms: boundedExpiry,
        ...leaseOverrides,
      },
      requested_expires_at_unix_ms: requestedExpiresAt,
    });
    const authorityCases = [
      ['S1', { owner: 'another-worker' }, boundedExpiry + 1_000, /does not match authenticated Worker authority/u],
      ['S2', { runtime_incarnation: 'another-incarnation' }, boundedExpiry + 1_000, /does not match authenticated Worker authority/u],
      ['S3', { expires_at_unix_ms: 0 }, boundedExpiry + 1_000, /does not match authenticated Worker authority/u],
      ['S4', {}, 1, /does not match authenticated Worker authority/u],
      ['S5', {}, boundedExpiry - 1, /cannot extend the asserted Session realization lease/u],
    ];
    for (const [rule, leaseOverride, requestedExpiry, errorPattern] of authorityCases) {
      const response = await postJson('/v1/worker/session/realization/renew', {
        command: renewCommand(leaseOverride, requestedExpiry),
      });
      assert.equal(response.status, 400, `${rule}: ${response.text}`);
      assert.match(response.text, errorPattern, rule);
    }
    for (const [rule, leaseOverride, requestedExpiry] of [
      ['S6', {}, Number.MAX_SAFE_INTEGER],
      ['S7', {}, boundedExpiry + 1_000],
      ['S8', { expires_at_unix_ms: 1 }, boundedExpiry + 1_000],
    ]) {
      const admitted = await postJson('/v1/worker/session/realization/renew', {
        command: renewCommand(leaseOverride, requestedExpiry),
      });
      assert.equal(admitted.status, 404, `${rule}: ${admitted.text}`);
      assert.equal(
        admitted.json?.realization_error?.kind,
        'not_found',
        `${rule} typed control result`,
      );
      assert.doesNotMatch(
        admitted.text,
        /does not match authenticated Worker authority|cannot extend/u,
        `${rule} passed the transport fence and reached the sole Session control port`,
      );
    }

    const wrongLease = {
      owner: 'another-worker',
      runtime_incarnation: incarnation,
      epoch: 1,
      expires_at_unix_ms: boundedExpiry,
    };
    for (const route of ['activate', 'acknowledge', 'fail']) {
      const command = route === 'activate'
        ? { session_id: 'sesn_worker_authority_probe', lease: wrongLease, mcp_receipts: [] }
        : route === 'acknowledge'
          ? { session_id: 'sesn_worker_authority_probe', lease: wrongLease, published: [], drained: [] }
          : { session_id: 'sesn_worker_authority_probe', lease: wrongLease, reason: 'probe' };
      const response = await postJson(`/v1/worker/session/realization/${route}`, { command });
      assert.equal(response.status, 400, `${route}: ${response.text}`);
      assert.match(response.text, /lease is not owned by the authenticated Worker incarnation/u);
    }
    pass('Session realization transport enforces exact lease-only renewal authority');

    // --- dispatch transport: the claim endpoint is live and wired to the store ---
    // Queue a real run, then claim it over the authenticated transport. Legacy
    // owner/time/lease fields in the body are deliberately malicious: the server
    // must ignore them and derive authority from the verified identity + clock.
    const dispatchThread = 'worker-dispatch-auth-1';
    const queued = await postJson(`/v1/durable/threads/${dispatchThread}/submit_background`, {
      text: 'carry model grant to worker',
    }, null);
    assert.equal(queued.status, 200, `background run queued: ${queued.text}`);
    const claim = await postJson('/v1/worker/dispatch/claim', {
      owner: 'forged-owner',
      lease_ms: 9_999_999,
      now_ms: 1,
    });
    assert.equal(claim.status, 200, `dispatch claim endpoint live: ${claim.text}`);
    const claimed = claim.json?.claimed;
    const dispatches = claimed
      ? null
      : await fetch(`${BASE}/v1/durable/threads/${dispatchThread}/dispatches`)
        .then(async (response) => ({ status: response.status, body: await response.text() }));
    assert.ok(
      claimed,
      `claim returns the queued run: ${claim.text}; dispatches=${JSON.stringify(dispatches)}`,
    );
    const leaseOwner = `${workerIdentity.worker_id}:${workerIdentity.generation}:${workerIdentity.incarnation_id}`;
    assert.equal(claimed.lease.owner, leaseOwner, 'claim owner comes from authenticated incarnation');
    assert.ok(claimed.lease.epoch >= 1, `claim carries a fencing epoch: ${claim.text}`);
    pass('dispatch claim binds owner to authenticated worker and returns a fencing epoch');

    // Cause-effect graph for authenticated credential-bearing transport:
    // C1 current Worker identity + C2 exact realization capability + C3 allowed holder
    //   -> E1 claim persists the binding and returns the immutable candidate.
    // C2 also includes the inherited-toolset format frozen on the root Run;
    // omitting it is T2 in the shared Rust eligibility tests, not an alternate
    // claim path owned by this transport test.
    // C1 + (!C2 || !C3) -> E2 skip/reject before credential materialization.
    // C4 claim owner/epoch current + C5 canonical operation/hash -> E3 commit once.
    // !C4 -> E4 unauthorized/stale; repeated C5 -> E5 duplicate receipt, no second fact.
    // C6 the exact Run is durably Ended -> E6 terminal observation precedes Done settlement.
    // !C6 -> E7 reject Done and retain the claim; the negative partition is owned by
    // the settlement adapter's Rust decision table rather than duplicated here.
    //
    // | Rule | Identity | Capability/holder | Claim | Operation | Result          |
    // | T1   | current  | admitted          | -     | -         | exact claim     |
    // | T2   | current  | unsupported       | -     | -         | no claim        |
    // | T3   | wrong    | admitted          | exact | valid     | unauthorized    |
    // | T4   | current  | admitted          | exact | valid     | commit once     |
    // | T5   | current  | admitted          | exact | replay    | duplicate receipt|
    // | T6   | current  | admitted          | exact | Ended     | settle Done       |
    // Re-enqueue the exact durable wire record with one complete, immutable model
    // candidate. Dispatch persists/transports it without interpreting the route or
    // carrying provider key material.
    const granted = structuredClone(claimed.request);
    granted.activation.run_id = `${claimed.request.activation.run_id}-grant`;
    // Causes: G1 the background root created a real Session and Thread; G2 the
    // first Run will commit and settle before this second Run is claimed.
    // Effect: E1 both claims use the same durable Session and a monotone
    // Thread version, so terminal observation never targets a fabricated
    // Session. Rule G1+G2=>E1; scope and Resources stay frozen on the copy.
    const frozenExecutionScope = structuredClone(granted.execution_scope);
    assert.ok(frozenExecutionScope, 'Session-owned seed carries its frozen execution scope');
    const pinnedCandidate = nativeProviderCandidateFixture({
      binding: granted.activation.snapshot.resolved_spec.model_binding,
      providerRef: 'fixture-provider@1',
      routeRef: 'fixture-route@1',
      accessKind: 'direct',
      scopeId: frozenExecutionScope,
      credential: {
        credential: { id: 'grant-ts-17', revision: 3 },
        material_source: 'control_plane_reference',
        target: providerCredentialTargetFixture('fixture-provider'),
        usage: { type: 'provider_adapter' },
        policy: {
          allowed_plaintext_holders: [
            { boundary: 'worker', trust_domain: 'awaken.worker' },
          ],
          model_exposure: 'forbidden',
        },
      },
      adapterKind: 'fixture',
      apiDialect: 'fixture',
      baseUrl: 'https://fixture.invalid/v1',
      upstreamModel: granted.activation.snapshot.resolved_spec.model_binding.model_ref,
    });

    // Typed Provider-ingress test design. Causes: C0 every required Provider
    // coordinate is explicit; C6 one required endpoint coordinate is empty.
    // Effects: E0 C0 reaches the queue unchanged; E6 C6 is rejected with 422
    // and creates no dispatch row. Constraint/invariant: the fixture supplies
    // no defaults or validation; ResolvedModelCandidate deserialization is the
    // only validity authority. Decision rules: W1=C0=>E0; W2=C6=>E6.
    const malformedRoute = structuredClone(granted);
    malformedRoute.activation.run_id = `${granted.activation.run_id}-malformed-route`;
    malformedRoute.activation.thread_id = `${granted.activation.thread_id}-malformed-route`;
    malformedRoute.session_thread_id = malformedRoute.activation.thread_id;
    malformedRoute.activation.snapshot.resolved_spec.model_binding =
      structuredClone(pinnedCandidate);
    malformedRoute.activation.snapshot.resolved_spec.model_binding
      .provisioning.endpoint.upstream_model = '';
    malformedRoute.activation.snapshot.resolved_spec.model_candidates = [];
    const rejectedRoute = await postJson('/v1/worker/dispatch/enqueue', {
      request: malformedRoute,
    });
    assert.equal(rejectedRoute.status, 422, `W2 typed rejection: ${rejectedRoute.text}`);
    assert.match(
      rejectedRoute.text,
      /provider provisioning requires complete canonical route coordinates/u,
      'W2 reports the closed Provider-coordinate invariant',
    );
    const malformedQueue = await fetch(
      `${BASE}/v1/durable/threads/${malformedRoute.activation.thread_id}/dispatches`,
    );
    const malformedQueueText = await malformedQueue.text();
    assert.equal(malformedQueue.status, 200, `W2 queue observation: ${malformedQueueText}`);
    assert.deepEqual(
      JSON.parse(malformedQueueText).dispatches ?? [],
      [],
      'W2 malformed Provider bytes never mutate the durable queue',
    );
    pass('typed dispatch ingress rejects an incomplete Provider route before queue mutation');

    granted.activation.snapshot.resolved_spec.model_binding = pinnedCandidate;
    granted.activation.snapshot.resolved_spec.model_candidates = [];
    granted.inference_plaintext_holder = {
      boundary: 'worker', trust_domain: 'awaken.worker',
    };
    // Replace the seed's Host model demand with this explicit Provider
    // realization; retain every independent frozen codec and Resource demand.
    granted.placement.required_capabilities = replaceHostModelCapabilitiesFixture(
      granted.placement.required_capabilities, ['credential-source/v1', 'native-runtime'],
    );
    const enqueuedGrant = await postJson('/v1/worker/dispatch/enqueue', { request: granted });
    assert.equal(enqueuedGrant.status, 200, `grant-bearing dispatch enqueued: ${enqueuedGrant.text}`);

    // Complete the first ownership before claiming the next run. Done is not a
    // Worker assertion: the guarded Coordinator first reads the exact committed
    // terminal truth, performs terminal observation, and only then settles.
    const initialCommit = claimedCommitRequest(claimed, 'first claimed terminal commit');
    const initialCommitted = await postJson('/v1/worker/commit-claimed', initialCommit);
    assert.equal(
      initialCommitted.status,
      200,
      `first claimed Run commits before settlement: ${initialCommitted.text}`,
    );
    assert.ok(
      typeof initialCommitted.json?.commit_sequence === 'number',
      'first terminal commit returns the durable receipt',
    );
    const settle = await postJson('/v1/worker/dispatch/settle', {
      run_id: claimed.lease.run_id,
      epoch: claimed.lease.epoch,
      outcome: 'Done',
      consumed: [],
    });
    assert.equal(settle.status, 200, `dispatch settle endpoint live: ${settle.text}`);
    assert.equal(settle.json?.settled, true, `current epoch settles: ${settle.text}`);

    const grantClaim = await postJson('/v1/worker/dispatch/claim', {});
    assert.equal(grantClaim.status, 200, `grant dispatch claimed: ${grantClaim.text}`);
    const grant = grantClaim.json?.claimed;
    assert.ok(grant, `credential-compatible Worker claims the exact dispatch: ${grantClaim.text}`);
    assert.deepEqual(
      grant?.request?.activation?.snapshot?.resolved_spec?.model_binding,
      pinnedCandidate,
      'the complete published candidate survives enqueue → durable store → authenticated claim unchanged',
    );
    assert.deepEqual(
      grant?.request?.execution_scope,
      frozenExecutionScope,
      'verified execution scope survives the durable worker boundary as an opaque coordinate',
    );
    assert.ok(!JSON.stringify(grant).includes('provider-key'), 'claim contains no provider credential');
    pass('secret-free published model candidate survives durable dispatch without a provider key');

    // Remote artifact-publication FMECA / cause-effect decision table:
    // C1 the registered incarnation is authenticated; C2 the claim owner/epoch
    // is live; C3 Workspace and execution Thread equal the frozen dispatch;
    // C4 the body
    // matches the canonical content id. E1 persists one downloadable scoped File;
    // E2 an identical at-least-once delivery returns the same File; E3 a final
    // claim rejects every late publication before the Resource application.
    //
    // | Rule | C1 | C2 | C3 | C4 | Effect |
    // | A1 | yes | live | exact | exact | E1 |
    // | A2 | yes | same live claim | exact | same | E2 |
    // | A3 | yes | settled | exact | exact | E3 (409) |
    //
    // Auth/incarnation, cross-scope, path, digest, and Resource-outage negative
    // partitions are owned by the same adapter's Rust A1-A12 table; duplicating
    // them here would add no process-boundary interaction. This scenario owns
    // the live/final claim transition over the real server binary.
    const artifact = await postArtifact(grant, 'reports/worker-result.bin');
    assert.equal(artifact.status, 200, `live claim publishes an artifact: ${artifact.text}`);
    assert.equal(artifact.json?.record?.scope_id, grant.request.activation.thread_id);
    assert.equal(artifact.json?.record?.logical_path, 'reports/worker-result.bin');
    assert.equal(artifact.json?.record?.downloadable, true);
    assert.equal(artifact.json?.effect_id, 'bd6621118ab6791fcaad701974515e5b69b5df0e15af8fb7b143ed71acd6ebfe');
    const artifactReplay = await postArtifact(grant, 'reports/worker-result.bin');
    assert.equal(artifactReplay.status, 200, `artifact replay is accepted: ${artifactReplay.text}`);
    assert.equal(
      artifactReplay.json?.record?.id,
      artifact.json?.record?.id,
      'same claim/path/bytes has one File effect',
    );
    pass('live remote claim publishes one idempotent claim-fenced File');

    // A different authenticated worker cannot commit the claim. The owner-bound
    // request is rejected before thread facts are applied.
    const claimedCommit = claimedCommitRequest(
      grant,
      'claimed commit from authenticated worker',
      1,
    );
    const wrongOwner = await postJson(
      '/v1/worker/commit-claimed',
      { ...claimedCommit, identity: workerIdentity },
      'worker-thief',
    );
    assert.equal(wrongOwner.status, 401, `wrong claim owner rejected: ${wrongOwner.text}`);
    const committedClaim = await postJson('/v1/worker/commit-claimed', claimedCommit);
    assert.equal(committedClaim.status, 200, `current owner/epoch commits: ${committedClaim.text}`);
    assert.ok(typeof committedClaim.json?.commit_sequence === 'number');
    const replay = await postJson('/v1/worker/commit-claimed', claimedCommit);
    assert.equal(replay.status, 200, `claimed commit redelivery accepted: ${replay.text}`);
    assert.equal(replay.json?.duplicate, true, 'the stable operation id returns a duplicate receipt');
    const committed = await threadMessages(grant.request.activation.thread_id);
    const mine = committed.filter((m) => (m.text ?? '').includes('claimed commit'));
    assert.equal(mine.length, 1, `claimed commit is idempotent: ${JSON.stringify(committed)}`);
    pass('commit-claimed enforces authenticated owner + epoch before applying facts');

    const grantSettle = await postJson('/v1/worker/dispatch/settle', {
      run_id: grant.lease.run_id,
      epoch: grant.lease.epoch,
      outcome: 'Done',
      consumed: [],
    });
    assert.equal(grantSettle.json?.settled, true, `grant dispatch settled: ${grantSettle.text}`);
    const lateArtifact = await postArtifact(grant, 'reports/late-result.bin');
    assert.equal(lateArtifact.status, 409, `settled claim rejects a late artifact: ${lateArtifact.text}`);
    const stale = await postJson('/v1/worker/dispatch/settle', {
      run_id: grant.lease.run_id,
      epoch: grant.lease.epoch,
      outcome: 'Done',
      consumed: [],
    });
    assert.equal(stale.json?.settled, false, 'a final/stale epoch cannot settle twice');
    pass('dispatch transport fences stale settlement and late artifact publication after the final outcome');

    const memoryClient = new Anthropic({ apiKey: 'e2e-dummy', baseURL: BASE });
    const memoryStore = await memoryClient.beta.memoryStores.create({
      name: 'worker-memory-authority', betas: ['agent-memory-2026-07-22'],
    });
    const memorySession = await memoryClient.beta.sessions.create({
      agent: 'assistant', environment_id: 'env_default',
      resources: [{ type: 'memory_store', memory_store_id: memoryStore.id }],
      betas: ['managed-agents-2026-04-01'],
    });
    const memoryReceipt = await memoryClient.beta.sessions.events.send(memorySession.id, {
      events: [{ type: 'user.message', content: [{ type: 'text', text: 'memory probe' }] }],
      betas: ['managed-agents-2026-04-01'],
    });
    assert.equal(typeof memoryReceipt.data[0]?.id, 'string');
    const memoryClaim = await postJson('/v1/worker/dispatch/claim', {});
    assert.equal(memoryClaim.status, 200, memoryClaim.text);
    const memoryGrant = memoryClaim.json?.claimed;
    assert.ok(memoryGrant, 'accepted Memory User Event creates a Worker claim');
    assert.equal(memoryGrant.request.activation.thread_id, memorySession.id);
    const frozenResources = JSON.parse(memoryGrant.request.session_resources.resolved_resources_json);
    const memoryInput = frozenResources.inputs.find((input) =>
      input.source.kind === 'memory_store' && input.source.memory_store_id === memoryStore.id);
    assert.ok(memoryInput, 'claim carries the exact frozen Memory binding');
    // Causes: C1 authenticated current Worker; C2 exact frozen Memory binding;
    // C3 the Run lease is live or expired; C4 read or write. Effects: E1 live
    // snapshot succeeds; E2 expired authority returns typed AuthorityStale;
    // E3 no stale write reaches the Memory store. The Rust encoder owns the
    // wire format; this literal is a protocol input built from the actual
    // claim, never a second materialization implementation.
    // | Rule | C1 | C2 | C3 | C4 | Result |
    // | M1 | exact | exact | live | snapshot | E1 |
    // | M2 | exact | exact | expired | snapshot | E2 |
    // | M3 | exact | exact | expired | create | E2+E3 |
    const memoryReference = `awaken-memory-v1:${JSON.stringify({
      workspace_id: memoryGrant.request.session_resources.workspace_id,
      memory_store_id: memoryStore.id,
      config_version: memoryInput.source.config.version,
      access: memoryInput.access,
      claim: memoryGrant.lease,
    })}`;
    const memoryOperation = (operation) => postJson('/v1/worker/resources/memory/operation', {
      reference: memoryReference, operation,
    });
    const liveSnapshot = await memoryOperation({ kind: 'snapshot' });
    assert.equal(liveSnapshot.status, 200, `M1 live snapshot: ${liveSnapshot.text}`);
    assert.equal(liveSnapshot.json?.kind, 'snapshot', 'M1 reached the Memory source');
    const retired = sqliteRun(path.join(ENV.SESSION_DEPLOYMENT_STORAGE_DIR, 'dispatch.db'),
      "UPDATE runtime_dispatch SET lease_until = 0 WHERE run_id = ? AND status = 'running'",
      memoryGrant.lease.run_id);
    assert.equal(retired.changes, 1, 'M2/M3 retire exactly the retained dispatch lease');
    for (const [rule, operation] of [
      ['M2', { kind: 'snapshot' }],
      ['M3', { kind: 'create', path: 'stale.md', content: 'must not commit' }],
    ]) {
      const stale = await memoryOperation(operation);
      assert.equal(stale.status, 409, `${rule} stale authority: ${stale.text}`);
      assert.equal(stale.json?.kind, 'error', rule);
      assert.equal(stale.json?.error?.kind, 'authority_stale', rule);
    }
    const retainedMemories = [];
    for await (const memory of memoryClient.beta.memoryStores.memories.list(memoryStore.id, {
      betas: ['agent-memory-2026-07-22'],
    })) retainedMemories.push(memory);
    assert.ok(!retainedMemories.some((memory) => memory.path === 'stale.md'),
      'M3 expired claim writes no Memory');
    pass('Memory Worker HTTP returns typed AuthorityStale after exact lease expiry');
    const preparation = await postJson('/v1/worker/session/preparation/claim-next', {
      target: {
        owner: workerIdentity.worker_id,
        runtime_incarnation: incarnation,
        lease_expires_at_unix_ms: Date.now() + 5_000,
      },
    });
    assert.equal(preparation.status, 200, preparation.text);
    const assignment = preparation.json?.assignment;
    assert.equal(assignment?.session_id, memorySession.id, 'M4 same Session owns preparation');
    const projection = assignment.directive.projection;
    const pendingMemory = projection.resources.inputs.find((input) =>
      input.source.kind === 'memory_store' && input.source.memory_store_id === memoryStore.id);
    assert.ok(pendingMemory, 'M4 preparation retains exact Memory input');
    // Causes: C5 a live exact Session realization lease and frozen Resource
    // intent; C6 the durable root retains that epoch or advances it. Effects:
    // E4 exact current intent reads once; E5 old intent returns typed stale
    // authority before any Memory repository effect. The retained-row edit
    // models the crash/reassignment cut used by session_resource_activation.
    // | Rule | Intent | Root epoch | Effect |
    // | M4 | exact | same | E4 snapshot |
    // | M5 | original | advanced | E5 typed 409 |
    const intent = {
      session_id: memorySession.id,
      resource_revision: projection.resource_revision,
      target: { kind: 'input', target: pendingMemory },
      lease: assignment.directive.lease,
    };
    const preparationReference = `awaken-memory-v3:${JSON.stringify(intent)}`;
    const currentPreparation = await postJson('/v1/worker/resources/memory/operation', {
      reference: preparationReference, operation: { kind: 'snapshot' },
    });
    assert.equal(currentPreparation.status, 200, `M4 current preparation: ${currentPreparation.text}`);
    assert.equal(currentPreparation.json?.kind, 'snapshot', 'M4 reached the Memory source');
    const sessionDatabase = path.join(ENV.SESSION_DEPLOYMENT_STORAGE_DIR, 'sessions.db');
    const envelope = sessionResourceEnvelope(sessionDatabase, memorySession.id);
    const currentLease = envelope.aggregate.realization;
    assert.equal(currentLease?.epoch, intent.lease.epoch, 'M5 exact original lease retained');
    const advancedEpoch = typeof currentLease.epoch === 'bigint'
      ? currentLease.epoch + 1n : currentLease.epoch + 1;
    const advanced = {
      ...envelope,
      aggregate: { ...envelope.aggregate, realization: { ...currentLease, epoch: advancedEpoch } },
    };
    const changed = sqliteRun(sessionDatabase,
      'UPDATE managed_session SET aggregate_json = ? WHERE session_id = ?',
      stringifyDurableJson(advanced), memorySession.id);
    assert.equal(changed.changes, 1, 'M5 advances one retained Session lease');
    const stalePreparation = await postJson('/v1/worker/resources/memory/operation', {
      reference: preparationReference, operation: { kind: 'snapshot' },
    });
    assert.equal(stalePreparation.status, 409, `M5 stale preparation: ${stalePreparation.text}`);
    assert.equal(stalePreparation.json?.kind, 'error', 'M5 typed refusal');
    assert.equal(stalePreparation.json?.error?.kind, 'authority_stale', 'M5 exact code');
    pass('Memory preparation rejects a superseded Session lease with typed AuthorityStale');
  } finally {
    await stopServer(server);
  }

  console.log('\nE2E PASS: the cross-node db-less worker HTTP surface (commit ingest + dispatch transport) works over the real server.');
}

main().catch((err) => {
  console.error('E2E FAIL:', err);
  process.exitCode = 1;
});
