// Session ↔ environment association (Managed Agents contract), driven through the
// official Anthropic TS SDK. The environment is bound at session creation, echoed
// on the Session, defaulted to `env_default` when omitted, and immutable for the
// session's lifetime — a `POST /v1/sessions/{id}` carrying a different
// `environment_id` fails closed and leaves the environment pinned.
//
// Deterministic (management mode, no key). This suite locks the wire/record
// association + immutability. Network realization is covered by
// `acp_sandboxed_e2e.mjs` and the Rust `session_egress` decision table; package
// installation remains a separate provider-capability surface.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import Anthropic from '@anthropic-ai/sdk';
import {
  availablePort,
  cleanupFixtureTree,
  deploymentEnv,
  pass,
  spawnServer,
  stopServer,
  waitForPort,
  withScenarioServer,
} from './harness.mjs';

const BETAS = ['managed-agents-2026-04-01'];

let omittedSeq = 0;
async function createProfiledSessionWithOmittedEnvironment(baseUrl, client, agent = 'assistant') {
  omittedSeq += 1;
  const sessionId = `ses_omitted_default_${Date.now()}_${omittedSeq}`;
  const res = await fetch(`${baseUrl}/v1/awaken/sessions`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      session_id: sessionId,
      mode: 'interactive',
      agent_id: agent,
    }),
  });
  const body = await res.json();
  assert.ok(
    res.status === 200 || res.status === 202,
    `profiled session create with omitted environment_id failed (${res.status}): ${JSON.stringify(body)}`,
  );
  return client.beta.sessions.retrieve(body.id ?? sessionId, { betas: BETAS });
}

async function verifyRestartPersistenceAndStartupConfig() {
  const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-default-env-restart-'));
  try {
    let teamEnvId;

    // Boot 1: edit env_default, create teamEnv, switch default to teamEnv, then stop.
    {
      const port = await availablePort();
      const env = { ...deploymentEnv(dataDir, { identityMode: 'no-login', fields: { acp_clis: [] } }), AWAKEN_SCENARIO_MODE: 'mcp' };
      const { server, baseUrl } = spawnServer('management', port, env);
      try {
        await waitForPort(port, 30_000, server);
        const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: baseUrl });
        const edited = await client.beta.environments.update('env_default', {
          name: 'Custom Seed Name',
          betas: BETAS,
        });
        assert.equal(edited.name, 'Custom Seed Name');

        const teamEnv = await client.beta.environments.create({
          name: 'team-cloud-default',
          betas: BETAS,
        });
        assert.equal(teamEnv.config.type, 'cloud');
        teamEnvId = teamEnv.id;

        const putRes = await fetch(`${baseUrl}/v1/awaken/environments/default`, {
          method: 'PUT',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ environment_id: teamEnvId }),
        });
        assert.equal(putRes.status, 200);
        assert.equal((await putRes.json()).environment_id, teamEnvId);
      } finally {
        await stopServer(server);
      }
    }

    // Boot 2: restart WITHOUT default_environment_id in config.toml.
    // Must preserve both user edits on env_default and the switched default pointer,
    // and omitted-environment Sessions must resolve to teamEnvId.
    {
      const port = await availablePort();
      const env = { ...deploymentEnv(dataDir, { identityMode: 'no-login', fields: { acp_clis: [] } }), AWAKEN_SCENARIO_MODE: 'mcp' };
      const { server, baseUrl } = spawnServer('management', port, env);
      try {
        await waitForPort(port, 30_000, server);
        const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: baseUrl });
        const defRes = await fetch(`${baseUrl}/v1/awaken/environments/default`);
        assert.equal(defRes.status, 200);
        assert.equal((await defRes.json()).environment_id, teamEnvId, 'restart preserves switched default');

        const retrievedDefault = await client.beta.environments.retrieve('env_default', { betas: BETAS });
        assert.equal(retrievedDefault.name, 'Custom Seed Name', 'restart preserves user edits on env_default');

        const omittedSession = await createProfiledSessionWithOmittedEnvironment(baseUrl, client);
        assert.equal(omittedSession.environment_id, teamEnvId, 'restarted server resolves omitted environment to persisted default');
        pass('restart preserves switched default, env_default edits, and omitted-environment Session binding');
      } finally {
        await stopServer(server);
      }
    }

    // Boot 3: restart WITH default_environment_id = "env_default" in config.toml.
    // Startup config redirects default back to env_default and unlocks archiving teamEnvId.
    {
      const port = await availablePort();
      const env = {
        ...deploymentEnv(dataDir, {
          identityMode: 'no-login',
          fields: { acp_clis: [], default_environment_id: 'env_default' },
        }),
        AWAKEN_SCENARIO_MODE: 'mcp',
      };
      const { server, baseUrl } = spawnServer('management', port, env);
      try {
        await waitForPort(port, 30_000, server);
        const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: baseUrl });
        const defRes = await fetch(`${baseUrl}/v1/awaken/environments/default`);
        assert.equal(defRes.status, 200);
        assert.equal((await defRes.json()).environment_id, 'env_default', 'config.toml overrides active default');

        const archived = await client.beta.environments.archive(teamEnvId, { betas: BETAS });
        assert.ok(archived.archived_at, 'former default can now be archived');
        pass('startup config default_environment_id redirects active default and unlocks prior default');
      } finally {
        await stopServer(server);
      }
    }

    // Boot 4: restart WITH a nonexistent default_environment_id in config.toml -> fail-closed startup.
    {
      const port = await availablePort();
      const env = {
        ...deploymentEnv(dataDir, {
          identityMode: 'no-login',
          fields: { acp_clis: [], default_environment_id: 'env_nonexistent_startup_cfg' },
        }),
        AWAKEN_SCENARIO_MODE: 'mcp',
      };
      const { server } = spawnServer('management', port, env);
      const exitCode = await new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
          server.kill('SIGKILL');
          reject(new Error('server with nonexistent default_environment_id did not fail closed in time'));
        }, 15_000);
        server.once('exit', (code, signal) => {
          clearTimeout(timer);
          resolve(code ?? (signal ? 1 : 0));
        });
      });
      assert.notEqual(exitCode, 0, 'invalid config.toml default_environment_id must fail closed on startup');
      pass('invalid startup default_environment_id fails closed');
    }
  } finally {
    cleanupFixtureTree(dataDir);
  }
}

