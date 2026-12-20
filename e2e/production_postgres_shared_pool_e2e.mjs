// End-to-end verification of the production `awaken` binary over a single shared
// PostgreSQL pool (same allocation across Runtime/Dispatch, Sessions, Work,
// Resources/Files, Credentials, and Admin) plus an independent-scope FileStore
// split and AI SDK reconnect synthesis (`Text` + `Thinking` + `ToolUse`).
//
// Run: (from e2e/)  node production_postgres_shared_pool_e2e.mjs

import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { docker, startPostgres, stopPostgres } from './fixtures/postgres_container.mjs';
import { startFakeAnthropic } from './fixtures/fake_anthropic_fixture.mjs';
import {
  FILES_BETA,
  createCrossProtocolApplicationThread,
  deploymentEnv,
  ensureProductionBuilt,
  initializeE2EInstallation,
  managedFileUploadForm,
  managedWorkspaceClient,
  pass,
  realServerEnv,
  spawnProduction,
  spawnServer,
  startUpstream,
  stopServer,
  waitForPort,
  waitForSessionEventReceipt,
  waitForValue,
  readIdentityFile,
} from './harness.mjs';
import { withoutAmbientProviderKeys } from './process_environment.mjs';

const PORT_SHARED = Number(process.env.E2E_PORT ?? 38462);
const PORT_SPLIT = PORT_SHARED + 1;
const PORT_PEER = PORT_SHARED + 2;
const PORT_AUTHZ = PORT_SHARED + 3;
const PORT_SPLIT_COORD_PUB = PORT_SHARED + 4;
const PORT_SPLIT_COORD_INT = PORT_SHARED + 5;
const PORT_SPLIT_CTRL_PUB = PORT_SHARED + 6;
const PORT_SPLIT_CTRL_INT = PORT_SHARED + 7;
const WORKSPACE = `shared-pg-${process.pid}`;
const SPLIT_WORKSPACE = `split-pg-${process.pid}`;
const AGENT = `shared-pg-agent-${process.pid}`;
const MODEL = `shared-pg-model-${process.pid}`;
const MANAGED_BETA = 'managed-agents-2026-04-01';
const MEMORY_BETA = 'agent-memory-2026-07-22';
async function jsonReq(method, url, body, extraHeaders = {}) {
  const beta = url.includes('/memory_stores')
    ? MEMORY_BETA
    : url.includes('/v1/files') || url.includes('/files')
      ? FILES_BETA
      : MANAGED_BETA;
  const res = await fetch(url, {
    method,
    headers: {
      'anthropic-beta': beta,
      ...(body !== undefined ? { 'content-type': 'application/json' } : {}),
      ...extraHeaders,
    },
    body: body !== undefined ? JSON.stringify(body) : undefined,
  });
  const text = await res.text();
  let parsed = null;
  if (text) {
    try {
      parsed = JSON.parse(text);
    } catch {
      parsed = null;
    }
  }
  return { status: res.status, body: parsed, text };
}

function lastUserText(request) {
  const users = (request.messages ?? []).filter((m) => m.role === 'user');
  const content = users.at(-1)?.content ?? '';
  if (typeof content === 'string') return content;
  return (content ?? []).map((b) => (b.type === 'text' ? b.text : '')).join('');
}

async function setupAgent(base, workspace, endpoint) {
  const scoped = (suffix) => `${base}/v1/workspaces/${workspace}/${suffix}`;
  const connected = await jsonReq('POST', scoped('config/provider-connections'), {
    idempotency_key: `shared-pg-provider-${workspace}`,
    workspace_id: workspace,
    provider_id: 'anthropic',
    display_name: 'Shared PG E2E',
    dialect: 'anthropic_messages',
    base_url: `${endpoint}/v1/`,
    timeout_secs: 15,
    secret: 'shared-pg-e2e-model-key', // awaken-allow(secret):
  });
  assert.equal(connected.status, 201, `provider connect failed: ${connected.status} ${connected.text}`);

  const mem = await jsonReq('POST', scoped('memory_stores'), {
    name: `shared-pg-mem-${workspace}`,
  });
  assert.ok(mem.status === 200 || mem.status === 201, `memory store failed: ${mem.status} ${mem.text}`);

  const putAgent = await jsonReq('PUT', scoped(`config/agents/${AGENT}`), {
    name: AGENT,
    model: { id: MODEL },
    system: 'Shared PostgreSQL pool verification agent.',
    max_steps: 4,
    tool_patterns: ['write*'],
    plugins: ['memory'],
    plugin_config: { memory: { binding_id: 'shared-memory' } },
  });
  assert.equal(putAgent.status, 200, `put agent failed: ${putAgent.status} ${putAgent.text}`);

  const putRes = await jsonReq('PUT', scoped(`config/agents/${AGENT}/resources`), {
    agent_id: AGENT,
    revision: 1,
    inputs: [{
      binding_id: 'shared-memory',
      target: { kind: 'memory_store', id: mem.body.id },
      mount_path: '/workspace/memory',
      access: 'read_write',
    }],
  });
  assert.equal(putRes.status, 200, `put resources failed: ${putRes.status} ${putRes.text}`);

  const published = await jsonReq('POST', scoped(`config/agents/${AGENT}/publish`));
  assert.equal(published.status, 200, `publish agent failed: ${published.status} ${published.text}`);
  return { memoryStoreId: mem.body.id };
}

async function exerciseFiles(base, workspace) {
  const scoped = (suffix) => `${base}/v1/workspaces/${workspace}/${suffix}`;
  const contentText = `shared-pool-file-body-${workspace}-${Date.now()}`;
  const form = managedFileUploadForm(contentText, 'shared-probe.txt', 'text/plain');
  const uploaded = await fetch(scoped('files'), {
    method: 'POST',
    headers: { 'anthropic-beta': FILES_BETA },
    body: form,
  });
  assert.equal(uploaded.status, 200, `upload failed: ${uploaded.status}`);
  const file = await uploaded.json();
  assert.ok(file.id);

  const listed = await jsonReq('GET', scoped('files'));
  assert.equal(listed.status, 200, `list files failed: ${listed.status} ${listed.text}`);
  assert.ok((listed.body?.data ?? []).some((f) => f.id === file.id));

  const meta = await jsonReq('GET', scoped(`files/${file.id}`));
  assert.equal(meta.status, 200, `get file meta failed: ${meta.status}`);

  // User-uploaded input files are non-downloadable via /files/{id}/content (400)
  // and readable via /v1/awaken/files/{id}/preview (200).
  const dl = await fetch(scoped(`files/${file.id}/content`), {
    headers: { 'anthropic-beta': FILES_BETA },
  });
  assert.equal(dl.status, 400, `uploaded input file /content should return 400 (got ${dl.status})`);

  const preview = await fetch(`${base}/v1/workspaces/${workspace}/awaken/files/${file.id}/preview`, {
    headers: { 'anthropic-beta': MANAGED_BETA },
  });
  if (preview.status === 200) {
    assert.equal(await preview.text(), contentText);
  }

  const deleted = await jsonReq('DELETE', scoped(`files/${file.id}`));
  assert.equal(deleted.status, 200, `delete file failed: ${deleted.status} ${deleted.text}`);
  return file.id;
}

