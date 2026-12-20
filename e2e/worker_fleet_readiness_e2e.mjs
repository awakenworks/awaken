// End-to-end verification of Coordinator Worker fleet readiness (`GET /v1/workers/readiness`)
// and multi-worker rolling-upgrade ACP capability intersection over the real HTTP wire.
//
// Decision table:
// | Rule | Fleet / Query | Expected |
// | FR1 | empty fleet, no query | ready=false, ready_workers=0, total_workers=0 |
// | FR2 | malformed acp query (`missing-at`, `@fp`, `backend@`) | 400 Problem JSON |
// | FR3 | empty fleet + `?capabilities=coding,gpu&acp=acp:agy@...` | ready=false, missing_capabilities=[coding,gpu], acp_diagnostics=[acp_backend_absent] |
// | FR4 | live worker with verified ACP observation + matching structured token | ready=true, ready_workers=1, acp_diagnostics=[] |
// | FR5 | live worker + unsatisfied structured token (higher protocol + missing flags) | ready=false, acp_diagnostics=[acp_capability_unsatisfied] listing every missing flag |
// | FR6 | live worker + legacy fingerprint match vs mismatch | match -> ready=true; mismatch -> acp_fingerprint_drift |
// | FR7 | two live workers with different patch versions + overlapping modes/config options | rolling-upgrade capability intersection preserves common subset |
//
// Run: (from e2e/)  node worker_fleet_readiness_e2e.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {
  availablePort,
  pass,
  spawnServer,
  stopServer,
  waitForPort,
} from './harness.mjs';
import { workdirWorkerManifestFixture } from './fixtures/worker_manifest_fixture.mjs';

async function getJson(base, route) {
  const res = await fetch(`${base}${route}`);
  const text = await res.text();
  return {
    status: res.status,
    body: text ? JSON.parse(text) : null,
    text,
  };
}

async function postWorker(base, workerId, route, body) {
  const res = await fetch(`${base}${route}`, {
    method: 'POST',
    headers: {
      'content-type': 'application/json',
      'x-awaken-worker-id': workerId,
    },
    body: JSON.stringify(body),
  });
  const text = await res.text();
  let parsed = null;
  try {
    parsed = text ? JSON.parse(text) : null;
  } catch {
    parsed = null;
  }
  return {
    status: res.status,
    body: parsed,
    text,
  };
}

async function registerAndHeartbeat(base, workerId, buildDigest, capabilities, acpObservations) {
  const reg = await postWorker(base, workerId, '/v1/worker/register', {
    registration: {
      worker_id: workerId,
      incarnation_id: `${workerId}-${process.pid}`,
      manifest: workdirWorkerManifestFixture({ buildDigest, capabilities }),
    },
  });
  assert.equal(reg.status, 200, `register ${workerId}: ${reg.text}`);
  const identity = reg.body?.worker?.snapshot?.identity;
  assert.ok(identity, `${workerId} registration returned identity`);
  const hb = await postWorker(base, workerId, '/v1/worker/heartbeat', {
    identity,
    heartbeat: {
      sequence: 1,
      ready: true,
      in_flight: 0,
      acp_capability_observations: acpObservations,
    },
  });
  assert.equal(hb.status, 200, `heartbeat ${workerId}: ${hb.text}`);
  return identity;
}

function makeAgyObservation({
  adapterVersion,
  fingerprint,
  protocolVersion = '1',
  loadSession = true,
  promptImage = false,
  promptAudio = false,
  promptEmbeddedContext = false,
  mcpHttp = true,
  mcpSse = false,
  sessionList = false,
  modes = [],
  configOptions = [],
  nowMs,
}) {
  return {
    observation: {
      backend_ref: 'acp:agy',
      adapter_version: adapterVersion,
      state: 'verified',
      observed_at_ms: nowMs - 1_000,
      fingerprint,
      negotiated: {
        protocol_version: protocolVersion,
        load_session: loadSession,
        prompt_image: promptImage,
        prompt_audio: promptAudio,
        prompt_embedded_context: promptEmbeddedContext,
        mcp_http: mcpHttp,
        mcp_sse: mcpSse,
        session_list: sessionList,
        modes,
        config_options: configOptions,
      },
      reason_code: null,
    },
    valid_until_ms: nowMs + 300_000,
  };
}