async function main() {
  await withScenarioServer('management', 'mcp', Number(process.env.E2E_PORT), async (base) => {
    const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: base });

    // A real environment to reference.
    const env = await client.beta.environments.create({
      name: 'assoc-env',
      config: { type: 'self_hosted' },
      betas: BETAS,
    });
    assert.ok(env.id.startsWith('env_'), `environment created: ${env.id}`);

    // ── bound at creation: an explicit environment is echoed on the session ────
    const session = await client.beta.sessions.create({
      agent: 'assistant',
      environment_id: env.id,
      betas: BETAS,
    });
    assert.equal(session.environment_id, env.id, 'session pins the requested environment');
    pass(`session bound to environment at creation: ${env.id}`);

    // ── Managed wire requires environment_id; profiled session omits it to use default ──
    const missingWireEnv = await fetch(`${base}/v1/sessions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'anthropic-beta': BETAS[0] },
      body: JSON.stringify({ agent: 'assistant' }),
    });
    assert.equal(missingWireEnv.status, 400, 'Managed POST /v1/sessions requires environment_id');
    const bare = await createProfiledSessionWithOmittedEnvironment(base, client);
    assert.equal(bare.environment_id, 'env_default', 'omitted environment defaults to env_default');
    pass('Managed wire requires environment_id and omitted profiled environment defaults to env_default');

    // ── switching default dynamically affects subsequent omitted Sessions ────
    const teamCloud = await client.beta.environments.create({
      name: 'switched-cloud-default',
      betas: BETAS,
    });
    assert.equal(teamCloud.config.type, 'cloud');
    const switchResp = await fetch(`${base}/v1/awaken/environments/default`, {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ environment_id: teamCloud.id }),
    });
    assert.equal(switchResp.status, 200);
    const switchedSession = await createProfiledSessionWithOmittedEnvironment(base, client);
    assert.equal(
      switchedSession.environment_id,
      teamCloud.id,
      'omitted environment resolves to the newly configured default',
    );
    await assert.rejects(
      client.beta.environments.delete(teamCloud.id, { betas: BETAS }),
      (error) => error?.status === 409,
      'DELETE on active default returns 409 Conflict',
    );
    pass('omitted environment dynamically resolves to switched default and blocks DELETE');

    // ── immutable for the session's lifetime ──────────────────────────────────
    // Cause graph / decision table: supported update fields only -> apply; an
    // immutable environment_id is present -> reject the entire update; rejection
    // -> neither title nor environment changes. Raw POST lets this unsupported
    // field reach the boundary because the SDK correctly omits it from its type.
    const res = await fetch(`${base}/v1/sessions/${session.id}`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'anthropic-beta': BETAS[0] },
      body: JSON.stringify({ title: 'renamed', environment_id: env.id + '_other' }),
    });
    const rejected = await res.json();
    assert.equal(res.status, 400, JSON.stringify(rejected));
    assert.match(rejected.error.message, /environment_id|unknown field/u);
    pass('environment mutation is rejected atomically');

    // A fresh retrieve still reports the create-time environment.
    const got = await client.beta.sessions.retrieve(session.id, { betas: BETAS });
    assert.equal(got.environment_id, env.id, 'retrieve reports the create-time environment');
    assert.equal(got.title, null, 'a rejected mixed update cannot partially change the title');
    pass('retrieve confirms the pinned environment survived the update');
  });

  await verifyRestartPersistenceAndStartupConfig();

  console.log('E2E PASS: session ↔ environment association (bound at creation, defaulted, immutable, restart-persisted).');
  process.exitCode = 0;
}

main().catch((err) => {
  console.error('E2E FAIL:', err);
  process.exitCode = 1;
});