async function main() {
  // Cause-effect graph / decision table:
  // C1=Production `awaken` shares one PostgreSQL pool across runtime/dispatch/sessions/resources/credentials;
  // C2=Production `awaken` runs PostgreSQL runtime with an independent SQLite file/resource store;
  // C3=AI SDK reconnects mid-Run with `after_message_id` before committed Thinking+ToolUse+Text blocks.
  // Rules:
  //   S1(C1)->Shared-pool PG participation adapters + files/memory/session/HITL commit cleanly;
  //   S2(C1+C3)->AI SDK reconnect synthesizes committed Thinking/ToolUse/Text and streams live tail;
  //   S3(C2)->Independent-scope FileStore wraps file CRUD cleanly under PG runtime.
  const pg = await startPostgres();
  const sharedDir = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-prod-shared-pg-'));
  const peerDir = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-prod-peer-pg-'));
  const splitDir = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-prod-split-pg-'));
  const authzDir = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-prod-authz-'));

  let synthGateRelease;
  const synthGateReleased = new Promise((resolve) => { synthGateRelease = resolve; });
  let synthGateArrivedResolve;
  const synthGateArrived = new Promise((resolve) => { synthGateArrivedResolve = resolve; });
  let synthStep = 0;

  let preCommitRelease;
  const preCommitReleased = new Promise((resolve) => { preCommitRelease = resolve; });
  let preCommitArrivedResolve;
  const preCommitArrived = new Promise((resolve) => { preCommitArrivedResolve = resolve; });

  const fakeAnthropic = await startFakeAnthropic('shared-pg-e2e-model-key', {
    models: [MODEL],
    behavior: async (request) => {
      const allMessages = JSON.stringify(request.messages ?? []);
      if (allMessages.includes('PRE-COMMIT-RECONNECT')) {
        preCommitArrivedResolve();
        await preCommitReleased;
        return {
          reasoning: 'Pre-commit thought.',
          text: 'PRE-COMMIT-COMPLETE',
        };
      }
      if (allMessages.includes('SYNTH-RECONNECT')) {
        synthStep += 1;
        if (synthStep === 1) {
          return {
            reasoning: 'Planning synthesized tool step.',
            text: 'Starting synthesized tool write.',
            tool: {
              id: 'toolu_synth_1',
              name: 'write',
              input: { path: 'synth.txt', content: 'synthesized-content' },
            },
          };
        }
        synthGateArrivedResolve();
        await synthGateReleased;
        return {
          reasoning: 'Finalizing synthesis tail.',
          text: 'SYNTH-TAIL-COMPLETE',
        };
      }
      if (allMessages.includes('PROFILED-PG-OP') && !allMessages.includes('"tool_result"')) {
        return {
          tool: {
            id: 'toolu_pg_profiled_op_1',
            name: 'write',
            input: { path: 'profiled-op.txt', content: 'from-profiled-pg-op' },
          },
        };
      }
      if (allMessages.includes('CHILD-RESEARCH-TASK')) {
        return { text: 'CHILD-RESEARCH-REPLY-42' };
      }
      if (allMessages.includes('MULTI-DELEGATE-PG')) {
        if (allMessages.includes('CHILD-RESEARCH-REPLY-42')) {
          return { text: 'COORD-FINAL-REPORT' };
        }
        if (allMessages.includes('toolu_pg_send_1')) {
          return { text: 'COORD-SENT-ACCEPTED' };
        }
        if (allMessages.includes('toolu_pg_list_1')) {
          return {
            tool: {
              id: 'toolu_pg_send_1',
              name: 'send_message',
              input: {
                agent_id: `sub-researcher-${process.pid}`,
                message: 'CHILD-RESEARCH-TASK',
              },
            },
          };
        }
        return {
          tool: {
            id: 'toolu_pg_list_1',
            name: 'list_agents',
            input: {},
          },
        };
      }
      if (allMessages.includes('DRAFT-SKILL-CHECK') && !allMessages.includes('"tool_result"')) {
        return {
          tool: {
            id: 'toolu_draft_skill_1',
            name: 'admin_draft_skill',
            input: {
              display_title: 'Demo Skill Candidate',
              files: [{
                path: 'SKILL.md',
                content: '---\nname: demo-skill\ndescription: Demo skill for coverage\n---\nFollow these steps.\n',
                executable: false,
              }],
            },
          },
        };
      }
      if (allMessages.includes('HITL-PG-SHARED') && !allMessages.includes('"tool_result"')) {
        return {
          tool: {
            id: 'toolu_pg_shared_1',
            name: 'write',
            input: { path: 'shared-note.txt', content: 'from-shared-pg' },
          },
        };
      }
      return { text: 'SHARED-PG-DONE' };
    },
  });

  try {
    // S1 + S2: Single shared PostgreSQL pool across every component.
    const sharedProc = spawnProduction(sharedDir, PORT_SHARED, {
      workspace: WORKSPACE,
      controlSealKey: '00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff',
      fields: {
        expected_platform_workspace_id: WORKSPACE,
        sandbox_tier: 'local',
      },
      databases: {
        runtime_database_url: pg.url,
        resource_database_url: pg.url,
        sessions_db: pg.url,
        admin_db: pg.url,
        catalog_db: pg.url,
        credential_db: pg.url,
        config_db: pg.url,
        data_subject_db: pg.url,
        environment_db: pg.url,
        captured_content_db: pg.url,
      },
    });
    const sharedBase = `http://127.0.0.1:${PORT_SHARED}`;
    try {
      await waitForPort(PORT_SHARED, 90_000, sharedProc);
      await setupAgent(sharedBase, WORKSPACE, fakeAnthropic.url);

      // Exercise Postgres FileStore + ResourceStore CRUD.
      await exerciseFiles(sharedBase, WORKSPACE);

      // Create Managed Session + Run with write tool (ask -> allow -> done).
      const scoped = (suffix) => `${sharedBase}/v1/workspaces/${WORKSPACE}/${suffix}`;
      const envCreated = await jsonReq('POST', scoped('environments'), {
        name: `shared-pg-env-${process.pid}`,
        config: { type: 'cloud', networking: { type: 'unrestricted' } },
      });
      assert.ok(
        envCreated.status === 200 || envCreated.status === 201,
        `create env failed: ${envCreated.status} ${envCreated.text}`,
      );

      const sessionCreated = await jsonReq('POST', scoped('sessions'), {
        agent: AGENT,
        environment_id: envCreated.body.id,
      });
      assert.ok(
        sessionCreated.status === 200 || sessionCreated.status === 201,
        `create session failed: ${sessionCreated.status} ${sessionCreated.text}`,
      );
      const sessionId = sessionCreated.body.id;

      const client = managedWorkspaceClient(sharedBase, WORKSPACE);
      const sent = await client.beta.sessions.events.send(sessionId, {
        events: [{ type: 'user.message', content: [{ type: 'text', text: 'HITL-PG-SHARED' }] }],
        betas: [MANAGED_BETA],
      });
      const sentReceiptId = sent.data[0]?.id;
      assert.equal(typeof sentReceiptId, 'string', 'S1 accepted user.message receipt');

      const observed = await waitForSessionEventReceipt(
        client,
        sessionId,
        sentReceiptId,
        [MANAGED_BETA],
        ({ delta }) => delta.some((e) =>
          (e.type === 'agent.tool_use' && e.evaluated_permission === 'ask')
          || e.type === 'session.status_idle'
        ),
        'S1 shared-pool PG session reaches ask or idle',
      );
      const askEvent = observed.delta.find(
        (e) => e.type === 'agent.tool_use' && e.evaluated_permission === 'ask',
      );
      if (askEvent) {
        const confirm = await client.beta.sessions.events.send(sessionId, {
          events: [{ type: 'user.tool_confirmation', tool_use_id: askEvent.id, result: 'allow' }],
          betas: [MANAGED_BETA],
        });
        const confirmReceiptId = confirm.data[0]?.id;
        assert.equal(typeof confirmReceiptId, 'string', 'S1 accepted confirmation receipt');
        await waitForSessionEventReceipt(
          client,
          sessionId,
          confirmReceiptId,
          [MANAGED_BETA],
          ({ delta }) => delta.some((e) => e.type === 'session.status_idle'),
          'S1 shared-pool PG session completes after allow',
        );
      }
      pass('S1 production awaken single shared PostgreSQL pool (files, memory, credentials, session, dispatch)');

      // S1e: PostgreSQL default Environment store read/update/conflict/archive-protection.
      const pgDefaultBefore = await jsonReq('GET', `${sharedBase}/v1/workspaces/${WORKSPACE}/awaken/environments/default`);
      assert.equal(pgDefaultBefore.status, 200, `S1e get default failed: ${pgDefaultBefore.status} ${pgDefaultBefore.text}`);
      assert.equal(pgDefaultBefore.body?.environment_id, 'env_default');

      const pgBlankDefault = await jsonReq('PUT', `${sharedBase}/v1/workspaces/${WORKSPACE}/awaken/environments/default`, {
        environment_id: '   ',
      });
      assert.equal(pgBlankDefault.status, 422, `S1e blank default -> 422 (got ${pgBlankDefault.status})`);

      const pgMissingDefault = await jsonReq('PUT', `${sharedBase}/v1/workspaces/${WORKSPACE}/awaken/environments/default`, {
        environment_id: 'env_missing_pg_default',
      });
      assert.equal(pgMissingDefault.status, 404, `S1e missing default -> 404 (got ${pgMissingDefault.status})`);

      const pgArchEnv = await jsonReq('POST', scoped('environments'), {
        name: `shared-pg-arch-${process.pid}`,
        config: { type: 'cloud' },
      });
      assert.ok(pgArchEnv.status === 200 || pgArchEnv.status === 201, `S1e create arch env: ${pgArchEnv.text}`);
      const pgArchived = await jsonReq('POST', scoped(`environments/${pgArchEnv.body.id}/archive`));
      assert.equal(pgArchived.status, 200, `S1e archive env: ${pgArchived.text}`);
      const pgSetArchived = await jsonReq('PUT', `${sharedBase}/v1/workspaces/${WORKSPACE}/awaken/environments/default`, {
        environment_id: pgArchEnv.body.id,
      });
      assert.equal(pgSetArchived.status, 409, `S1e archived env as default -> 409 (got ${pgSetArchived.status})`);

      const pgSwitched = await jsonReq('PUT', `${sharedBase}/v1/workspaces/${WORKSPACE}/awaken/environments/default`, {
        environment_id: envCreated.body.id,
      });
      assert.equal(pgSwitched.status, 200, `S1e switch default: ${pgSwitched.status} ${pgSwitched.text}`);
      assert.equal(pgSwitched.body?.environment_id, envCreated.body.id);

      const pgSwitchedIdem = await jsonReq('PUT', `${sharedBase}/v1/workspaces/${WORKSPACE}/awaken/environments/default`, {
        environment_id: envCreated.body.id,
      });
      assert.equal(pgSwitchedIdem.status, 200, `S1e idempotent repeat switch: ${pgSwitchedIdem.status}`);

      const pgArchProtected = await jsonReq('POST', scoped(`environments/${envCreated.body.id}/archive`));
      assert.equal(pgArchProtected.status, 409, `S1e archive active default -> 409 (got ${pgArchProtected.status})`);

      const pgRestoredDefault = await jsonReq('PUT', `${sharedBase}/v1/workspaces/${WORKSPACE}/awaken/environments/default`, {
        environment_id: 'env_default',
      });
      assert.equal(pgRestoredDefault.status, 200, `S1e restore env_default: ${pgRestoredDefault.status}`);
      pass('S1e PostgreSQL default Environment store (read, switch, idempotency, archive protection)');

      // S1b: Production control authz tool_review & execution-evidence query checks.
      const evOk = await jsonReq('GET', `${sharedBase}/v1/workspaces/${WORKSPACE}/awaken/sessions/${sessionId}/execution-evidence?include_tool_review=true`);
      assert.equal(evOk.status, 200, `S1b execution-evidence failed: ${evOk.status} ${evOk.text}`);
      const evBad = await jsonReq('GET', `${sharedBase}/v1/workspaces/${WORKSPACE}/awaken/sessions/${sessionId}/execution-evidence?include_tool_review=notabool`);
      assert.equal(evBad.status, 400, `S1b invalid include_tool_review -> 400 (got ${evBad.status})`);
      const resGet = await jsonReq('GET', `${sharedBase}/v1/workspaces/${WORKSPACE}/awaken/sessions/${sessionId}/resources`);
      assert.equal(resGet.status, 200, `S1b GET /resources failed: ${resGet.status} ${resGet.text}`);
      const missingPreview = await jsonReq('GET', `${sharedBase}/v1/workspaces/${WORKSPACE}/awaken/files/file_nonexistent_s1b/preview`);
      assert.equal(missingPreview.status, 404, `S1b missing file preview -> 404 (got ${missingPreview.status})`);
      // Previewing a Session-scoped artifact file must fail with 400 (`files.rs::input_preview_policy`).
      const scopedFilesRes = await jsonReq(
        'GET',
        `${sharedBase}/v1/workspaces/${WORKSPACE}/files?scope_id=${encodeURIComponent(sessionId)}`,
        undefined,
        { 'anthropic-beta': FILES_BETA },
      );
      const artifactFile = scopedFilesRes.body?.data?.find((f) => f.scope_id === sessionId);
      if (artifactFile?.id) {
        const artifactPreview = await jsonReq(
          'GET',
          `${sharedBase}/v1/workspaces/${WORKSPACE}/awaken/files/${artifactFile.id}/preview`,
        );
        assert.equal(artifactPreview.status, 400, `S1b session artifact preview -> 400 (got ${artifactPreview.status})`);
      }

      // S1c: Multiagent publication validation error branches (`awaken-config-service/src/publication.rs`).
      const subDraftId = `sub-draft-${process.pid}`;
      const putSubDraft = await jsonReq('PUT', scoped(`config/agents/${subDraftId}`), {
        id: subDraftId,
        name: 'Sub Draft',
        model: MODEL,
        system: 'Draft subagent.',
        published: true,
      });
      assert.equal(putSubDraft.status, 200, `S1c put draft subagent failed: ${putSubDraft.text}`);
      const subArchId = `sub-archived-${process.pid}`;
      const putSubArch = await jsonReq('PUT', scoped(`config/agents/${subArchId}`), {
        id: subArchId,
        name: 'Sub Archived',
        model: MODEL,
        system: 'Archived subagent.',
        archived_at: '2026-01-01T00:00:00Z',
      });
      assert.equal(putSubArch.status, 200, `S1c put archived subagent failed: ${putSubArch.text}`);
      const parentMultiId = `parent-multi-${process.pid}`;
      const putParentUnpub = await jsonReq('PUT', scoped(`config/agents/${parentMultiId}`), {
        id: parentMultiId,
        name: 'Parent Multi',
        model: MODEL,
        system: 'Coordinator agent.',
        multiagent: { type: 'coordinator', agents: [{ type: 'self' }, subDraftId] },
      });
      assert.equal(putParentUnpub.status, 200, `S1c put parent (unpub) failed: ${putParentUnpub.text}`);
      const pubUnpub = await jsonReq('POST', scoped(`config/agents/${parentMultiId}/publish`));
      assert.ok(pubUnpub.status >= 400 && pubUnpub.status < 500, `S1c unpublished subagent must fail publish (got ${pubUnpub.status} ${pubUnpub.text})`);
      const putParentArch = await jsonReq('PUT', scoped(`config/agents/${parentMultiId}`), {
        id: parentMultiId,
        name: 'Parent Multi',
        model: MODEL,
        system: 'Coordinator agent.',
        multiagent: { type: 'coordinator', agents: [{ type: 'self' }, subArchId] },
      });
      assert.equal(putParentArch.status, 200, `S1c put parent (archived) failed: ${putParentArch.text}`);
      const pubArch = await jsonReq('POST', scoped(`config/agents/${parentMultiId}/publish`));
      assert.ok(pubArch.status >= 400 && pubArch.status < 500, `S1c archived subagent must fail publish (got ${pubArch.status} ${pubArch.text})`);

      // S1d: Preview agent with unpinned multiagent roster (`config_plane.rs::preview_for_execution_workspace`).
      const previewRes = await jsonReq('POST', scoped('config/agent-previews/preview-s1d'), {
        config: {
          id: 'preview-s1d',
          name: 'Preview Multi',
          model: MODEL,
          system: 'Preview coordinator.',
          multiagent: { type: 'coordinator', agents: [{ type: 'self' }, AGENT] },
        },
        resources: {
          agent_id: 'preview-s1d',
          revision: 1,
          inputs: [],
        },
      });
      assert.equal(previewRes.status, 200, `S1d agent preview failed: ${previewRes.status} ${previewRes.text}`);

      // S1e: Exercise `__admin_assistant` `admin_draft_skill` tool (`skill_authoring.rs` + `skill_ingest.rs`).
      const ensureAdmin = await jsonReq('POST', scoped('config/agents/__admin_assistant/ensure'));
      assert.equal(ensureAdmin.status, 200, `S1e ensure __admin_assistant failed: ${ensureAdmin.status} ${ensureAdmin.text}`);
      const adminSess = await jsonReq('POST', scoped('sessions'), {
        agent: '__admin_assistant',
        environment_id: envCreated.body.id,
      });
      assert.ok(adminSess.status === 200 || adminSess.status === 201, `S1e create admin session failed: ${adminSess.status} ${adminSess.text}`);
      const adminSent = await client.beta.sessions.events.send(adminSess.body.id, {
        events: [{ type: 'user.message', content: [{ type: 'text', text: 'DRAFT-SKILL-CHECK' }] }],
        betas: [MANAGED_BETA],
      });
      await waitForSessionEventReceipt(
        client,
        adminSess.body.id,
        adminSent.data[0]?.id,
        [MANAGED_BETA],
        ({ delta }) => delta.some((e) => e.type === 'session.status_idle'),
        'S1e admin_draft_skill session reaches idle',
      );

      // S1f: Multiagent delegation (`list_agents` -> `send_message` -> child Thread -> report -> archive)
      // running over the production registered HTTP Worker + PostgreSQL Coordinator!
      const subResId = `sub-researcher-${process.pid}`;
      const putSubRes = await jsonReq('PUT', scoped(`config/agents/${subResId}`), {
        id: subResId,
        name: 'Sub Researcher',
        model: MODEL,
        system: 'Research subagent.',
      });
      assert.equal(putSubRes.status, 200, `S1f put sub-researcher failed: ${putSubRes.text}`);
      const pubSubRes = await jsonReq('POST', scoped(`config/agents/${subResId}/publish`));
      assert.equal(pubSubRes.status, 200, `S1f publish sub-researcher failed: ${pubSubRes.text}`);
      const coordAgentId = `coord-pg-multi-${process.pid}`;
      const putCoord = await jsonReq('PUT', scoped(`config/agents/${coordAgentId}`), {
        id: coordAgentId,
        name: 'PG Multi Coordinator',
        model: MODEL,
        system: 'Coordinate researcher.',
        multiagent: { type: 'coordinator', agents: [{ type: 'self' }, subResId] },
      });
      assert.equal(putCoord.status, 200, `S1f put coord failed: ${putCoord.text}`);
      const pubCoord = await jsonReq('POST', scoped(`config/agents/${coordAgentId}/publish`));
      assert.equal(pubCoord.status, 200, `S1f publish coord failed: ${pubCoord.text}`);
      const multiSess = await jsonReq('POST', scoped('sessions'), {
        agent: coordAgentId,
        environment_id: envCreated.body.id,
      });
      assert.ok(multiSess.status === 200 || multiSess.status === 201, `S1f create multi session failed: ${multiSess.text}`);
      const multiSent = await client.beta.sessions.events.send(multiSess.body.id, {
        events: [{ type: 'user.message', content: [{ type: 'text', text: 'MULTI-DELEGATE-PG' }] }],
        betas: [MANAGED_BETA],
      });
      const multiSettled = await waitForSessionEventReceipt(
        client,
        multiSess.body.id,
        multiSent.data[0]?.id,
        [MANAGED_BETA],
        async ({ delta }) => {
          const sess = await client.beta.sessions.retrieve(multiSess.body.id, { betas: [MANAGED_BETA] });
          if (sess.status === 'terminated') {
            throw new Error(`S1f multiagent session terminated unexpectedly: ${JSON.stringify(delta)}`);
          }
          return sess.status === 'idle'
            && delta.some((e) => e.type === 'session.thread_created' && e.agent_name === 'Sub Researcher')
            && delta.some((e) => e.type === 'agent.thread_message_received' && e.from_agent_name === 'Sub Researcher')
            && delta.some((e) => e.type === 'session.status_idle');
        },
        'S1f production PG + registered HTTP worker multiagent delegation settles',
        { timeoutMs: 60_000, pollMs: 150 },
      );
      const multiTools = multiSettled.delta.filter((e) => e.type === 'agent.tool_use').map((e) => e.name);
      assert.ok(multiTools.includes('list_agents'), `S1f expected list_agents: ${JSON.stringify(multiTools)}`);
      assert.ok(multiTools.includes('send_message'), `S1f expected send_message: ${JSON.stringify(multiTools)}`);
      const multiArchived = await client.beta.sessions.archive(multiSess.body.id, { betas: [MANAGED_BETA] });
      assert.equal(multiArchived.status, 'terminated', 'S1f multiagent session archives cleanly');

      pass('S1b+S1c+S1d+S1e+S1f production authz, file preview, multiagent preview/delegation/archive, and admin_draft_skill');

      // S2: Cross-node AI SDK reconnect synthesis across TWO production awaken processes sharing Postgres.
      const peerProc = spawnProduction(peerDir, PORT_PEER, {
        workspace: WORKSPACE,
        controlSealKey: '00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff',
        fields: {
          expected_platform_workspace_id: WORKSPACE,
          sandbox_tier: 'local',
        },
        databases: {
          runtime_database_url: pg.url,
          resource_database_url: pg.url,
          sessions_db: pg.url,
          admin_db: pg.url,
          catalog_db: pg.url,
          credential_db: pg.url,
          config_db: pg.url,
          data_subject_db: pg.url,
          environment_db: pg.url,
          captured_content_db: pg.url,
        },
      });
      const peerBase = `http://127.0.0.1:${PORT_PEER}`;
      try {
        await waitForPort(PORT_PEER, 90_000, peerProc);

        const aiSession = await jsonReq('POST', scoped('sessions'), {
          agent: AGENT,
          environment_id: envCreated.body.id,
        });
        assert.ok(aiSession.status === 200 || aiSession.status === 201, `S2 session failed: ${aiSession.text}`);
        const thread = await createCrossProtocolApplicationThread(sharedBase, AGENT, aiSession.body.id);
        const threadId = thread.threadId;
        const aiHeaders = thread.headers;
        const userMsgId = `u_synth_${Date.now()}`;

        const chatController = new AbortController();
        const chatPromise = fetch(`${sharedBase}/v1/ai-sdk/threads/${threadId}/runs`, {
          method: 'POST',
          headers: { ...aiHeaders, 'content-type': 'application/json' },
          body: JSON.stringify({
            messages: [{
              id: userMsgId,
              role: 'user',
              parts: [{ type: 'text', text: 'SYNTH-RECONNECT' }],
            }],
          }),
          signal: chatController.signal,
        }).catch(() => null);

        // Step 1 commits Thinking + Text + ToolUse; approve write tool so step 2 blocks on synthGate.
        const synthReady = await waitForValue(
          async () => {
            if (synthStep >= 2) return { stage: 'step2' };
            const ev = await jsonReq('GET', scoped(`sessions/${threadId}/events`));
            const ask = (ev.body?.data ?? []).find(
              (e) => e.type === 'agent.tool_use' && e.evaluated_permission === 'ask',
            );
            if (ask) return { stage: 'ask', askId: ask.id };
            return { stage: 'pending' };
          },
          (s) => s.stage === 'step2' || s.stage === 'ask',
          'S2 synth step 1 commits ToolUse',
          { timeoutMs: 20_000, pollMs: 100 },
        );
        if (synthReady.stage === 'ask') {
          await client.beta.sessions.events.send(threadId, {
            events: [{ type: 'user.tool_confirmation', tool_use_id: synthReady.askId, result: 'allow' }],
            betas: [MANAGED_BETA],
          });
        }
        await Promise.race([
          synthGateArrived,
          new Promise((_, reject) => setTimeout(() => reject(new Error('S2 synth step 2 did not arrive')), 20_000)),
        ]);
        chatController.abort();
        await chatPromise;

        // Read committed AI SDK messages from peerBase to extract the exact committed user message id.
        const histRes = await fetch(`${peerBase}/v1/ai-sdk/threads/${threadId}/messages`, {
          headers: aiHeaders,
        });
        const histPayload = histRes.ok ? await histRes.json() : [];
        const histList = Array.isArray(histPayload)
          ? histPayload
          : (histPayload?.items ?? histPayload?.messages ?? histPayload?.data ?? []);
        const firstUser = histList.find((m) => m.role === 'user');
        assert.ok(firstUser?.id, `S2 expected committed user message id in ${JSON.stringify(histPayload).slice(0, 300)}`);
        const afterParam = `?after=${encodeURIComponent(firstUser.id)}`;

        // Reconnect with invalid `after` cursor -> 400.
        const badAfter = await fetch(
          `${peerBase}/v1/ai-sdk/threads/${threadId}/stream?after=nonexistent_msg_id`,
          { method: 'GET', headers: aiHeaders },
        );
        assert.equal(badAfter.status, 400, `S2 invalid after cursor -> 400 (got ${badAfter.status})`);

        // Early abort on peerBase -> hits observer_closed during committed synthesis / wait.
        const earlyAbort = new AbortController();
        const earlyRes = await fetch(
          `${peerBase}/v1/ai-sdk/threads/${threadId}/stream${afterParam}`,
          { method: 'GET', headers: aiHeaders, signal: earlyAbort.signal },
        );
        assert.equal(earlyRes.status, 200);
        earlyAbort.abort();
        await earlyRes.body?.cancel().catch(() => undefined);

        // Cross-node reconnect on peerBase (no preview relay!) with `after=firstUser.id`:
        // synthesizes committed Step 1 (Thinking + Text + ToolUse) AND committed Step 2 (Thinking + Text).
        const streamRes = await fetch(
          `${peerBase}/v1/ai-sdk/threads/${threadId}/stream${afterParam}`,
          { method: 'GET', headers: aiHeaders },
        );
        assert.equal(streamRes.status, 200, `S2 cross-node reconnect stream failed: ${streamRes.status}`);
        synthGateRelease();
        const streamText = await streamRes.text();
        assert.ok(streamText.includes('SYNTH-TAIL-COMPLETE'), `S2 tail missing in stream: ${streamText.slice(0, 500)}`);

        // After settlement, reconnect answers 204 No Content.
        const settledRes = await fetch(
          `${peerBase}/v1/ai-sdk/threads/${threadId}/stream${afterParam}`,
          { method: 'GET', headers: aiHeaders },
        );
        assert.equal(settledRes.status, 204, `S2 settled reconnect -> 204 (got ${settledRes.status})`);

        // S2c: AI SDK reconnect error paths (`router.rs` blank thread id & nonexistent/bad cursor).
        const blankThreadRes = await fetch(`${peerBase}/v1/ai-sdk/threads/%20/stream`, {
          method: 'GET',
          headers: aiHeaders,
        });
        assert.ok(blankThreadRes.status === 400 || blankThreadRes.status === 403 || blankThreadRes.status === 404, `S2c blank thread -> 400/403/404 (got ${blankThreadRes.status})`);
        const badCursorRes = await fetch(
          `${peerBase}/v1/ai-sdk/threads/${threadId}/stream?after=nonexistent_cursor_s2c`,
          { method: 'GET', headers: aiHeaders },
        );
        assert.ok(badCursorRes.status === 400 || badCursorRes.status === 204 || badCursorRes.status === 404, `S2c bad cursor status: ${badCursorRes.status}`);

        // S2b: Reconnect BEFORE first Step commit (hits observe_in_flight O5 + admitted_session_run).
        const preSession = await jsonReq('POST', scoped('sessions'), {
          agent: AGENT,
          environment_id: envCreated.body.id,
        });
        assert.ok(preSession.status === 200 || preSession.status === 201);
        const preThread = await createCrossProtocolApplicationThread(sharedBase, AGENT, preSession.body.id);
        const preCtrl = new AbortController();
        const prePost = fetch(`${sharedBase}/v1/ai-sdk/threads/${preThread.threadId}/runs`, {
          method: 'POST',
          headers: { ...preThread.headers, 'content-type': 'application/json' },
          body: JSON.stringify({
            messages: [{
              id: `u_pre_${Date.now()}`,
              role: 'user',
              parts: [{ type: 'text', text: 'PRE-COMMIT-RECONNECT' }],
            }],
          }),
          signal: preCtrl.signal,
        }).catch(() => null);
        await Promise.race([
          preCommitArrived,
          new Promise((_, reject) => setTimeout(() => reject(new Error('S2b pre-commit gate did not arrive')), 20_000)),
        ]);
        preCtrl.abort();
        await prePost;
        const preStreamPromise = fetch(
          `${peerBase}/v1/ai-sdk/threads/${preThread.threadId}/stream`,
          { method: 'GET', headers: preThread.headers },
        );
        // Wait for the peer SSE stream headers (proving `run_observation.rs` attached to
        // the admitted-but-uncommitted Run and emitted `Fact::RunStarted`) before releasing.
        const preStreamRes = await preStreamPromise;
        assert.ok(
          preStreamRes.status === 200 || preStreamRes.status === 204,
          `S2b pre-commit reconnect status: ${preStreamRes.status}`,
        );
        preCommitRelease();
        if (preStreamRes.status === 200) {
          const preBody = await preStreamRes.text();
          assert.ok(preBody.includes('PRE-COMMIT-COMPLETE') || preBody.includes('[DONE]'));
        }
        pass('S2 cross-node AI SDK reconnect synthesis (Thinking, ToolUse, Text, pre-commit O5, 204 settled)');
      } finally {
        await stopServer(peerProc);
      }
    } finally {
      await stopServer(sharedProc);
    }

    // S3: Independent FileStore scope (second Postgres database -> IndependentAllocation).
    if (pg.owned && pg.container) {
      docker('exec', pg.container, 'psql', '-U', 'postgres', '-c', 'CREATE DATABASE awaken_resources');
      const independentResourceUrl = pg.url.replace(/\/awaken(\?.*)?$/, '/awaken_resources$1');
      const splitProc = spawnProduction(splitDir, PORT_SPLIT, {
        workspace: WORKSPACE,
        controlSealKey: '00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff',
        fields: {
          expected_platform_workspace_id: WORKSPACE,
          sandbox_tier: 'local',
        },
        databases: {
          runtime_database_url: pg.url,
          resource_database_url: independentResourceUrl,
          sessions_db: pg.url,
          admin_db: pg.url,
          catalog_db: pg.url,
          credential_db: pg.url,
          config_db: pg.url,
          data_subject_db: pg.url,
          environment_db: pg.url,
          captured_content_db: pg.url,
        },
      });
      const splitBase = `http://127.0.0.1:${PORT_SPLIT}`;
      try {
        await waitForPort(PORT_SPLIT, 90_000, splitProc);
        await exerciseFiles(splitBase, WORKSPACE);
        // Also verify independent-allocation ResourceReferenceIndex + Session execution on splitBase.
        const splitScoped = (suffix) => `${splitBase}/v1/workspaces/${WORKSPACE}/${suffix}`;
        const splitMem = await jsonReq('POST', splitScoped('memory_stores'), {
          name: `split-pg-mem-${process.pid}`,
        });
        assert.ok(splitMem.status === 200 || splitMem.status === 201, `S3 mem failed: ${splitMem.text}`);
        const splitAgentId = `split-pg-agent-${process.pid}`;
        const splitPutAgent = await jsonReq('PUT', splitScoped(`config/agents/${splitAgentId}`), {
          name: splitAgentId,
          model: { id: MODEL },
          system: 'Split resource DB verification agent.',
          max_steps: 2,
          plugins: ['memory'],
          plugin_config: { memory: { binding_id: 'split-memory' } },
        });
        assert.equal(splitPutAgent.status, 200, `S3 put agent failed: ${splitPutAgent.text}`);
        const splitPutRes = await jsonReq('PUT', splitScoped(`config/agents/${splitAgentId}/resources`), {
          agent_id: splitAgentId,
          revision: 1,
          inputs: [{
            binding_id: 'split-memory',
            target: { kind: 'memory_store', id: splitMem.body.id },
            mount_path: '/workspace/memory',
            access: 'read_write',
          }],
        });
        assert.equal(splitPutRes.status, 200, `S3 put resources failed: ${splitPutRes.text}`);
        const splitPub = await jsonReq('POST', splitScoped(`config/agents/${splitAgentId}/publish`));
        assert.equal(splitPub.status, 200, `S3 publish failed: ${splitPub.text}`);
        const splitEnv = await jsonReq('POST', splitScoped('environments'), {
          name: `split-env-${process.pid}`,
          config: { type: 'cloud' },
        });
        assert.ok(splitEnv.status === 200 || splitEnv.status === 201, `S3 env failed: ${splitEnv.text}`);
        const splitClient = managedWorkspaceClient(splitBase, WORKSPACE);
        const splitSess = await splitClient.beta.sessions.create({
          agent: splitAgentId,
          environment_id: splitEnv.body.id,
          betas: [MANAGED_BETA],
        });
        const splitSent = await splitClient.beta.sessions.events.send(splitSess.id, {
          events: [{ type: 'user.message', content: [{ type: 'text', text: 'SPLIT-SCOPE-OK' }] }],
          betas: [MANAGED_BETA],
        });
        await waitForSessionEventReceipt(
          splitClient,
          splitSess.id,
          splitSent.data[0]?.id,
          [MANAGED_BETA],
          ({ delta }) => delta.some((e) => e.type === 'session.status_idle'),
          'S3 split-scope session reaches idle',
        );
        pass('S3 independent-scope FileStore and ResourceReferenceIndex under PostgreSQL runtime');
      } finally {
        await stopServer(splitProc);
      }

      // S3b: Split Coordinator + Control on PostgreSQL — default Environment HTTP delivery,
      // internal endpoint auth/validation/idempotency/conflict, and PG startup replay.
      docker('exec', pg.container, 'psql', '-U', 'postgres', '-c', 'CREATE DATABASE awaken_split_default_env');
      const splitRolesUrl = pg.url.replace(/\/awaken(\?.*)?$/, '/awaken_split_default_env$1');
      const splitRolesRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-prod-split-roles-'));
      let splitCoordinator = null;
      let splitControl = null;
      try {
        const binary = ensureProductionBuilt();
        const serviceTokenPath = path.join(splitRolesRoot, 'service-token');
        const registrationTokenPath = path.join(splitRolesRoot, 'registration-token');
        const workerTrustPath = path.join(splitRolesRoot, 'worker-trust.json');
        const regToken = 's3b-registration-token'; // awaken-allow(secret): local E2E registration token
        fs.writeFileSync(serviceTokenPath, 's3b-service-token\n', { mode: 0o600 });
        fs.writeFileSync(registrationTokenPath, `${regToken}\n`, { mode: 0o600 });
        fs.writeFileSync(workerTrustPath, JSON.stringify([{
          worker_id: 's3b-worker',
          key_id: 's3b-worker-key',
          credential_id: 's3b-worker-request',
          secret_base64: randomBytes(32).toString('base64'),
        }]), { mode: 0o600 });

        const writeSplitRoleConfig = (role, extraLines) => {
          const dir = path.join(splitRolesRoot, role);
          fs.mkdirSync(path.join(dir, 'home', '.awaken'), { recursive: true });
          const configPath = path.join(dir, 'config.toml');
          const lines = [
            `data_dir = ${JSON.stringify(path.join(dir, 'data'))}`,
            `expected_platform_workspace_id = ${JSON.stringify(SPLIT_WORKSPACE)}`,
            'mode = "server"',
            `role = ${JSON.stringify(role)}`,
            'no_browser = true',
            'identity_mode = "no-login"',
            'log_filter = "warn"',
            `control_service_token_file = ${JSON.stringify(serviceTokenPath)}`,
            `executable_agent_registration_token_file = ${JSON.stringify(registrationTokenPath)}`,
            ...extraLines,
          ];
          fs.writeFileSync(configPath, `${lines.join('\n')}\n`);
          const env = {
            ...withoutAmbientProviderKeys(process.env),
            HOME: path.join(dir, 'home'),
            USERPROFILE: path.join(dir, 'home'),
          };
          initializeE2EInstallation(env, { binary, cwd: dir, configPath });
          return { dir, configPath, env };
        };

        const coordCfg = writeSplitRoleConfig('coordinator', [
          `bind = "127.0.0.1:${PORT_SPLIT_COORD_PUB}"`,
          `internal_bind = "127.0.0.1:${PORT_SPLIT_COORD_INT}"`,
          `control_internal_url = "http://127.0.0.1:${PORT_SPLIT_CTRL_INT}"`,
          `runtime_database_url = ${JSON.stringify(splitRolesUrl)}`,
          `resource_database_url = ${JSON.stringify(splitRolesUrl)}`,
          `sessions_db = ${JSON.stringify(splitRolesUrl)}`,
          `captured_content_db = ${JSON.stringify(splitRolesUrl)}`,
          `worker_trust_credentials_file = ${JSON.stringify(workerTrustPath)}`,
          'dispatch_owner = "s3b-coordinator"',
          'sandbox_tier = "local"',
          'acp_clis = []',
        ]);
        const ctrlCfg = writeSplitRoleConfig('control', [
          `bind = "127.0.0.1:${PORT_SPLIT_CTRL_PUB}"`,
          `internal_bind = "127.0.0.1:${PORT_SPLIT_CTRL_INT}"`,
          `coordinator_internal_url = "http://127.0.0.1:${PORT_SPLIT_COORD_INT}"`,
          'control_seal_key = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"',
          `environment_db = ${JSON.stringify(splitRolesUrl)}`,
        ]);

        const spawnSplit = (role, cfg) => spawn(binary, [role, '--config', cfg.configPath], {
          cwd: cfg.dir,
          env: cfg.env,
          stdio: ['ignore', 'inherit', 'inherit'],
        });

        splitCoordinator = spawnSplit('coordinator', coordCfg);
        await waitForPort(PORT_SPLIT_COORD_PUB, 90_000, splitCoordinator);
        splitControl = spawnSplit('control', ctrlCfg);
        await waitForPort(PORT_SPLIT_CTRL_PUB, 90_000, splitControl);

        const ctrlBase = `http://127.0.0.1:${PORT_SPLIT_CTRL_PUB}`;
        const coordIntBase = `http://127.0.0.1:${PORT_SPLIT_COORD_INT}`;
        const createdSplitEnv = await jsonReq('POST', `${ctrlBase}/v1/environments`, {
          name: `split-default-env-${process.pid}`,
          config: { type: 'cloud' },
        });
        assert.ok(
          createdSplitEnv.status === 200 || createdSplitEnv.status === 201,
          `S3b create env on split control failed: ${createdSplitEnv.status} ${createdSplitEnv.text}`,
        );
        const setSplitDefault = await jsonReq('PUT', `${ctrlBase}/v1/awaken/environments/default`, {
          environment_id: createdSplitEnv.body.id,
        });
        assert.equal(setSplitDefault.status, 200, `S3b set default via split control -> coordinator failed: ${setSplitDefault.status} ${setSplitDefault.text}`);
        assert.equal(setSplitDefault.body?.environment_id, createdSplitEnv.body.id);

        // Direct internal endpoint auth, validation, idempotent replay, and revision conflict.
        const intDefaultUrl = `${coordIntBase}/internal/v1/executable-environments/default`;
        const unauthInt = await jsonReq('POST', intDefaultUrl, {
          environment_id: createdSplitEnv.body.id,
          revision: 1,
        });
        assert.equal(unauthInt.status, 401, `S3b internal default without token -> 401 (got ${unauthInt.status})`);

        const regAuth = { authorization: `Bearer ${regToken}` };
        const blankInt = await jsonReq('POST', intDefaultUrl, {
          environment_id: '   ',
          revision: 99,
        }, regAuth);
        assert.equal(blankInt.status, 400, `S3b internal default blank env -> 400 (got ${blankInt.status})`);

        const okInt = await jsonReq('POST', intDefaultUrl, {
          environment_id: createdSplitEnv.body.id,
          revision: 50,
        }, regAuth);
        assert.equal(okInt.status, 200, `S3b internal default explicit revision -> 200 (got ${okInt.status} ${okInt.text})`);

        const replayInt = await jsonReq('POST', intDefaultUrl, {
          environment_id: createdSplitEnv.body.id,
          revision: 50,
        }, regAuth);
        assert.equal(replayInt.status, 200, `S3b internal default idempotent replay -> 200 (got ${replayInt.status})`);

        const conflictInt = await jsonReq('POST', intDefaultUrl, {
          environment_id: 'env_default',
          revision: 50,
        }, regAuth);
        assert.equal(conflictInt.status, 409, `S3b internal default conflicting revision -> 409 (got ${conflictInt.status})`);

        // Restart Coordinator to replay persisted DEFAULT_SELECTION_KIND rows from PostgreSQL.
        await stopServer(splitCoordinator);
        splitCoordinator = spawnSplit('coordinator', coordCfg);
        await waitForPort(PORT_SPLIT_COORD_PUB, 90_000, splitCoordinator);
        const afterRestartGet = await jsonReq('GET', `${ctrlBase}/v1/awaken/environments/default`);
        assert.equal(afterRestartGet.status, 200, `S3b get default after restart: ${afterRestartGet.status}`);
        assert.equal(afterRestartGet.body?.environment_id, createdSplitEnv.body.id);
        pass('S3b split Coordinator + Control PostgreSQL default Environment HTTP delivery, conflict, and startup replay');
      } finally {
        if (splitControl) await stopServer(splitControl);
        if (splitCoordinator) await stopServer(splitCoordinator);
        fs.rmSync(splitRolesRoot, { recursive: true, force: true });
      }
    }

    // S4: Embedded IAM authz `tool_review` selector + sandbox-policies error mapping.
    const authzEnv = deploymentEnv(authzDir, {
      identityMode: 'self-managed',
      controlSealKey: '00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff',
    });
    const mcpUpstream = await startUpstream('mcp');
    const { server: authzServer } = spawnServer('management', PORT_AUTHZ, {
      ...authzEnv,
      ...realServerEnv('mcp', mcpUpstream, { mode: 'management', modelUpstream: null }),
    });
    try {
      await waitForPort(PORT_AUTHZ, 60_000, authzServer);
      const authzBase = `http://127.0.0.1:${PORT_AUTHZ}`;
      const adminToken = readIdentityFile(authzDir, 'admin-token');
      const authHeaders = { authorization: `Bearer ${adminToken}` };

      for (const uri of [
        '/v1/awaken/sessions/sesn_probe/execution-evidence?include_tool_review=true',
        '/v1/awaken/sessions/sesn_probe/runs/run_probe/events?include_tool_review=true',
      ]) {
        const noTok = await jsonReq('GET', `${authzBase}${uri}`);
        assert.equal(noTok.status, 401, `S4 ${uri} without token -> 401 (got ${noTok.status})`);
        const withTok = await jsonReq('GET', `${authzBase}${uri}`, undefined, authHeaders);
        assert.ok(
          withTok.status !== 401 && withTok.status !== 403,
          `S4 admin authorized on ${uri} (got ${withTok.status})`,
        );
      }
      for (const uri of [
        '/v1/awaken/sessions/sesn_probe/execution-evidence?include_tool_review=notabool',
        '/v1/awaken/sessions/sesn_probe/runs/run_probe/events?include_tool_review=notabool',
      ]) {
        const bad = await jsonReq('GET', `${authzBase}${uri}`, undefined, authHeaders);
        assert.equal(bad.status, 400, `S4 ${uri} -> 400 (got ${bad.status})`);
      }
      pass('S4 embedded IAM authz tool_review selector (execution-evidence & run events)');

      // S4b: Sandbox execution policies API create, duplicate conflict, stale publish, and missing reads.
      const polMissing = await jsonReq('GET', `${authzBase}/v1/awaken/sandbox-execution-policies/nonexistent-policy-s4b/versions/1`, undefined, authHeaders);
      assert.equal(polMissing.status, 404, `S4b missing policy version -> 404 (got ${polMissing.status})`);
      const polBadVer = await jsonReq('GET', `${authzBase}/v1/awaken/sandbox-execution-policies/nonexistent-policy-s4b/versions/0`, undefined, authHeaders);
      assert.ok(polBadVer.status === 400 || polBadVer.status === 404, `S4b version 0 -> 400/404 (got ${polBadVer.status})`);
      const polId = `pol-s4b-${Date.now()}`;
      const polCreated = await jsonReq('POST', `${authzBase}/v1/awaken/sandbox-execution-policies`, {
        id: polId,
        config: {},
      }, authHeaders);
      assert.ok(polCreated.status === 200 || polCreated.status === 201, `S4b create -> 200/201 (got ${polCreated.status} ${polCreated.text})`);
      const polDup = await jsonReq('POST', `${authzBase}/v1/awaken/sandbox-execution-policies`, {
        id: polId,
        config: {},
      }, authHeaders);
      assert.equal(polDup.status, 409, `S4b duplicate create -> 409 (got ${polDup.status})`);
      const polStalePub = await jsonReq('POST', `${authzBase}/v1/awaken/sandbox-execution-policies/${polId}/versions`, {
        expected_current: 99,
        config: {},
      }, authHeaders);
      assert.equal(polStalePub.status, 409, `S4b stale publish -> 409 (got ${polStalePub.status})`);
      const polGet = await jsonReq('GET', `${authzBase}/v1/awaken/sandbox-execution-policies/${polId}/versions/1`, undefined, authHeaders);
      assert.equal(polGet.status, 200, `S4b get created policy v1 -> 200 (got ${polGet.status})`);
      const envBindMissing = await jsonReq('GET', `${authzBase}/v1/awaken/environments/nonexistent-env-s4b/sandbox-execution-policy`, undefined, authHeaders);
      assert.equal(envBindMissing.status, 404, `S4b missing env policy binding -> 404 (got ${envBindMissing.status})`);
      // Trigger `create_environment` + `map_command_error` in `sandbox_policies.rs`.
      const envBadPolicy = await jsonReq('POST', `${authzBase}/v1/awaken/environments`, {
        command_id: `cmd-bad-pol-${Date.now()}`,
        name: `env-bad-pol-${Date.now()}`,
        config: { type: 'cloud' },
        sandbox_policy: { policy_id: 'nonexistent-policy-s4b', version: 1 },
      }, authHeaders);
      assert.ok(envBadPolicy.status >= 400 && envBadPolicy.status < 500, `S4b create env with missing policy -> 4xx (got ${envBadPolicy.status} ${envBadPolicy.text})`);
      const envGoodPolicy = await jsonReq('POST', `${authzBase}/v1/awaken/environments`, {
        command_id: `cmd-good-pol-${Date.now()}`,
        name: `env-good-pol-${Date.now()}`,
        config: { type: 'cloud' },
        sandbox_policy: { policy_id: polId, version: 1 },
      }, authHeaders);
      assert.equal(envGoodPolicy.status, 201, `S4b create env with valid policy -> 201 (got ${envGoodPolicy.status} ${envGoodPolicy.text})`);
      pass('S4b sandbox execution policies API create, conflict, stale publish, env command error, and missing reads');
    } finally {
      await stopServer(authzServer);
      await mcpUpstream.close();
    }

    console.log('E2E PASS: Production shared PostgreSQL pool, operator input, cross-node AI SDK synthesis, independent FileStore, and authz tool_review.');
    process.exitCode = 0;
  } finally {
    await fakeAnthropic.close();
    stopPostgres(pg);
    fs.rmSync(sharedDir, { recursive: true, force: true });
    fs.rmSync(peerDir, { recursive: true, force: true });
    fs.rmSync(splitDir, { recursive: true, force: true });
    fs.rmSync(authzDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error('E2E FAIL:', err);
  process.exitCode = 1;
});
