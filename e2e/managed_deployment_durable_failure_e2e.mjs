// Production-composition API witness for the scheduled-failure transaction.
// The scenario schedule suite owns cron, timezone and SDK CRUD semantics; this
// case owns the durable Run + pause transaction boundary.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import Anthropic from '@anthropic-ai/sdk';
import {
  cleanupFixtureTree, provisionProviderTestModel, spawnProduction,
  stopServer, waitForPort, waitForValue,
} from './harness.mjs';
import { startFakeAnthropic } from './fixtures/fake_anthropic_fixture.mjs';
import { docker, startPostgres, stopPostgres } from './fixtures/postgres_container.mjs';
import { sqliteRows } from './sqlite.mjs';
import { withoutAmbientProviderKeys } from './process_environment.mjs';

const PORT = Number(process.env.E2E_PORT ?? 39971);
const BETAS = ['managed-agents-2026-04-01'];
const KEY = 'scheduled-failure-fixture-key'; // awaken-allow(secret): deterministic fake provider

async function collect(page) {
  const items = [];
  for await (const item of page) items.push(item);
  return items;
}

async function main() {
  const sqlite = process.argv.includes('--sqlite');
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'awds-'));
  const dataDir = path.join(root, 'data');
  const baseUrl = `http://127.0.0.1:${PORT}`;
  const workspaceId = `scheduled-${sqlite ? 'sqlite' : 'pg'}-${process.pid}`;
  let pg, upstream, server;
  try {
    if (!sqlite) pg = await startPostgres({ namePrefix: 'awaken-scheduled-pg' });
    upstream = await startFakeAnthropic(KEY, { models: ['schedule-fixture'] });
    const inherited = withoutAmbientProviderKeys(process.env);
    if (sqlite) delete inherited.SESSION_DEPLOYMENT_DATABASE_URL;
    server = spawnProduction(dataDir, PORT, {
      workspace: workspaceId,
      fields: { expected_platform_workspace_id: workspaceId, sandbox_tier: 'local' },
      databases: pg ? { sessions_db: pg.url } : {},
    }, inherited);
    await waitForPort(PORT, 60_000, server);
    const context = await fetch(`${baseUrl}/v1/config/workspace-context`);
    assert.equal(context.status, 200);
    const workspace = context.headers.get('anthropic-workspace-id');
    assert.equal(workspace, workspaceId);
    const published = await provisionProviderTestModel(baseUrl, workspace, {
      id: 'scheduled-failure', provider_id: 'anthropic', dialect: 'anthropic_messages',
      base_url: `${upstream.url}/v1/`, secret: KEY, model_id: 'schedule-fixture',
    });
    const client = new Anthropic({ apiKey: 'e2e-local', baseURL: baseUrl, maxRetries: 0 }); // awaken-allow(secret): local fixture token
    const agent = await client.beta.agents.create({
      name: 'scheduled-failure-agent', model: published.model, betas: BETAS,
    });
    const environment = await client.beta.environments.create({
      name: 'scheduled-failure-environment', config: { type: 'cloud' }, betas: BETAS,
    });
    const deployment = await client.beta.deployments.create({
      agent: agent.id,
      environment_id: environment.id,
      name: 'scheduled-failure-deployment',
      initial_events: [{ type: 'user.message', content: [{ type: 'text', text: 'go' }] }],
      schedule: { type: 'cron', expression: '* * * * *', timezone: 'UTC' },
      betas: BETAS,
    });
    await client.beta.environments.archive(environment.id, { betas: BETAS });

    // Causes: C1 one due scheduled occurrence; C2 its Environment has been
    // withdrawn; C3 a durable SQLite or PostgreSQL Deployment repository owns the command.
    // Effects: E1 one failed Run with no Session; E2 one paused Deployment;
    // E3 exactly one of each durable row in the same repository. Lifecycle
    // outbox delivery may consume its rows before an API reader observes them;
    // the repository conformance suite owns insertion/rollback proof. Manual
    // runs and transient failures are owned by management_deployments_e2e.
    // | Rule | Due | Environment | Repository | Effects |
    // | D1 | yes | withdrawn | SQLite | E1+E2+E3 |
    // | D2 | yes | withdrawn | PostgreSQL | E1+E2+E3 |
    const failure = await waitForValue(
      async () => (await collect(client.beta.deploymentRuns.list({
        deployment_id: deployment.id, trigger_type: 'schedule', betas: BETAS,
      }))).find((run) => run.error?.type === 'environment_not_found_error'),
      Boolean,
      'D1 exact scheduled failure committed',
      { timeoutMs: 90_000, pollMs: 500 },
    );
    assert.equal(failure.session_id, null, 'D1 no Session was created');
    const paused = await client.beta.deployments.retrieve(deployment.id, { betas: BETAS });
    assert.equal(paused.status, 'paused', 'D1 next occurrence is fenced');
    assert.equal(paused.paused_reason?.error?.type, failure.error.type,
      'D1 pause retains the same classified cause');
    if (sqlite) {
      const database = path.join(dataDir, 'state', 'sessions.db');
      assert.equal(sqliteRows(database,
        'SELECT run_id FROM managed_deployment_run WHERE run_id = ?', failure.id).length, 1,
      'D1 one durable failed Run');
      assert.equal(sqliteRows(database,
        'SELECT deployment_id FROM managed_deployment WHERE deployment_id = ?', deployment.id).length, 1,
      'D1 one durable paused Deployment');
    } else if (pg.owned) {
      const runCount = docker('exec', pg.container, 'psql', '-U', 'postgres', '-d', 'awaken', '-tAc',
        'SELECT COUNT(*) FROM managed_deployment_run');
      const deploymentCount = docker('exec', pg.container, 'psql', '-U', 'postgres', '-d', 'awaken', '-tAc',
        'SELECT COUNT(*) FROM managed_deployment');
      assert.equal(Number(runCount), 1, 'D1 one durable failed Run');
      assert.equal(Number(deploymentCount), 1, 'D1 one durable paused Deployment');
    }
    console.log(`E2E PASS: production ${sqlite ? 'SQLite' : 'PostgreSQL'} scheduled failure persists one Run and its paused Deployment.`);
  } finally {
    try {
      if (server) await stopServer(server);
    } finally {
      try {
        if (upstream) await upstream.close();
      } finally {
        stopPostgres(pg);
        cleanupFixtureTree(root);
      }
    }
  }
}

main().catch((error) => {
  console.error('E2E FAIL:', error);
  process.exitCode = 1;
});