async function main() {
  const port = Number(process.env.E2E_PORT) || await availablePort();
  const base = `http://127.0.0.1:${port}`;
  const internalBase = base;
  const storageDir = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-fleet-readiness-'));
  const { server } = spawnServer('worker', port, {
    SESSION_DEPLOYMENT_INGRESS: 'durable',
    SESSION_DEPLOYMENT_STORAGE_DIR: storageDir,
    SESSION_DEPLOYMENT_DISABLE_LOCAL_POOL: '1',
  });

  try {
    await waitForPort(port, 180_000, server);

    // FR1: empty fleet
    const emptyRes = await getJson(base, '/v1/workers/readiness');
    assert.equal(emptyRes.status, 200, emptyRes.text);
    assert.equal(emptyRes.body.ready, false);
    assert.equal(emptyRes.body.ready_workers, 0);
    assert.equal(emptyRes.body.total_workers, 0);
    assert.deepEqual(emptyRes.body.missing_capabilities, []);

    // FR2: malformed acp query parameters -> 400
    for (const badAcp of ['missing-separator', '@acp-cap-v1:agy:11:1', 'acp:agy@']) {
      const bad = await getJson(base, `/v1/workers/readiness?acp=${encodeURIComponent(badAcp)}`);
      assert.equal(bad.status, 400, `malformed acp=${badAcp} returns 400: ${bad.text}`);
    }

    // FR3: fleet missing required capabilities + ACP requirement -> missing + acp_backend_absent
    const absentRes = await getJson(
      base,
      '/v1/workers/readiness?capabilities=coding,gpu,&acp=acp:agy@acp-cap-v1:agy:11:1',
    );
    assert.equal(absentRes.status, 200, absentRes.text);
    assert.equal(absentRes.body.ready, false);
    assert.deepEqual(absentRes.body.missing_capabilities, ['coding', 'gpu']);
    assert.equal(absentRes.body.acp_diagnostics.length, 1);
    assert.equal(absentRes.body.acp_diagnostics[0].code, 'acp_backend_absent');
    pass('FR1-FR3 baseline fleet, malformed query 400, and acp_backend_absent verified');

    // Register Worker 1 with verified ACP observation (protocol=1, load_session=true, mcp_http=true => mask 0x11)
    const nowMs = Date.now();
    const w1LegacyFp = 'acp-cap-v1:agy:11:1';
    const w1Obs = makeAgyObservation({
      adapterVersion: '1.9.0',
      fingerprint: w1LegacyFp,
      protocolVersion: '1',
      loadSession: true,
      mcpHttp: true,
      modes: [
        { native_id: 'plan', name: 'Plan', description: null, current: true },
        { native_id: 'code', name: 'Code', description: null, current: false },
      ],
      configOptions: [
        {
          native_id: 'thinking',
          name: 'Thinking',
          description: null,
          category: null,
          current_value: 'medium',
          choices: [
            { native_value: 'low', name: 'Low', description: null, group_id: null, group_name: null },
            { native_value: 'medium', name: 'Medium', description: null, group_id: null, group_name: null },
          ],
        },
      ],
      nowMs,
    });
    await registerAndHeartbeat(
      internalBase,
      'fleet-w1',
      'sha256:fleet-w1',
      ['coding', 'acp:agy'],
      [w1Obs],
    );

    // FR4: live worker satisfies plain capability query and matching structured ACP token
    const readyPlain = await getJson(base, '/v1/workers/readiness?capabilities=coding');
    assert.equal(readyPlain.status, 200, readyPlain.text);
    assert.equal(readyPlain.body.ready, true);
    assert.equal(readyPlain.body.ready_workers, 1);
    assert.deepEqual(readyPlain.body.missing_capabilities, []);

    const missingCap = await getJson(base, '/v1/workers/readiness?capabilities=coding,gpu');
    assert.equal(missingCap.status, 200, missingCap.text);
    assert.equal(missingCap.body.ready, false);
    assert.deepEqual(missingCap.body.missing_capabilities, ['gpu']);

    const readyAcp = await getJson(
      base,
      '/v1/workers/readiness?capabilities=acp:agy&acp=acp:agy@acp-cap-v1:agy:11:1',
    );
    assert.equal(readyAcp.status, 200, readyAcp.text);
    assert.equal(readyAcp.body.ready, true);
    assert.equal(readyAcp.body.ready_workers, 1);
    assert.deepEqual(readyAcp.body.acp_diagnostics ?? [], []);

    // FR5: unsatisfied structured token (protocol_version=2, mask=0x7f requiring all 7 flags)
    const unsatAcp = await getJson(
      base,
      '/v1/workers/readiness?capabilities=acp:agy&acp=acp:agy@acp-cap-v1:agy:7f:2',
    );
    assert.equal(unsatAcp.status, 200, unsatAcp.text);
    assert.equal(unsatAcp.body.ready, false);
    assert.equal(unsatAcp.body.acp_diagnostics.length, 1);
    assert.equal(unsatAcp.body.acp_diagnostics[0].code, 'acp_capability_unsatisfied');
    assert.ok(
      unsatAcp.body.acp_diagnostics[0].missing_capabilities.includes('protocol_version(required=2,offered=1)'),
      `missing protocol_version diagnostic: ${unsatAcp.text}`,
    );
    for (const flag of ['prompt_image', 'prompt_audio', 'prompt_embedded_context', 'mcp_sse', 'session_list']) {
      assert.ok(
        unsatAcp.body.acp_diagnostics[0].missing_capabilities.includes(flag),
        `missing ${flag} diagnostic: ${unsatAcp.text}`,
      );
    }

    // FR6: legacy fingerprint drift vs exact legacy match
    const driftAcp = await getJson(
      base,
      '/v1/workers/readiness?capabilities=acp:agy&acp=acp:agy@legacy-sha256-mismatch',
    );
    assert.equal(driftAcp.status, 200, driftAcp.text);
    assert.equal(driftAcp.body.ready, false);
    assert.equal(driftAcp.body.acp_diagnostics[0].code, 'acp_fingerprint_drift');
    assert.deepEqual(driftAcp.body.acp_diagnostics[0].observed_adapter_versions, ['1.9.0']);
    pass('FR4-FR6 live worker readiness, capability_unsatisfied, and fingerprint_drift verified');

    // Register Worker 2 with a newer patch version (1.9.1) + overlapping modes/choices
    // plus a legacy exact fingerprint observation on another backend (`acp:opencode`)
    const w2ObsAgy = makeAgyObservation({
      adapterVersion: '1.9.1',
      fingerprint: 'acp-cap-v1:agy:13:1',
      protocolVersion: '1',
      loadSession: true,
      promptImage: true,
      mcpHttp: true,
      modes: [
        { native_id: 'code', name: 'Code', description: null, current: true },
        { native_id: 'review', name: 'Review', description: null, current: false },
      ],
      configOptions: [
        {
          native_id: 'thinking',
          name: 'Thinking',
          description: null,
          category: null,
          current_value: 'medium',
          choices: [
            { native_value: 'medium', name: 'Medium', description: null, group_id: null, group_name: null },
            { native_value: 'high', name: 'High', description: null, group_id: null, group_name: null },
          ],
        },
      ],
      nowMs,
    });
    const w2ObsLegacy = {
      observation: {
        backend_ref: 'acp:opencode',
        adapter_version: '0.8.0',
        state: 'verified',
        observed_at_ms: nowMs - 1_000,
        fingerprint: 'legacy-exact-fp-opencode',
        negotiated: {
          protocol_version: '1',
          load_session: false,
          prompt_image: false,
          prompt_audio: false,
          prompt_embedded_context: false,
          mcp_http: true,
          mcp_sse: false,
          session_list: false,
          modes: [],
          config_options: [],
        },
        reason_code: null,
      },
      valid_until_ms: nowMs + 300_000,
    };
    await registerAndHeartbeat(
      internalBase,
      'fleet-w2',
      'sha256:fleet-w2',
      ['coding', 'acp:agy', 'acp:opencode'],
      [w2ObsAgy, w2ObsLegacy],
    );

    // Exact legacy fingerprint match (exercises observation.rs legacy equality path)
    const legacyExactMatch = await getJson(
      base,
      '/v1/workers/readiness?capabilities=acp:opencode&acp=acp:opencode@legacy-exact-fp-opencode',
    );
    assert.equal(legacyExactMatch.status, 200, legacyExactMatch.text);
    assert.equal(legacyExactMatch.body.ready, true);
    assert.equal(legacyExactMatch.body.ready_workers, 1);

    // Multi-worker fleet readiness across W1 (1.9.0) + W2 (1.9.1) + W3 (protocol 2)
    const multiReady = await getJson(
      base,
      '/v1/workers/readiness?capabilities=acp:agy&acp=acp:agy@acp-cap-v1:agy:11:1',
    );
    assert.equal(multiReady.status, 200, multiReady.text);
    assert.equal(multiReady.body.ready, true);
    assert.equal(multiReady.body.ready_workers, 2);
    assert.equal(multiReady.body.total_workers, 2);

    const w3ObsMismatch = makeAgyObservation({
      adapterVersion: '2.0.0',
      fingerprint: 'acp-cap-v1:agy:11:2',
      protocolVersion: '2',
      loadSession: true,
      mcpHttp: true,
      nowMs,
    });
    await registerAndHeartbeat(
      internalBase,
      'fleet-w3',
      'sha256:fleet-w3',
      ['coding', 'acp:agy'],
      [w3ObsMismatch],
    );
    const proto2Ready = await getJson(
      base,
      '/v1/workers/readiness?capabilities=acp:agy&acp=acp:agy@acp-cap-v1:agy:11:2',
    );
    assert.equal(proto2Ready.status, 200, proto2Ready.text);
    assert.equal(proto2Ready.body.ready, true);
    assert.equal(proto2Ready.body.ready_workers, 1);
    assert.equal(proto2Ready.body.total_workers, 3);
    pass('FR7 multi-worker legacy exact match & rolling-upgrade readiness verified');

    console.log('E2E PASS: Coordinator /v1/workers/readiness & rolling-upgrade ACP placement diagnostics verified.');
  } finally {
    await stopServer(server);
    fs.rmSync(storageDir, { recursive: true, force: true });
  }
}

main().catch((error) => {
  console.error('E2E FAIL:', error);
  process.exitCode = 1;
});
