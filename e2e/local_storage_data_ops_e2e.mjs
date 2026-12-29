// Real-process end-to-end verification for ADR-0109 local storage lifecycle and
// three-flow intersection failure modes:
//   1. Control x Business: `awaken doctor --config` fail-closed decision matrix
//      (empty local checkpoint dir, false+dir conflict, S3+local mutex, tier
//      incompatibility for docker/namespace, layout v1/v2 conflict & ambiguity).
//   2. Layout v1 authoring -> `awaken data status` -> `data_layout=v2` conflict
//      refusal -> `awaken data migrate-layout` (including multi-DB shared ledger
//      consolidation) -> Layout v2 verification.
//   3. Data x Business: local `FsCheckpointStore` (`sandbox_checkpoint_local = true`)
//      real `checkpoint_and_release` Session put/get, 1-byte payload tamper
//      fail-closed (BLAKE3 digest rejection), retired sidecar & missing payload
//      fail-closed, FM8 real `.{effect}.{pid}.{seq}.tmp` sweep on both `open()`
//      and `prune`, plus FM1 running-instance `prune` zero-deletion lock guard.
//   4. Control x Data x Business: concurrent live session writes during
//      `archive --online` / `export --online`, restored `PRAGMA integrity_check`,
//      offline `prune`, and physical `archive` / `restore`.
//   5. Data x Control: portable logical `export` / `import` across SQLite,
//      PostgreSQL (`--database-url-file` and `--config`), adversarial dialect
//      mutations proving zero dirty rows on rollback, and real disposable MinIO
//      `PostgresObject` (PG + S3) <-> SQLite round-trip.
//   6. Business x Data: `created_at_known = 0` legacy catalog row V2 time-filter
//      fail-closed (503 with time filter, 200 without) on both PostgreSQL and SQLite.
//
// Run: (from e2e/)  node local_storage_data_ops_e2e.mjs

import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import Anthropic from '@anthropic-ai/sdk';
import { startFakeAnthropic } from './fixtures/fake_anthropic_fixture.mjs';
import {
  availablePort,
  cleanupFixtureTree,
  ensureProductionBuilt,
  managedFileUploadForm,
  pass,
  provisionProviderTestModel,
  spawnProduction,
  stopServer,
  waitForPort,
  waitForSessionEventReceipt,
  waitForValue,
} from './harness.mjs';
import { withoutAmbientProviderKeys } from './process_environment.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const BETAS = ['managed-agents-2026-04-01'];
const MEMORY_BETA = 'agent-memory-2026-07-22';
const SEAL_KEY = '00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff'; // awaken-allow(secret): deterministic local test fixture
const FAKE_KEY = 'sk-local-storage-e2e-fake'; // awaken-allow(secret): deterministic local test fixture
const MODEL = 'claude-local-storage-e2e';
const CHECKPOINT_FORMAT = 'awaken-fs-tar-v1';
const MINIO_IMAGE = process.env.AWAKEN_CI_OBJECT_IMAGE ?? 'awaken-ci-minio:release-2024-12-18-88182336ab57';
const MC_IMAGE = process.env.AWAKEN_CI_OBJECT_CLIENT_IMAGE ?? 'awaken-ci-mc:release-2024-11-21-0312010a9d0a';

function readIdentityFile(dataDir, filename) {
  const v2Path = path.join(dataDir, 'identity', filename);
  const filePath = fs.existsSync(v2Path) ? v2Path : path.join(dataDir, filename);
  return fs.readFileSync(filePath, 'utf8').trim();
}

function runAwaken(bin, home, args, extraEnv = {}) {
  return spawnSync(bin, args, {
    env: withoutAmbientProviderKeys({ ...process.env, HOME: home, ...extraEnv }),
    encoding: 'utf8',
    timeout: 120_000,
    maxBuffer: 32 * 1024 * 1024,
  });
}

function assertOk(result, label) {
  assert.equal(
    result.status,
    0,
    `${label} failed (status=${result.status}):\nstdout=${result.stdout}\nstderr=${result.stderr}`,
  );
  return result;
}

function assertErr(result, pattern, label) {
  assert.notEqual(result.status, 0, `${label} unexpectedly succeeded: ${result.stdout}`);
  const combined = `${result.stdout}\n${result.stderr}`;
  assert.match(combined, pattern, `${label} output did not match ${pattern}: ${combined}`);
}

function docker(...args) {
  return execFileSync('docker', args, { cwd: ROOT, encoding: 'utf8' }).trim();
}

function dockerImageExists(image) {
  const res = spawnSync('docker', ['image', 'inspect', image], { stdio: 'ignore' });
  return res.status === 0;
}

async function startPostgres() {
  const container = `awaken-local-storage-pg-${process.pid}-${Date.now()}`;
  docker(
    'run', '-d', '--name', container,
    '-e', 'POSTGRES_PASSWORD=test',
    '-e', 'POSTGRES_DB=awaken_url',
    '-p', '127.0.0.1::5432',
    '--health-cmd=psql -h 127.0.0.1 -U postgres -d awaken_url -c "SELECT 1" >/dev/null',
    '--health-interval=1s', '--health-timeout=2s', '--health-retries=30',
    'postgres:16-alpine',
  );
  await waitForValue(
    () => docker('inspect', '--format', '{{.State.Health.Status}}', container),
    (health) => health === 'healthy',
    'disposable Postgres to become healthy',
    { timeoutMs: 60_000, pollMs: 250 },
  );
  for (const db of ['awaken_cfg', 'awaken_sm', 'awaken_adv', 'awaken_obj']) {
    docker('exec', container, 'psql', '-h', '127.0.0.1', '-U', 'postgres', '-d', 'awaken_url', '-c', `CREATE DATABASE ${db}`);
  }
  const mapping = docker('port', container, '5432/tcp').split('\n')[0];
  const hostPort = mapping.slice(mapping.lastIndexOf(':') + 1);
  return {
    container,
    hostPort,
    urlPrimary: `postgres://postgres:test@127.0.0.1:${hostPort}/awaken_url`,
    urlSecondary: `postgres://postgres:test@127.0.0.1:${hostPort}/awaken_cfg`,
    urlSelfManaged: `postgres://postgres:test@127.0.0.1:${hostPort}/awaken_sm`,
    urlAdversarial: `postgres://postgres:test@127.0.0.1:${hostPort}/awaken_adv`,
    urlObject: `postgres://postgres:test@127.0.0.1:${hostPort}/awaken_obj`,
  };
}

function stopContainer(name) {
  if (!name) return;
  try {
    docker('rm', '-f', name);
  } catch {
    // best-effort cleanup
  }
}

function ensureObjectStoreImage(component, tag, hasEnvOverride) {
  if (dockerImageExists(tag)) {
    return true;
  }
  if (hasEnvOverride) {
    return false;
  }
  const fixtureDir = path.join(ROOT, 'scripts', 'ci', 'fixtures', 'object-store');
  const recipe = path.join(fixtureDir, `${component}.Dockerfile`);
  if (!fs.existsSync(recipe)) {
    return false;
  }
  console.log(`-> building missing ${tag} from ${path.relative(ROOT, recipe)}`);
  const built = spawnSync(
    'docker',
    ['build', '--quiet', '--network', 'host', '--tag', tag, '--file', recipe, fixtureDir],
    { cwd: ROOT, encoding: 'utf8', timeout: 600_000 },
  );
  if (built.status !== 0) {
    console.error(`failed to build ${tag} from ${recipe}: ${built.stderr || built.stdout}`);
    return false;
  }
  return dockerImageExists(tag);
}

async function startMinio() {
  const requireMinio = process.env.AWAKEN_E2E_REQUIRE_MINIO === '1';
  const hasMinio = dockerImageExists(MINIO_IMAGE)
    || (requireMinio && ensureObjectStoreImage('minio', MINIO_IMAGE, Boolean(process.env.AWAKEN_CI_OBJECT_IMAGE)));
  const hasMc = dockerImageExists(MC_IMAGE)
    || (requireMinio && ensureObjectStoreImage('mc', MC_IMAGE, Boolean(process.env.AWAKEN_CI_OBJECT_CLIENT_IMAGE)));
  if (!hasMinio || !hasMc) {
    const missing = [
      ...(!hasMinio ? [MINIO_IMAGE] : []),
      ...(!hasMc ? [MC_IMAGE] : []),
    ];
    if (requireMinio) {
      throw new Error(
        `Missing required MinIO E2E image(s) under AWAKEN_E2E_REQUIRE_MINIO=1: ${missing.join(', ')}. ` +
        `Build them from scripts/ci/fixtures/object-store/{minio,mc}.Dockerfile or set AWAKEN_CI_OBJECT_IMAGE / AWAKEN_CI_OBJECT_CLIENT_IMAGE.`,
      );
    }
    return null;
  }
  const container = `awaken-local-storage-minio-${process.pid}-${Date.now()}`;
  const minioUser = 'minioadmin';
  const minioPass = 'minioadmin'; // awaken-allow(secret): disposable local MinIO fixture
  docker(
    'run', '-d', '--name', container,
    '--tmpfs', '/data:rw,nosuid,nodev,noexec,size=512m',
    '-e', `MINIO_ROOT_USER=${minioUser}`,
    '-e', `MINIO_ROOT_PASSWORD=${minioPass}`,
    '-p', '127.0.0.1::9000',
    MINIO_IMAGE, 'server', '/data', '--address', ':9000',
  );
  const mapping = docker('port', container, '9000/tcp').split('\n')[0];
  const hostPort = mapping.slice(mapping.lastIndexOf(':') + 1);
  await waitForValue(
    () => {
      const res = spawnSync(
        'docker',
        [
          'run', '--rm', '--network', `container:${container}`, '--entrypoint', '/bin/sh',
          MC_IMAGE, '-c',
          `mc alias set local http://127.0.0.1:9000 ${minioUser} ${minioPass} >/dev/null && mc ready local >/dev/null && mc mb --ignore-existing local/awaken-blobs >/dev/null`,
        ],
        { encoding: 'utf8' },
      );
      return res.status === 0;
    },
    (ready) => ready === true,
    'disposable MinIO bucket awaken-blobs to become ready',
    { timeoutMs: 45_000, pollMs: 500 },
  );
  return {
    container,
    endpoint: `http://127.0.0.1:${hostPort}`,
    bucket: 'awaken-blobs',
    region: 'us-east-1',
    env: {
      AWS_ACCESS_KEY_ID: minioUser,
      AWS_SECRET_ACCESS_KEY: minioPass, // awaken-allow(secret): disposable local MinIO fixture
      AWS_ALLOW_HTTP: 'true',
      AWS_CONDITIONAL_PUT: 'etag',
    },
  };
}

function sqliteQuery(dbPath, sql) {
  const script = `
import json, sqlite3, sys
conn = sqlite3.connect(sys.argv[1], timeout=10.0)
try:
    cur = conn.execute(sys.argv[2])
    rows = cur.fetchall()
    conn.commit()
    print(json.dumps(rows))
finally:
    conn.close()
`;
  return JSON.parse(execFileSync('python3', ['-c', script, dbPath, sql], { encoding: 'utf8' }));
}

function pgQuery(pgContainer, dbName, sql) {
  return docker('exec', pgContainer, 'psql', '-U', 'postgres', '-d', dbName, '-tAc', sql);
}

async function jsonReq(baseUrl, method, route, body, extraHeaders = {}) {
  const res = await fetch(`${baseUrl}${route}`, {
    method,
    headers: {
      ...(body === undefined ? {} : { 'content-type': 'application/json' }),
      ...extraHeaders,
    },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await res.text();
  let parsed = text;
  try { parsed = JSON.parse(text); } catch {}
  return { status: res.status, body: parsed };
}

function buildZip(outputPath, entries) {
  const script = `
import json, sys, zipfile
out = sys.argv[1]
entries = json.loads(sys.argv[2])
with zipfile.ZipFile(out, "w", compression=zipfile.ZIP_DEFLATED) as zf:
    for name, content in entries:
        zf.writestr(name, content)
`;
  execFileSync('python3', ['-c', script, outputPath, JSON.stringify(entries)], { encoding: 'utf8' });
}

function mutateZip(srcPath, dstPath, mutatorPy) {
  execFileSync('python3', ['-c', mutatorPy, srcPath, dstPath], { encoding: 'utf8' });
}

async function exerciseSessionPaginationMatrix(baseUrl, seeded, label, unknownTimeHooks = null) {
  const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: baseUrl, maxRetries: 0 });
  const s1 = await client.beta.sessions.create({
    agent: seeded.agentId,
    environment_id: seeded.envId,
    title: `${label}-pg-1`,
    resources: [{ type: 'memory_store', memory_store_id: seeded.memStoreId, access: 'read_write' }],
    betas: [...BETAS, MEMORY_BETA],
  });
  const s2 = await client.beta.sessions.create({
    agent: seeded.agentId,
    environment_id: seeded.envId,
    title: `${label}-pg-2`,
    betas: BETAS,
  });
  const s3 = await client.beta.sessions.create({
    agent: seeded.agentId,
    environment_id: seeded.envId,
    title: `${label}-pg-3`,
    betas: BETAS,
  });
  const s2Final = await waitForValue(
    async () => (await client.beta.sessions.retrieve(s2.id, { betas: BETAS })).status,
    (st) => st === 'idle',
    `${s2.id} to settle to idle before archiving`,
    { timeoutMs: 20_000, pollMs: 100 },
  );
  assert.equal(s2Final, 'idle');
  await client.beta.sessions.archive(s2.id, { betas: BETAS });

  // 1. Desc pagination: first page -> next_page (after) -> prev_page (before)
  const p1 = await client.beta.sessions.list({ limit: 1, order: 'desc', betas: BETAS });
  assert.equal(p1.data.length, 1);
  assert.ok(p1.next_page, 'desc p1 has next_page');
  const p2 = await client.beta.sessions.list({ limit: 1, order: 'desc', page: p1.next_page, betas: BETAS });
  assert.equal(p2.data.length, 1);
  assert.notEqual(p2.data[0].id, p1.data[0].id);
  assert.ok(p2.prev_page, 'desc p2 has prev_page');
  const pPrevDesc = await client.beta.sessions.list({ limit: 1, order: 'desc', page: p2.prev_page, betas: BETAS });
  assert.equal(pPrevDesc.data[0].id, p1.data[0].id);

  // 2. Asc pagination: first page -> next_page (after) -> prev_page (before)
  const asc1 = await client.beta.sessions.list({ limit: 1, order: 'asc', betas: BETAS });
  assert.equal(asc1.data.length, 1);
  assert.ok(asc1.next_page, 'asc p1 has next_page');
  const asc2 = await client.beta.sessions.list({ limit: 1, order: 'asc', page: asc1.next_page, betas: BETAS });
  assert.equal(asc2.data.length, 1);
  assert.ok(asc2.prev_page, 'asc p2 has prev_page');
  const ascPrev = await client.beta.sessions.list({ limit: 1, order: 'asc', page: asc2.prev_page, betas: BETAS });
  assert.equal(ascPrev.data[0].id, asc1.data[0].id);

  // 3. All filter dimensions: agent_id + agent_version, memory_store_id, deployment_id, statuses, include_archived
  const byAgent = await client.beta.sessions.list({
    agent_id: seeded.agentId,
    agent_version: 1,
    betas: BETAS,
  });
  assert.ok(byAgent.data.length >= 2);
  const byMem = await client.beta.sessions.list({
    memory_store_id: seeded.memStoreId,
    betas: BETAS,
  });
  assert.ok(byMem.data.some((s) => s.id === s1.id));
  const byDep = await client.beta.sessions.list({
    deployment_id: 'depl_nonexistent',
    betas: BETAS,
  });
  assert.equal(byDep.data.length, 0);
  const byStatus = await client.beta.sessions.list({
    statuses: ['idle', 'terminated'],
    include_archived: true,
    betas: BETAS,
  });
  assert.ok(byStatus.data.some((s) => s.id === s2.id), 'archived session visible with include_archived=true');

  // 4. All 4 time predicates (gt, gte, lt, lte) including sub-ms RFC3339 timestamps
  const byTime = await client.beta.sessions.list({
    'created_at[gt]': '2020-01-01T00:00:00.000123Z',
    'created_at[gte]': '2020-01-01T00:00:00.000456Z',
    'created_at[lt]': '2099-01-01T00:00:00.000789Z',
    'created_at[lte]': '2099-01-01T00:00:00.000999Z',
    limit: 2,
    betas: BETAS,
  });
  assert.ok(byTime.data.length >= 1);

  // HistoryTimeVersion::V2 time-filtered query (`require_known_created_time = true`)
  const v2Time = await client.beta.sessions.list(
    {
      'created_at[gte]': '2020-01-01T00:00:00Z',
      'created_at[lte]': '2099-01-01T00:00:00Z',
      limit: 2,
      betas: BETAS,
    },
    { headers: { 'x-awaken-session-time-version': '2' } },
  );
  assert.ok(v2Time.data.length >= 1, `HistoryTimeVersion::V2 time-filtered list on ${label}`);

  // Intersection 4 (Business x Data): legacy `created_at_known = 0` row must fail closed
  // with 503 for V2 time-filtered queries, while unfiltered V2 queries still succeed.
  if (unknownTimeHooks) {
    unknownTimeHooks.setUnknown(s3.id);
    try {
      const v2Blocked = await jsonReq(
        baseUrl,
        'GET',
        '/v1/sessions?created_at[gte]=2020-01-01T00:00:00Z',
        undefined,
        {
          'anthropic-beta': BETAS.join(','),
          'x-api-key': 'e2e-dummy',
          'x-awaken-session-time-version': '2',
        },
      );
      assert.equal(
        v2Blocked.status,
        503,
        `V2 time-filtered list with created_at_known=0 on ${label} must fail closed with 503: ${JSON.stringify(v2Blocked)}`,
      );
      const v2Unfiltered = await jsonReq(
        baseUrl,
        'GET',
        '/v1/sessions',
        undefined,
        {
          'anthropic-beta': BETAS.join(','),
          'x-api-key': 'e2e-dummy',
          'x-awaken-session-time-version': '2',
        },
      );
      assert.equal(
        v2Unfiltered.status,
        200,
        `V2 unfiltered list with created_at_known=0 on ${label} must still succeed: ${JSON.stringify(v2Unfiltered)}`,
      );
    } finally {
      unknownTimeHooks.restoreKnown(s3.id);
    }
    pass(`V2 unknown historical timestamp fail-closed (503/200) verified on ${label}`);
  }

  // Empty result with inverted time bounds
  const emptyTime = await client.beta.sessions.list({
    'created_at[gt]': '2099-01-01T00:00:00.000789Z',
    'created_at[lt]': '2020-01-01T00:00:00.000123Z',
    betas: BETAS,
  });
  assert.equal(emptyTime.data.length, 0);

  for (const s of [s1, s2, s3]) {
    await client.beta.sessions.delete(s.id, { betas: BETAS });
  }
  pass(`full Session catalog pagination & filter matrix verified on ${label}`);
}

function findFiles(root, predicate) {
  const out = [];
  if (!fs.existsSync(root)) return out;
  const stack = [root];
  while (stack.length > 0) {
    const dir = stack.pop();
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) stack.push(full);
      else if (predicate(full, entry.name)) out.push(full);
    }
  }
  return out;
}

async function seedInstallationData(baseUrl, upstream, workspace) {
  const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: baseUrl });

  await provisionProviderTestModel(baseUrl, workspace, {
    id: `local-storage-${process.pid}`,
    provider_id: 'anthropic',
    model_id: MODEL,
    dialect: 'anthropic_messages',
    base_url: `${upstream.url}/v1/`,
    timeout_secs: 30,
    secret: FAKE_KEY,
  }, 'local-storage-profile');

  const agent = await client.beta.agents.create({
    name: 'local-storage-agent',
    description: 'Agent persisted across Layout v1->v2, archive, and portable transfer',
    model: { id: MODEL },
    tools: [{
      type: 'agent_toolset_20260401',
      default_config: { enabled: true, permission_policy: { type: 'always_allow' } },
    }],
    betas: BETAS,
  });
  assert.ok(agent.id);

  const env = await client.beta.environments.create({
    name: 'local-storage-env',
    config: { type: 'cloud' },
    betas: BETAS,
  });
  const session = await client.beta.sessions.create({
    agent: agent.id,
    environment_id: env.id,
    title: 'Local Storage Session',
    metadata: { suite: 'local-storage' },
    betas: BETAS,
  });
  const send = await client.beta.sessions.events.send(session.id, {
    events: [{ type: 'user.message', content: [{ type: 'text', text: 'Persist this reply for local storage verification.' }] }],
    betas: BETAS,
  });
  await waitForSessionEventReceipt(
    client,
    session.id,
    send.data[0].id,
    BETAS,
    ({ delta }) => delta.some((ev) => ev.type === 'agent.message')
      && delta.some((ev) => ev.type === 'session.status_idle'),
    'seeded session run to settle',
    { timeoutMs: 60_000 },
  );

  // File upload
  const fileForm = managedFileUploadForm('hello-portable-blob-bytes', 'portable.txt');
  const fileRes = await fetch(`${baseUrl}/v1/files`, { method: 'POST', body: fileForm });
  assert.equal(fileRes.status, 200, `file upload: ${fileRes.status}`);
  const file = await fileRes.json();

  // Skill upload
  const skillForm = new FormData();
  skillForm.append('display_name', 'Portable Skill');
  skillForm.append(
    'files[]',
    new Blob(['---\nname: portable\ndescription: portable test skill\n---\nHello portable skill\n'], { type: 'text/markdown' }),
    'portable/SKILL.md',
  );
  const skillRes = await fetch(`${baseUrl}/v1/skills`, { method: 'POST', body: skillForm });
  assert.equal(skillRes.status, 200, `skill upload: ${skillRes.status}`);
  const skill = await skillRes.json();

  // Memory store + memory
  const memStore = await jsonReq(baseUrl, 'POST', '/v1/memory_stores', {
    name: 'Portable Memory Store',
  }, { 'anthropic-beta': MEMORY_BETA });
  assert.equal(memStore.status, 200, `memory store: ${JSON.stringify(memStore.body)}`);
  const mem = await jsonReq(
    baseUrl,
    'POST',
    `/v1/memory_stores/${memStore.body.id}/memories`,
    { path: '/notes.md', content: 'remember portable transfer' },
    { 'anthropic-beta': MEMORY_BETA },
  );
  assert.equal(mem.status, 200, `memory create: ${JSON.stringify(mem.body)}`);

  // Vault + credential
  const vault = await client.beta.vaults.create({ display_name: 'Portable Vault', betas: BETAS });
  const cred = await client.beta.vaults.credentials.create(vault.id, {
    display_name: 'Portable Bearer',
    auth: { type: 'static_bearer', token: 'tok-portable-secret', mcp_server_url: 'https://mcp.example.test' }, // awaken-allow(secret):
    betas: BETAS,
  });

  // UserProfile (`@anthropic-ai/sdk@0.132.1` beta surface)
  const profile = await client.beta.userProfiles.create({
    external_id: 'ext-portable-1',
    name: 'Portable Profile',
    access_type: 'passthrough',
    metadata: { tier: 'portable' },
  });

  return {
    agentId: agent.id,
    envId: env.id,
    sessionId: session.id,
    fileId: file.id,
    skillId: skill.id,
    memStoreId: memStore.body.id,
    vaultId: vault.id,
    credId: cred.id,
    profileId: profile.id,
  };
}

async function verifySeededData(baseUrl, seeded, label, { checkEvents = true, resourcesDbPath = null } = {}) {
  const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: baseUrl });
  const gotAgent = await client.beta.agents.retrieve(seeded.agentId, { betas: BETAS });
  assert.equal(gotAgent.name, 'local-storage-agent', `${label}: agent`);
  const gotSession = await client.beta.sessions.retrieve(seeded.sessionId, { betas: BETAS });
  assert.equal(gotSession.title, 'Local Storage Session', `${label}: session`);
  if (checkEvents) {
    const events = [];
    for await (const ev of client.beta.sessions.events.list(seeded.sessionId, { betas: BETAS })) events.push(ev);
    assert.ok(events.some((ev) => ev.type === 'agent.message'), `${label}: session events`);
  }
  const gotFile = await client.files.retrieveMetadata(seeded.fileId);
  assert.equal(gotFile.filename, 'portable.txt', `${label}: file`);
  if (resourcesDbPath) {
    const blobRows = sqliteQuery(resourcesDbPath, 'SELECT CAST(bytes AS TEXT) FROM file_store_blob');
    assert.ok(
      blobRows.some((row) => row[0] === 'hello-portable-blob-bytes'),
      `${label}: file_store_blob must preserve exact file bytes; got ${JSON.stringify(blobRows)}`,
    );
  }
  const gotSkill = await client.skills.retrieve(seeded.skillId);
  assert.equal(gotSkill.display_name, 'Portable Skill', `${label}: skill`);
  const gotMem = await jsonReq(
    baseUrl,
    'GET',
    `/v1/memory_stores/${seeded.memStoreId}`,
    undefined,
    { 'anthropic-beta': MEMORY_BETA },
  );
  assert.equal(gotMem.status, 200, `${label}: memory store`);
  const gotVault = await client.beta.vaults.retrieve(seeded.vaultId, { betas: BETAS });
  assert.equal(gotVault.display_name, 'Portable Vault', `${label}: vault`);
  const gotCred = await client.beta.vaults.credentials.retrieve(seeded.credId, {
    vault_id: seeded.vaultId,
    betas: BETAS,
  });
  assert.equal(gotCred.display_name, 'Portable Bearer', `${label}: credential`);
  const gotProfile = await client.beta.userProfiles.retrieve(seeded.profileId);
  assert.equal(gotProfile.name, 'Portable Profile', `${label}: user profile`);
  pass(`verified full persisted data integrity after ${label}`);
}

async function createCheckpointedSession(baseUrl, agentId, cpEnvId, title, checkpointDir, sessionsDbPath) {
  const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: baseUrl });
  const session = await client.beta.sessions.create({
    agent: agentId,
    environment_id: cpEnvId,
    title,
    betas: BETAS,
  });
  const turn1 = await client.beta.sessions.events.send(session.id, {
    events: [{ type: 'user.message', content: [{ type: 'text', text: `Turn 1 for ${title}` }] }],
    betas: BETAS,
  });
  await waitForSessionEventReceipt(
    client,
    session.id,
    turn1.data[0].id,
    BETAS,
    ({ delta }) => delta.some((ev) => ev.type === 'session.status_idle'),
    `${title} turn 1 idle`,
    { timeoutMs: 60_000 },
  );
  const escapedId = session.id.replaceAll("'", "''");
  const observedEnv = await waitForValue(
    () => {
      const rows = sqliteQuery(
        sessionsDbPath,
        `SELECT aggregate_json FROM managed_session WHERE session_id = '${escapedId}'`,
      );
      if (!rows.length) return { found: false };
      const parsed = JSON.parse(rows[0][0]);
      const env = parsed?.aggregate?.environment ?? parsed?.environment ?? null;
      return {
        phase: env?.phase ?? null,
        checkpointId: env?.checkpoint?.id ?? null,
        keys: Object.keys(parsed ?? {}),
        env,
      };
    },
    (obs) => obs.phase === 'hibernated' && typeof obs.checkpointId === 'string' && obs.checkpointId.startsWith('v1/scopes/'),
    `${title} session to reach hibernated phase with local checkpoint`,
    { timeoutMs: 90_000, pollMs: 250 },
  );
  const checkpointId = observedEnv.checkpointId;
  const dataPath = path.join(checkpointDir, ...checkpointId.split('/'));
  const metaPath = `${dataPath}.meta.json`;
  assert.ok(fs.existsSync(dataPath) && fs.existsSync(metaPath), `checkpoint files exist for ${checkpointId}`);
  return { client, session, checkpointId, metaPath, dataPath };
}

async function main() {
  const bin = ensureProductionBuilt();
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-local-data-ops-'));
  const home = path.join(root, 'home');
  fs.mkdirSync(home, { recursive: true });
  const upstream = await startFakeAnthropic(FAKE_KEY, { models: [MODEL] });
  let pg = null;
  let minio = null;
  let server = null;

  try {
    // ── 1. CLI argument parsing & Intersection 1 (Control x Business) matrix ──
    assertOk(runAwaken(bin, home, ['data', '--help']), 'data --help');
    assertErr(runAwaken(bin, home, ['data']), /status, archive, restore, prune, migrate-layout, export, import/u, 'data missing subcommand');
    assertErr(runAwaken(bin, home, ['data', 'bogus']), /unknown data subcommand/u, 'data unknown subcommand');
    assertErr(runAwaken(bin, home, ['data', 'status', '--bogus']), /unexpected data status argument/u, 'status bad flag');
    assertErr(runAwaken(bin, home, ['data', 'archive']), /requires --output/u, 'archive missing output');
    assertErr(runAwaken(bin, home, ['data', 'archive', '--bogus']), /unexpected data archive argument/u, 'archive bad flag');
    assertErr(runAwaken(bin, home, ['data', 'restore']), /requires --input/u, 'restore missing input');
    assertErr(runAwaken(bin, home, ['data', 'restore', '--input=x']), /requires --data-dir/u, 'restore missing data-dir');
    assertErr(runAwaken(bin, home, ['data', 'restore', '--bogus']), /unexpected data restore argument/u, 'restore bad flag');
    assertErr(runAwaken(bin, home, ['data', 'prune', '--older-than-days=abc']), /non-negative integer/u, 'prune bad days');
    assertErr(runAwaken(bin, home, ['data', 'prune', '--bogus']), /unexpected data prune argument/u, 'prune bad flag');
    assertErr(runAwaken(bin, home, ['data', 'migrate-layout', '--bogus']), /unexpected data migrate-layout argument/u, 'migrate bad flag');
    assertErr(runAwaken(bin, home, ['data', 'export']), /requires --output/u, 'export missing output');
    assertErr(runAwaken(bin, home, ['data', 'export', '--output=x.zip', '--database-url-file=u', '--data-dir=d']), /cannot combine/u, 'export conflict');
    assertErr(runAwaken(bin, home, ['data', 'export', '--bogus']), /unexpected data export argument/u, 'export bad flag');
    assertErr(runAwaken(bin, home, ['data', 'import']), /requires --input/u, 'import missing input');
    assertErr(runAwaken(bin, home, ['data', 'import', '--input=x.zip']), /requires exactly one target/u, 'import missing target');
    assertErr(runAwaken(bin, home, ['data', 'import', '--input=x.zip', '--data-dir=d', '--database-url-file=u']), /only one of/u, 'import conflicting target');
    assertErr(runAwaken(bin, home, ['data', 'import', '--bogus']), /unexpected data import argument/u, 'import bad flag');
    for (const badArgs of [
      ['data', 'status', '--config'],
      ['data', 'status', '--data-dir'],
      ['data', 'archive', '--config'],
      ['data', 'archive', '--data-dir'],
      ['data', 'archive', '--output'],
      ['data', 'restore', '--input'],
      ['data', 'restore', '--data-dir'],
      ['data', 'prune', '--config'],
      ['data', 'prune', '--data-dir'],
      ['data', 'prune', '--older-than-days'],
      ['data', 'migrate-layout', '--config'],
      ['data', 'migrate-layout', '--data-dir'],
      ['data', 'export', '--config'],
      ['data', 'export', '--data-dir'],
      ['data', 'export', '--database-url-file'],
      ['data', 'export', '--output'],
      ['data', 'import', '--config'],
      ['data', 'import', '--data-dir'],
      ['data', 'import', '--database-url-file'],
      ['data', 'import', '--input'],
    ]) {
      assertErr(runAwaken(bin, home, badArgs), /requires a/u, `missing value: ${badArgs.join(' ')}`);
    }

    // `data_layout.rs` manifest parse / resolve / ambiguity edge cases
    const v1ManifestDir = path.join(root, 'layout-v1-manifest');
    fs.mkdirSync(v1ManifestDir, { recursive: true });
    fs.writeFileSync(path.join(v1ManifestDir, 'layout.toml'), 'version = 1\n');
    assert.equal(
      JSON.parse(assertOk(runAwaken(bin, home, ['data', 'status', '--json', '--data-dir', v1ManifestDir]), 'explicit v1 layout.toml').stdout).layout_version,
      'v1',
    );
    const badVerDir = path.join(root, 'layout-bad-ver');
    fs.mkdirSync(badVerDir, { recursive: true });
    fs.writeFileSync(path.join(badVerDir, 'layout.toml'), 'version = 99\n');
    assertErr(runAwaken(bin, home, ['data', 'status', '--data-dir', badVerDir]), /unsupported.*layout|version/iu, 'unsupported layout version');
    const badTomlDir = path.join(root, 'layout-bad-toml');
    fs.mkdirSync(badTomlDir, { recursive: true });
    fs.writeFileSync(path.join(badTomlDir, 'layout.toml'), 'not valid toml ===\n');
    assertErr(runAwaken(bin, home, ['data', 'status', '--data-dir', badTomlDir]), /parse|layout\.toml|invalid/iu, 'malformed layout.toml');
    const ambiguousDir = path.join(root, 'layout-ambiguous');
    fs.mkdirSync(path.join(ambiguousDir, 'state'), { recursive: true });
    fs.writeFileSync(path.join(ambiguousDir, 'sessions.db'), '');
    assertErr(runAwaken(bin, home, ['data', 'status', '--data-dir', ambiguousDir]), /ambiguous local data directory/u, 'ambiguous v1+v2 directory');
    const v2OnlyDir = path.join(root, 'layout-v2-manifest');
    fs.mkdirSync(v2OnlyDir, { recursive: true });
    fs.writeFileSync(path.join(v2OnlyDir, 'layout.toml'), 'version = 2\n');

    const emptyUrlFile = path.join(root, 'empty.url');
    fs.writeFileSync(emptyUrlFile, '   \n');
    assertErr(runAwaken(bin, home, ['data', 'export', '--database-url-file', emptyUrlFile, '--output', path.join(root, 'unused.zip')]), /empty/u, 'empty url file');
    const badSchemeUrlFile = path.join(root, 'bad-scheme.url');
    fs.writeFileSync(badSchemeUrlFile, 'mysql://user:pass@localhost/db\n');
    assertErr(runAwaken(bin, home, ['data', 'export', '--database-url-file', badSchemeUrlFile, '--output', path.join(root, 'unused.zip')]), /postgres:\/\//u, 'bad scheme url file');
    pass('awaken data CLI parser, layout manifest, & URL-file error boundaries verified');

    // Intersection 1 (Control x Business): `awaken doctor --config` fail-closed decision table
    const cfgMatrixDir = path.join(root, 'doctor-matrix');
    fs.mkdirSync(cfgMatrixDir, { recursive: true });
    const doctorMatrix = [
      {
        name: 'empty-local-checkpoint-dir',
        toml: [
          `data_dir = ${JSON.stringify(path.join(cfgMatrixDir, 'd1'))}`,
          'sandbox_checkpoint_local_dir = ""',
        ].join('\n'),
        expect: /sandbox_checkpoint_local_dir must not be empty/u,
      },
      {
        name: 'local-false-conflicts-with-dir',
        toml: [
          `data_dir = ${JSON.stringify(path.join(cfgMatrixDir, 'd2'))}`,
          'sandbox_checkpoint_local = false',
          `sandbox_checkpoint_local_dir = ${JSON.stringify(path.join(cfgMatrixDir, 'cp'))}`,
        ].join('\n'),
        expect: /sandbox_checkpoint_local = false conflicts/u,
      },
      {
        name: 's3-and-local-mutually-exclusive',
        toml: [
          `data_dir = ${JSON.stringify(path.join(cfgMatrixDir, 'd3'))}`,
          'sandbox_tier = "local"',
          'sandbox_checkpoint_local = true',
          '[sandbox_checkpoint_s3]',
          'bucket = "cp-bucket"',
          'region = "us-east-1"',
          'prefix = "awaken/cp"',
        ].join('\n'),
        expect: /sandbox_checkpoint_s3 and sandbox_checkpoint_local are mutually exclusive/u,
      },
      {
        name: 'docker-tier-rejects-local-checkpoint',
        toml: [
          `data_dir = ${JSON.stringify(path.join(cfgMatrixDir, 'd4'))}`,
          'sandbox_tier = "docker"',
          'sandbox_checkpoint_local = true',
        ].join('\n'),
        expect: /sandbox_checkpoint_local requires the Local or Namespace Sandbox tier/u,
      },
      {
        name: 'namespace-tier-rejects-s3-checkpoint',
        toml: [
          `data_dir = ${JSON.stringify(path.join(cfgMatrixDir, 'd5'))}`,
          'sandbox_tier = "namespace"',
          '[sandbox_checkpoint_s3]',
          'bucket = "cp-bucket"',
          'region = "us-east-1"',
          'prefix = "awaken/cp"',
        ].join('\n'),
        expect: /sandbox_checkpoint_s3 currently requires the Local Sandbox tier/u,
      },
      {
        name: 'data-layout-v1-conflicts-with-v2-manifest',
        toml: [
          `data_dir = ${JSON.stringify(v2OnlyDir)}`,
          'data_layout = "v1"',
        ].join('\n'),
        expect: /data_layout=v1 conflicts with existing/u,
      },
    ];
    for (const tc of doctorMatrix) {
      const cfgPath = path.join(cfgMatrixDir, `${tc.name}.toml`);
      fs.writeFileSync(cfgPath, `${tc.toml}\n`);
      assertErr(
        runAwaken(bin, home, ['doctor', '--config', cfgPath]),
        tc.expect,
        `doctor matrix ${tc.name}`,
      );
    }
    pass('Intersection 1: awaken doctor --config fail-closed decision matrix verified');

    // ── 2. Layout v1 authoring -> shared-ledger multi-DB migrate-layout -> v2 ─
    const v1Dir = path.join(root, 'v1-install');
    const port1 = await availablePort();
    server = spawnProduction(v1Dir, port1, {
      identityMode: 'no-login',
      controlSealKey: SEAL_KEY,
      fields: { data_layout: 'v1' },
    });
    await waitForPort(port1);
    const v1Workspace = readIdentityFile(v1Dir, 'platform-workspace-id');
    const seeded = await seedInstallationData(`http://127.0.0.1:${port1}`, upstream, v1Workspace);
    await stopServer(server);
    server = null;
    assert.ok(fs.existsSync(path.join(v1Dir, 'sessions.db')), 'Layout v1 wrote flat sessions.db');
    assert.ok(fs.existsSync(path.join(v1Dir, 'catalog.db')), 'Layout v1 wrote flat catalog.db');
    assert.ok(fs.existsSync(path.join(v1Dir, 'environments.db')), 'Layout v1 wrote flat environments.db');

    // Verify multiple v1 control DBs share a migration ledger table so migration exercises
    // `is_shared_ledger_table` (`INSERT OR IGNORE`) during real consolidation (Intersection 5).
    const catLedger = sqliteQuery(path.join(v1Dir, 'catalog.db'), "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE '%migration%'");
    const envLedger = sqliteQuery(path.join(v1Dir, 'environments.db'), "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE '%migration%'");
    assert.ok(catLedger.length > 0 && envLedger.length > 0, 'v1 control DBs carry shared migration ledger tables');

    const v1StatusText = assertOk(
      runAwaken(bin, home, ['data', 'status', `--data-dir=${v1Dir}`]),
      'v1 status text',
    );
    assert.match(v1StatusText.stdout, /v1/u);
    const v1StatusJson = JSON.parse(assertOk(
      runAwaken(bin, home, ['data', 'status', '--json', '--data-dir', v1Dir]),
      'v1 status json',
    ).stdout);
    assert.equal(v1StatusJson.layout_version, 'v1');

    // Requesting data_layout="v2" against an unmigrated v1 dir must fail closed.
    const conflictCfg = path.join(root, 'v1-conflict.toml');
    fs.writeFileSync(conflictCfg, `data_dir = ${JSON.stringify(v1Dir)}\ndata_layout = "v2"\n`);
    assertErr(
      runAwaken(bin, home, ['data', 'status', `--config=${conflictCfg}`]),
      /data_layout=v2 requested for existing v1/u,
      'v1/v2 conflict fails closed',
    );

    // Export directly from Layout v1
    const v1ExportZip = path.join(root, 'from-v1-portable.zip');
    assertOk(
      runAwaken(bin, home, ['data', 'export', '--data-dir', v1Dir, '--output', v1ExportZip]),
      'portable export directly from Layout v1',
    );
    assert.ok(fs.existsSync(v1ExportZip), 'v1 portable export created');

    // Migrate Layout v1 -> Layout v2 (consolidates shared migration ledgers across control & resources)
    assertOk(
      runAwaken(bin, home, ['data', 'migrate-layout', `--data-dir=${v1Dir}`]),
      'migrate-layout v1 -> v2',
    );
    assert.ok(fs.existsSync(path.join(v1Dir, 'layout.toml')), 'layout.toml created');
    assert.ok(fs.existsSync(path.join(v1Dir, 'state', 'sessions.db')), 'state/sessions.db created');
    assert.ok(fs.existsSync(path.join(v1Dir, 'state', 'control.db')), 'state/control.db created');
    assert.ok(fs.existsSync(path.join(v1Dir, 'state', 'resources.db')), 'state/resources.db created');
    assert.ok(fs.existsSync(path.join(v1Dir, 'identity', 'platform-workspace-id')), 'identity/platform-workspace-id moved');
    assertOk(
      runAwaken(bin, home, ['data', 'migrate-layout', '--data-dir', v1Dir]),
      'migrate-layout idempotent on v2',
    );
    const v2StatusJson = JSON.parse(assertOk(
      runAwaken(bin, home, ['data', 'status', '--json', `--data-dir=${v1Dir}`]),
      'v2 status json',
    ).stdout);
    assert.equal(v2StatusJson.layout_version, 'v2');
    assertOk(runAwaken(bin, home, ['data', 'status', '--data-dir', v1Dir]), 'v2 status text');
    pass('Layout v1 -> v2 multi-DB shared-ledger migration and status verified');

    // ── 3. Intersection 2 (Data x Business): FsCheckpointStore tamper/retire/FM8/FM1 ──
    const checkpointDir = path.join(v1Dir, 'archives', 'checkpoints');
    // Plant a real `atomic_write`-format crash leftover BEFORE server boot to verify
    // `FsCheckpointStore::open()` auto-sweeps it on startup (FM8).
    const bootTmpDir = path.join(checkpointDir, 'v1', 'scopes', 'boot-sweep');
    fs.mkdirSync(bootTmpDir, { recursive: true });
    const bootStaleTmp = path.join(bootTmpDir, '.deadbeef.88888.0.tmp');
    fs.writeFileSync(bootStaleTmp, 'crash-before-startup');

    const port2 = await availablePort();
    server = spawnProduction(v1Dir, port2, {
      identityMode: 'no-login',
      controlSealKey: SEAL_KEY,
      fields: {
        data_layout: 'v2',
        sandbox_checkpoint_local: true,
      },
    });
    await waitForPort(port2);
    const base2 = `http://127.0.0.1:${port2}`;
    assert.equal(
      fs.existsSync(bootStaleTmp),
      false,
      'FM8: FsCheckpointStore::open() must auto-sweep stale atomic_write .tmp leftovers on startup',
    );
    await verifySeededData(base2, seeded, 'Layout v1->v2 migration');

    const cpPolicy = await jsonReq(base2, 'POST', '/v1/awaken/sandbox-execution-policies', {
      id: 'local-fs-cp-policy',
      config: {},
      idle_retention: {
        mode: 'checkpoint_and_release',
        checkpoint_after_secs: 1,
        retention_secs: 3600,
        max_checkpoint_bytes: 67_108_864,
        max_checkpoint_duration_secs: 60,
        checkpoint_format: CHECKPOINT_FORMAT,
      },
    });
    assert.ok(cpPolicy.status >= 200 && cpPolicy.status < 300, `create cp policy: ${cpPolicy.status} ${JSON.stringify(cpPolicy.body)}`);
    const cpClient = new Anthropic({ apiKey: 'e2e-dummy', baseURL: base2 });
    const cpEnv = await cpClient.beta.environments.create({
      name: 'local-fs-cp-env',
      config: { type: 'cloud' },
      betas: BETAS,
    });
    const bindPolicy = await jsonReq(
      base2,
      'POST',
      `/v1/awaken/environments/${cpEnv.id}/sandbox-execution-policy`,
      { policy_id: 'local-fs-cp-policy', version: 1 },
    );
    assert.equal(bindPolicy.status, 200, `bind cp policy: ${JSON.stringify(bindPolicy.body)}`);

    const v2SessionsDb = path.join(v1Dir, 'state', 'sessions.db');

    // 3a. Healthy put -> hibernated -> get resume
    const healthyCp = await createCheckpointedSession(
      base2, seeded.agentId, cpEnv.id, 'Local FsCheckpointStore Healthy Session', checkpointDir, v2SessionsDb,
    );
    const cpTurn2 = await healthyCp.client.beta.sessions.events.send(healthyCp.session.id, {
      events: [{ type: 'user.message', content: [{ type: 'text', text: 'Resume turn 2 from local FsCheckpointStore.' }] }],
      betas: BETAS,
    });
    await waitForSessionEventReceipt(
      healthyCp.client,
      healthyCp.session.id,
      cpTurn2.data[0].id,
      BETAS,
      ({ delta }) => delta.some((ev) => ev.type === 'agent.message')
        && delta.some((ev) => ev.type === 'session.status_idle'),
      'checkpoint turn 2 resumed and settled',
      { timeoutMs: 60_000 },
    );
    pass('FsCheckpointStore put + get exercised through real checkpoint_and_release Session');

    // 3b-3d. Create and hibernate 3 dedicated sessions in parallel so all three
    // reach `hibernated` in one supervisor cycle, then inject tamper / retired / missing faults.
    const [tamperCp, retiredCp, missingCp] = await Promise.all([
      createCheckpointedSession(
        base2, seeded.agentId, cpEnv.id, 'Local FsCheckpointStore Tamper Fault Session', checkpointDir, v2SessionsDb,
      ),
      createCheckpointedSession(
        base2, seeded.agentId, cpEnv.id, 'Local FsCheckpointStore Retired Fault Session', checkpointDir, v2SessionsDb,
      ),
      createCheckpointedSession(
        base2, seeded.agentId, cpEnv.id, 'Local FsCheckpointStore Missing Payload Session', checkpointDir, v2SessionsDb,
      ),
    ]);

    // 3b. Tampered checkpoint payload (flip 1 byte) must fail closed (never silently degrade)
    const originalPayload = fs.readFileSync(tamperCp.dataPath);
    const corruptedPayload = Buffer.from(originalPayload);
    corruptedPayload[0] ^= 0xff;
    fs.writeFileSync(tamperCp.dataPath, corruptedPayload);
    const tamperTurn2 = await tamperCp.client.beta.sessions.events.send(tamperCp.session.id, {
      events: [{ type: 'user.message', content: [{ type: 'text', text: 'Attempt resume on tampered checkpoint.' }] }],
      betas: BETAS,
    });
    const tamperDelta = await waitForSessionEventReceipt(
      tamperCp.client,
      tamperCp.session.id,
      tamperTurn2.data[0].id,
      BETAS,
      ({ delta }) => delta.some((ev) => ev.type === 'session.status_terminated' || ev.type === 'session.error'),
      'tampered checkpoint restore to fail closed',
      { timeoutMs: 60_000 },
    );
    assert.ok(
      tamperDelta.delta.some((ev) => ev.type === 'session.error' || ev.type === 'session.status_terminated'),
      `tampered checkpoint must emit error/terminated: ${JSON.stringify(tamperDelta.delta)}`,
    );
    assert.equal(
      tamperDelta.delta.some((ev) => ev.type === 'agent.message'),
      false,
      'tampered checkpoint must never silently degrade to an empty workspace and emit agent.message',
    );

    // 3c. Retired checkpoint sidecar (`retired: true`) must fail closed with not_found
    const retiredMeta = JSON.parse(fs.readFileSync(retiredCp.metaPath, 'utf8'));
    fs.writeFileSync(retiredCp.metaPath, JSON.stringify({ ...retiredMeta, retired: true }));
    const retiredTurn2 = await retiredCp.client.beta.sessions.events.send(retiredCp.session.id, {
      events: [{ type: 'user.message', content: [{ type: 'text', text: 'Attempt resume on retired checkpoint.' }] }],
      betas: BETAS,
    });
    const retiredDelta = await waitForSessionEventReceipt(
      retiredCp.client,
      retiredCp.session.id,
      retiredTurn2.data[0].id,
      BETAS,
      ({ delta }) => delta.some((ev) => ev.type === 'session.status_terminated' || ev.type === 'session.error'),
      'retired checkpoint restore to fail closed',
      { timeoutMs: 60_000 },
    );
    assert.equal(
      retiredDelta.delta.some((ev) => ev.type === 'agent.message'),
      false,
      'retired checkpoint must not produce agent.message',
    );

    // 3d. Missing payload with intact sidecar must fail closed with not_found
    fs.rmSync(missingCp.dataPath, { force: true });
    const missingTurn2 = await missingCp.client.beta.sessions.events.send(missingCp.session.id, {
      events: [{ type: 'user.message', content: [{ type: 'text', text: 'Attempt resume on missing checkpoint payload.' }] }],
      betas: BETAS,
    });
    const missingDelta = await waitForSessionEventReceipt(
      missingCp.client,
      missingCp.session.id,
      missingTurn2.data[0].id,
      BETAS,
      ({ delta }) => delta.some((ev) => ev.type === 'session.status_terminated' || ev.type === 'session.error'),
      'missing checkpoint payload restore to fail closed',
      { timeoutMs: 60_000 },
    );
    assert.equal(
      missingDelta.delta.some((ev) => ev.type === 'agent.message'),
      false,
      'missing checkpoint payload must not produce agent.message',
    );
    // Regression proof (Item 1): deleting `Restoring` sessions (with pending = Restore)
    // transitions them to Terminated and must converge through real Worker cold terminal
    // cleanup without failing `EnvironmentMaterializationMismatch` ("inconsistent with
    // its root"), retiring their checkpoints on disk so subsequent `--include-checkpoints`
    // export succeeds without any manual sidecar deletion.
    for (const s of [tamperCp.session, retiredCp.session, missingCp.session]) {
      const del = await jsonReq(base2, 'DELETE', `/v1/sessions/${s.id}`, undefined, { 'anthropic-beta': BETAS.join(',') });
      assert.ok(del.status >= 200 && del.status < 300, `delete fault session ${s.id}: ${del.status}`);
    }
    for (const [label, cp] of [['tamper', tamperCp], ['retired', retiredCp], ['missing', missingCp]]) {
      const escapedId = cp.session.id.replaceAll("'", "''");
      const converged = await waitForValue(
        () => {
          const rows = sqliteQuery(
            v2SessionsDb,
            `SELECT aggregate_json FROM managed_session WHERE session_id = '${escapedId}'`,
          );
          const metaRetired = fs.existsSync(cp.metaPath)
            ? Boolean(JSON.parse(fs.readFileSync(cp.metaPath, 'utf8')).retired)
            : true;
          const dataGone = !fs.existsSync(cp.dataPath);
          if (!rows.length) {
            return { found: false, envPhase: null, cleanupPhase: null, pending: null, metaRetired, dataGone };
          }
          const parsed = JSON.parse(rows[0][0]);
          const agg = parsed?.aggregate ?? parsed ?? {};
          return {
            found: true,
            envPhase: agg?.environment?.phase ?? null,
            cleanupPhase: agg?.terminal_cleanup?.phase ?? null,
            pending: agg?.environment_materialization?.pending ?? null,
            metaRetired,
            dataGone,
          };
        },
        (s) => s.metaRetired
          && s.dataGone
          && (!s.found || (
            s.envPhase === 'unmaterialized'
            && s.cleanupPhase === 'completed'
            && s.pending === null
          )),
        `${label} faulted Restoring session to converge terminal cleanup`,
        { timeoutMs: 60_000, pollMs: 250 },
      );
      assert.equal(converged.metaRetired, true, `${label}: checkpoint sidecar must be retired by worker`);
      assert.equal(converged.dataGone, true, `${label}: checkpoint payload must be deleted by worker`);
      if (converged.found) {
        assert.equal(converged.envPhase, 'unmaterialized', `${label}: environment must be unmaterialized`);
        assert.equal(converged.cleanupPhase, 'completed', `${label}: terminal_cleanup must be completed`);
        assert.equal(converged.pending, null, `${label}: pending restore must be cleared`);
      }
    }
    pass('Intersection 2: FsCheckpointStore tamper, retired sidecar, and missing payload fail closed and converge cold cleanup');

    // FM1 regression guard: running-instance `awaken data prune` must fail BEFORE deleting expired checkpoints
    const fm1GuardDir = path.join(checkpointDir, 'v1', 'scopes', 'fm1-guard');
    fs.mkdirSync(fm1GuardDir, { recursive: true });
    const fm1ExpiredData = path.join(fm1GuardDir, 'fm1-expired');
    const fm1ExpiredMeta = path.join(fm1GuardDir, 'fm1-expired.meta.json');
    fs.writeFileSync(fm1ExpiredData, 'must-survive-lock-refusal');
    fs.writeFileSync(fm1ExpiredMeta, JSON.stringify({
      schema: 1, digest: 'abc', metadata_digest: 'def', size_bytes: 25,
      created_at_unix_ms: 1000, expires_at_unix_ms: 2000, retired: false,
    }));

    const onlineArchiveZip = path.join(root, 'online-backup.zip');
    const onlineExportZip = path.join(root, 'online-portable.zip');
    assertErr(
      runAwaken(bin, home, ['data', 'archive', '--data-dir', v1Dir, '--output', onlineArchiveZip]),
      /instance_lock_held/u,
      'archive without --online fails while running',
    );
    assertErr(
      runAwaken(bin, home, ['data', 'export', '--data-dir', v1Dir, '--output', onlineExportZip]),
      /instance_lock_held/u,
      'export without --online fails while running',
    );
    assertErr(
      runAwaken(bin, home, ['data', 'prune', '--data-dir', v1Dir]),
      /instance_lock_held/u,
      'prune without --dry-run fails while running',
    );
    assert.ok(
      fs.existsSync(fm1ExpiredData) && fs.existsSync(fm1ExpiredMeta),
      'FM1: running-instance prune failure must not delete expired checkpoints before lock check',
    );
    fs.rmSync(fm1GuardDir, { recursive: true, force: true });

    // Intersection 5: concurrent active Session writes while running `archive --online` & `export --online`
    const concurrentClient = new Anthropic({ apiKey: 'e2e-dummy', baseURL: base2 });
    const concurrentTurnPromise = (async () => {
      const s = await concurrentClient.beta.sessions.create({
        agent: seeded.agentId,
        environment_id: seeded.envId,
        title: 'Concurrent Online Snapshot Session',
        betas: BETAS,
      });
      const sent = await concurrentClient.beta.sessions.events.send(s.id, {
        events: [{ type: 'user.message', content: [{ type: 'text', text: 'Concurrent turn during --online archive/export.' }] }],
        betas: BETAS,
      });
      await waitForSessionEventReceipt(
        concurrentClient,
        s.id,
        sent.data[0].id,
        BETAS,
        ({ delta }) => delta.some((ev) => ev.type === 'agent.message')
          && delta.some((ev) => ev.type === 'session.status_idle'),
        'concurrent online session turn to settle',
        { timeoutMs: 60_000 },
      );
      return s.id;
    })();

    try {
      assertOk(
        runAwaken(bin, home, [
          'data', 'archive', '--online', '--include-checkpoints', '--include-seal-key',
          `--data-dir=${v1Dir}`, `--output=${onlineArchiveZip}`,
        ]),
        'archive --online while concurrent writes are active',
      );
      assertOk(
        runAwaken(bin, home, [
          'data', 'export', '--online', '--include-checkpoints', '--include-seal-key', '--json',
          `--data-dir=${v1Dir}`, `--output=${onlineExportZip}`,
        ]),
        'export --online while concurrent writes are active',
      );
    } finally {
      await concurrentTurnPromise.catch(() => {});
    }
    await concurrentTurnPromise;

    // Restore the online archive and verify every SQLite DB passes PRAGMA integrity_check == ok
    const onlineRestoredDir = path.join(root, 'online-restored');
    assertOk(
      runAwaken(bin, home, ['data', 'restore', '--input', onlineArchiveZip, '--data-dir', onlineRestoredDir]),
      'restore concurrent --online archive',
    );
    for (const dbFile of findFiles(path.join(onlineRestoredDir, 'state'), (_f, n) => n.endsWith('.db') || n.endsWith('.sqlite'))) {
      const check = sqliteQuery(dbFile, 'PRAGMA integrity_check');
      assert.deepEqual(check, [['ok']], `restored online DB integrity_check for ${path.basename(dbFile)}`);
    }
    pass('Intersection 5: concurrent live writes + --online archive/export integrity verified');

    assertOk(
      runAwaken(bin, home, ['data', 'prune', '--dry-run', `--data-dir=${v1Dir}`]),
      'prune --dry-run text while running',
    );
    assertOk(
      runAwaken(bin, home, ['data', 'prune', '--dry-run', '--json', '--data-dir', v1Dir]),
      'prune --dry-run json while running',
    );
    const statusWithCp = JSON.parse(assertOk(
      runAwaken(bin, home, ['data', 'status', '--json', '--data-dir', v1Dir]),
      'status with live checkpoint',
    ).stdout);
    assert.ok(statusWithCp.domains.checkpoints_count >= 1, `expected live checkpoint in status: ${JSON.stringify(statusWithCp)}`);
    const delCp = await jsonReq(base2, 'DELETE', `/v1/sessions/${healthyCp.session.id}`, undefined, { 'anthropic-beta': BETAS.join(',') });
    assert.ok(delCp.status >= 200 && delCp.status < 300, `delete cpSession: ${delCp.status} ${JSON.stringify(delCp.body)}`);
    pass('running-instance lock guards + --online archive/export + live checkpoint status & delete verified');

    await stopServer(server);
    server = null;

    // ── 4. Offline prune (both FM8 temp formats), physical archive & restore ──
    const expiredDir = path.join(checkpointDir, 'v1', 'scopes', 'expired-test');
    fs.mkdirSync(expiredDir, { recursive: true });
    fs.writeFileSync(path.join(expiredDir, 'cp-expired'), 'expired-bytes');
    fs.writeFileSync(path.join(expiredDir, 'cp-expired.meta.json'), JSON.stringify({
      schema: 1, digest: 'abc', metadata_digest: 'def', size_bytes: 13,
      created_at_unix_ms: 1000, expires_at_unix_ms: 2000, retired: false,
    }));
    fs.writeFileSync(path.join(expiredDir, 'cp-retired'), 'retired-bytes');
    fs.writeFileSync(path.join(expiredDir, 'cp-retired.meta.json'), JSON.stringify({
      schema: 1, digest: 'abc', metadata_digest: 'def', size_bytes: 13,
      created_at_unix_ms: 1000, expires_at_unix_ms: Date.now() + 3_600_000, retired: true,
    }));
    fs.writeFileSync(path.join(expiredDir, 'cp-live'), 'live-bytes');
    fs.writeFileSync(path.join(expiredDir, 'cp-live.meta.json'), JSON.stringify({
      schema: 1, digest: 'abc', metadata_digest: 'def', size_bytes: 10,
      created_at_unix_ms: Date.now(), expires_at_unix_ms: Date.now() + 3_600_000, retired: false,
    }));
    fs.writeFileSync(path.join(expiredDir, 'cp-corrupt.meta.json'), '{not-json');
    fs.writeFileSync(path.join(expiredDir, 'cp-orphan.meta.json'), JSON.stringify({
      schema: 1, digest: 'abc', metadata_digest: 'def', size_bytes: 10,
      created_at_unix_ms: Date.now(), expires_at_unix_ms: Date.now() + 3_600_000, retired: false,
    }));
    fs.writeFileSync(path.join(expiredDir, 'abandoned.tmp.99999.0'), 'stale-legacy-tmp');
    fs.writeFileSync(path.join(expiredDir, '.cp-live.99999.0.tmp'), 'stale-atomic-write-tmp');
    const staleRuntimeFile = path.join(v1Dir, 'runtime', 'stale-scratch.tmp');
    fs.mkdirSync(path.dirname(staleRuntimeFile), { recursive: true });
    fs.writeFileSync(staleRuntimeFile, 'scratch-bytes');
    const oldTime = new Date(Date.now() - 48 * 3600 * 1000);
    fs.utimesSync(staleRuntimeFile, oldTime, oldTime);

    const pruneDry = JSON.parse(assertOk(
      runAwaken(bin, home, ['data', 'prune', '--dry-run', '--json', '--older-than-days', '0', '--data-dir', v1Dir]),
      'offline prune dry-run',
    ).stdout);
    assert.ok(pruneDry.pruned_checkpoints >= 4, `expected expired+retired+corrupt+orphan checkpoints in dry-run: ${JSON.stringify(pruneDry)}`);
    const pruneReal = JSON.parse(assertOk(
      runAwaken(bin, home, ['data', 'prune', '--json', '--older-than-days=0', `--data-dir=${v1Dir}`]),
      'offline prune real json',
    ).stdout);
    assert.ok(pruneReal.pruned_checkpoints >= 4, `expected expired+retired+corrupt+orphan reclaimed: ${JSON.stringify(pruneReal)}`);
    assert.equal(fs.existsSync(path.join(expiredDir, 'cp-expired')), false, 'expired checkpoint deleted');
    assert.equal(fs.existsSync(path.join(expiredDir, 'cp-corrupt.meta.json')), false, 'corrupt checkpoint sidecar self-healed');
    assert.equal(fs.existsSync(path.join(expiredDir, 'cp-orphan.meta.json')), false, 'orphan checkpoint sidecar self-healed');
    assert.equal(fs.existsSync(path.join(expiredDir, 'cp-live')), true, 'healthy live checkpoint payload preserved');
    assert.equal(fs.existsSync(path.join(expiredDir, 'cp-live.meta.json')), true, 'healthy live checkpoint sidecar preserved');
    assert.equal(fs.existsSync(path.join(expiredDir, 'abandoned.tmp.99999.0')), false, 'legacy .tmp. deleted');
    assert.equal(fs.existsSync(path.join(expiredDir, '.cp-live.99999.0.tmp')), false, 'FM8 atomic_write .tmp deleted');
    assertOk(
      runAwaken(bin, home, ['data', 'prune', '--older-than-days', '7', '--data-dir', v1Dir]),
      'offline prune text',
    );
    pass('offline prune reclaimed expired/retired checkpoints, both FM8 tmp formats, and runtime scratch');

    fs.rmSync(path.join(expiredDir, 'cp-live'), { force: true });
    fs.rmSync(path.join(expiredDir, 'cp-live.meta.json'), { force: true });
    fs.rmSync(path.join(expiredDir, 'cp-corrupt.meta.json'), { force: true });

    const physicalZip = path.join(root, 'offline-physical.zip');
    assertOk(
      runAwaken(bin, home, [
        'data', 'archive', '-o', physicalZip, '--include-checkpoints', '--include-seal-key',
        '--data-dir', v1Dir,
      ]),
      'offline archive',
    );
    const physicalDefaultZip = path.join(root, 'offline-physical-default.zip');
    assertOk(
      runAwaken(bin, home, ['data', 'archive', '--output', physicalDefaultZip, '--data-dir', v1Dir]),
      'archive default without seal key',
    );
    assertErr(
      runAwaken(bin, home, ['data', 'archive', '--output', path.join(root, 'missing-src.zip'), '--data-dir', path.join(root, 'no-such-dir')]),
      /does not exist|not found/iu,
      'archive missing source dir rejected',
    );
    const v2CfgPath = path.join(root, 'v2-local.toml');
    fs.writeFileSync(v2CfgPath, `data_dir = ${JSON.stringify(v1Dir)}\ndata_layout = "v2"\n`);
    assertOk(runAwaken(bin, home, ['data', 'status', '--config', v2CfgPath]), 'status --config');
    assertOk(runAwaken(bin, home, ['data', 'prune', '--dry-run', `--config=${v2CfgPath}`]), 'prune --config');
    const cfgSqliteExportZip = path.join(root, 'sqlite-cfg-export.zip');
    assertOk(
      runAwaken(bin, home, ['data', 'export', '--config', v2CfgPath, '--output', cfgSqliteExportZip]),
      'export --config (local SQLite)',
    );
    const cfgAndDirExportZip = path.join(root, 'sqlite-cfg-dir-export.zip');
    assertOk(
      runAwaken(bin, home, ['data', 'export', '--config', v2CfgPath, '--data-dir', v1Dir, '--output', cfgAndDirExportZip]),
      'export --config + --data-dir (local SQLite)',
    );

    // Adversarial physical restore archives
    assertErr(
      runAwaken(bin, home, ['data', 'restore', '--input', path.join(root, 'nope.zip'), '--data-dir', path.join(root, 'r-nope')]),
      /does not exist|not found|No such file/iu,
      'restore missing archive rejected',
    );
    const noManifestPhys = path.join(root, 'phys-no-manifest.zip');
    buildZip(noManifestPhys, [['hello.txt', 'hi']]);
    assertErr(
      runAwaken(bin, home, ['data', 'restore', '--input', noManifestPhys, '--data-dir', path.join(root, 'r-nomanifest')]),
      /manifest/iu,
      'restore missing manifest rejected',
    );
    const zipSlipPhys = path.join(root, 'phys-zipslip.zip');
    buildZip(zipSlipPhys, [
      ['manifest.json', JSON.stringify({ schema: 1, layout_version: 2, created_at_unix_ms: 1000, includes_checkpoints: false, includes_seal_key: false, files: [{ path: '../escape.txt', sha256: '00'.repeat(32), size_bytes: 4 }] })],
      ['../escape.txt', 'evil'],
    ]);
    assertErr(
      runAwaken(bin, home, ['data', 'restore', '--input', zipSlipPhys, '--data-dir', path.join(root, 'r-zipslip')]),
      /archive_unsafe_path|unsafe/iu,
      'restore zip-slip rejected',
    );
    const tamperedPhys = path.join(root, 'phys-tampered.zip');
    mutateZip(physicalZip, tamperedPhys, `
import json, sys, zipfile
with zipfile.ZipFile(sys.argv[1], 'r') as zin, zipfile.ZipFile(sys.argv[2], 'w') as zout:
    for info in zin.infolist():
        data = zin.read(info.filename)
        if info.filename == 'manifest.json':
            m = json.loads(data)
            if m.get('files'):
                m['files'][0]['blake3'] = '00' * 32
            data = json.dumps(m).encode()
        zout.writestr(info, data)
`);
    assertErr(
      runAwaken(bin, home, ['data', 'restore', '--input', tamperedPhys, '--data-dir', path.join(root, 'r-tampered')]),
      /digest|checksum|mismatch/iu,
      'restore tampered digest rejected',
    );
    assertErr(
      runAwaken(bin, home, ['data', 'restore', '--input', physicalZip, '--data-dir', v1Dir]),
      /not empty|already exists|non-empty/u,
      'restore into non-empty dir rejected',
    );
    const restoredDir = path.join(root, 'restored-v2');
    assertOk(
      runAwaken(bin, home, ['data', 'restore', '-i', physicalZip, `--data-dir=${restoredDir}`]),
      'offline restore',
    );
    const portRestore = await availablePort();
    server = spawnProduction(restoredDir, portRestore, {
      identityMode: 'no-login',
      controlSealKey: SEAL_KEY,
      fields: { data_layout: 'v2' },
    });
    await waitForPort(portRestore);
    await verifySeededData(`http://127.0.0.1:${portRestore}`, seeded, 'physical archive/restore');
    await stopServer(server);
    server = null;

    // ── 5. Portable logical export / import: SQLite, PG, adversarial rollback, MinIO ──
    const portableZip = path.join(root, 'portable-logical.zip');
    assertOk(
      runAwaken(bin, home, [
        'data', 'export', '-o', portableZip, '--include-seal-key', '--include-checkpoints',
        '--data-dir', v1Dir,
      ]),
      'portable export text',
    );
    const portableJsonZip = path.join(root, 'portable-logical-json.zip');
    const exportSummary = JSON.parse(assertOk(
      runAwaken(bin, home, [
        'data', 'export', '--json', `--output=${portableJsonZip}`,
        '--include-seal-key', '--include-checkpoints', `--data-dir=${v1Dir}`,
      ]),
      'portable export json',
    ).stdout);
    assert.ok(exportSummary.rows > 0, `portable export rows: ${JSON.stringify(exportSummary)}`);

    // Tampered / adversarial portable archives
    const tamperedZip = path.join(root, 'tampered.zip');
    fs.writeFileSync(tamperedZip, Buffer.from('not-a-valid-zip-archive'));
    assertErr(
      runAwaken(bin, home, ['data', 'import', '--input', tamperedZip, '--data-dir', path.join(root, 'tampered-out')]),
      /zip|archive|invalid|corrupt/iu,
      'tampered archive rejected',
    );
    assertErr(
      runAwaken(bin, home, ['data', 'import', '--input', path.join(root, 'does-not-exist.zip'), '--data-dir', path.join(root, 'missing-out')]),
      /does not exist/iu,
      'missing portable archive rejected',
    );
    const noManifestPort = path.join(root, 'port-no-manifest.zip');
    buildZip(noManifestPort, [['dummy.txt', 'x']]);
    assertErr(
      runAwaken(bin, home, ['data', 'import', '--input', noManifestPort, '--data-dir', path.join(root, 'port-nomanifest')]),
      /manifest/iu,
      'portable missing manifest rejected',
    );
    const badSchemaPort = path.join(root, 'port-bad-schema.zip');
    mutateZip(portableJsonZip, badSchemaPort, `
import json, sys, zipfile
with zipfile.ZipFile(sys.argv[1], 'r') as zin, zipfile.ZipFile(sys.argv[2], 'w') as zout:
    for info in zin.infolist():
        data = zin.read(info.filename)
        if info.filename == 'export-manifest.json':
            m = json.loads(data); m['schema'] = 999; data = json.dumps(m).encode()
        zout.writestr(info, data)
`);
    assertErr(
      runAwaken(bin, home, ['data', 'import', '--input', badSchemaPort, '--data-dir', path.join(root, 'port-badschema')]),
      /schema|unsupported/iu,
      'portable bad schema rejected',
    );
    const zipSlipPort = path.join(root, 'port-zipslip.zip');
    mutateZip(portableJsonZip, zipSlipPort, `
import json, sys, zipfile
with zipfile.ZipFile(sys.argv[1], 'r') as zin, zipfile.ZipFile(sys.argv[2], 'w') as zout:
    for info in zin.infolist():
        data = zin.read(info.filename)
        if info.filename == 'export-manifest.json':
            m = json.loads(data)
            if m.get('tables'):
                m['tables'][0]['path'] = '../escape.ndjson'
            data = json.dumps(m).encode()
        zout.writestr(info, data)
`);
    assertErr(
      runAwaken(bin, home, ['data', 'import', '--input', zipSlipPort, '--data-dir', path.join(root, 'port-zipslip')]),
      /archive_unsafe_path|unsafe/iu,
      'portable zip-slip rejected',
    );
    const badTableDigestPort = path.join(root, 'port-bad-digest.zip');
    mutateZip(portableJsonZip, badTableDigestPort, `
import json, sys, zipfile
with zipfile.ZipFile(sys.argv[1], 'r') as zin, zipfile.ZipFile(sys.argv[2], 'w') as zout:
    for info in zin.infolist():
        data = zin.read(info.filename)
        if info.filename == 'export-manifest.json':
            m = json.loads(data)
            if m.get('tables'):
                m['tables'][0]['sha256'] = '00' * 32
            data = json.dumps(m).encode()
        zout.writestr(info, data)
`);
    assertErr(
      runAwaken(bin, home, ['data', 'import', '--input', badTableDigestPort, '--data-dir', path.join(root, 'port-baddigest')]),
      /digest|mismatch/iu,
      'portable tampered table digest rejected',
    );
    const badSkillDigestPort = path.join(root, 'port-bad-skill.zip');
    mutateZip(portableJsonZip, badSkillDigestPort, `
import json, sys, zipfile
with zipfile.ZipFile(sys.argv[1], 'r') as zin, zipfile.ZipFile(sys.argv[2], 'w') as zout:
    for info in zin.infolist():
        data = zin.read(info.filename)
        if info.filename == 'export-manifest.json':
            m = json.loads(data)
            if m.get('skills'):
                m['skills'][0]['sha256'] = '00' * 32
            data = json.dumps(m).encode()
        zout.writestr(info, data)
`);
    assertErr(
      runAwaken(bin, home, ['data', 'import', '--input', badSkillDigestPort, '--data-dir', path.join(root, 'port-badskill')]),
      /digest|mismatch/iu,
      'portable tampered skill digest rejected',
    );
    const badCpDigestPort = path.join(root, 'port-bad-cp.zip');
    mutateZip(onlineExportZip, badCpDigestPort, `
import json, sys, zipfile
with zipfile.ZipFile(sys.argv[1], 'r') as zin, zipfile.ZipFile(sys.argv[2], 'w') as zout:
    for info in zin.infolist():
        data = zin.read(info.filename)
        if info.filename == 'export-manifest.json':
            m = json.loads(data)
            if m.get('checkpoints'):
                m['checkpoints'][0]['data_sha256'] = '00' * 32
            data = json.dumps(m).encode()
        zout.writestr(info, data)
`);
    assertErr(
      runAwaken(bin, home, ['data', 'import', '--input', badCpDigestPort, '--data-dir', path.join(root, 'port-badcp')]),
      /digest|mismatch|checkpoint/iu,
      'portable tampered checkpoint digest rejected',
    );
    const badSealDigestPort = path.join(root, 'port-bad-seal.zip');
    mutateZip(onlineExportZip, badSealDigestPort, `
import json, sys, zipfile
with zipfile.ZipFile(sys.argv[1], 'r') as zin, zipfile.ZipFile(sys.argv[2], 'w') as zout:
    for info in zin.infolist():
        data = zin.read(info.filename)
        if info.filename == 'export-manifest.json':
            m = json.loads(data)
            m['includes_seal_key'] = True
            m['seal_key_sha256'] = '00' * 32
            data = json.dumps(m).encode()
        zout.writestr(info, data)
`);
    assertErr(
      runAwaken(bin, home, ['data', 'import', '--input', badSealDigestPort, '--data-dir', path.join(root, 'port-badseal')]),
      /seal|digest|mismatch|missing/iu,
      'portable tampered seal key digest rejected',
    );

    const cpImportedDir = path.join(root, 'sqlite-cp-imported');
    assertOk(
      runAwaken(bin, home, ['data', 'import', '--json', '--input', onlineExportZip, '--data-dir', cpImportedDir]),
      'portable sqlite import with local checkpoints',
    );
    assert.ok(
      findFiles(path.join(cpImportedDir, 'archives', 'checkpoints'), (_f, n) => n.endsWith('.meta.json')).length >= 1,
      'local checkpoint sidecar extracted on SQLite portable import',
    );

    // Archive with external `object_blobs` (reusing real BLAKE3-hashed file_store_blob payload)
    const objectBlobZip = path.join(root, 'portable-with-object-blobs.zip');
    mutateZip(portableJsonZip, objectBlobZip, `
import base64, json, sys, zipfile
with zipfile.ZipFile(sys.argv[1], 'r') as zin:
    manifest = json.loads(zin.read('export-manifest.json'))
    blob_entry = next(t for t in manifest['tables'] if t['table'] == 'file_store_blob')
    id_idx = blob_entry['columns'].index('id')
    bytes_idx = blob_entry['columns'].index('bytes')
    blob_lines = [json.loads(line) for line in zin.read(blob_entry['path']).decode('utf-8').splitlines() if line.strip()]
    added_blobs = []
    blob_files = {}
    for row in blob_lines:
        bid = row[id_idx]['s']
        raw = base64.b64decode(row[bytes_idx]['b'])
        rel = f"blobs/{bid}.bin"
        blob_files[rel] = raw
        added_blobs.append({
            "blob_id": bid,
            "size_bytes": len(raw),
            "path": rel,
            "sha256": bid,
        })
    manifest['tables'] = [t for t in manifest['tables'] if t['table'] != 'file_store_blob']
    manifest['object_blobs'] = added_blobs
    with zipfile.ZipFile(sys.argv[2], 'w', compression=zipfile.ZIP_DEFLATED) as zout:
        for info in zin.infolist():
            if info.filename in ('export-manifest.json', blob_entry['path']):
                continue
            zout.writestr(info, zin.read(info.filename))
        for rel, raw in blob_files.items():
            zout.writestr(rel, raw)
        zout.writestr('export-manifest.json', json.dumps(manifest).encode('utf-8'))
`);
    const objBlobSqliteDir = path.join(root, 'sqlite-obj-blobs');
    assertOk(
      runAwaken(bin, home, ['data', 'import', '--input', objectBlobZip, '--data-dir', objBlobSqliteDir]),
      'portable sqlite import with external object_blobs',
    );
    assertErr(
      runAwaken(bin, home, ['data', 'import', '--input', portableJsonZip, '--data-dir', v1Dir]),
      /not empty|non-empty|already exists/iu,
      'portable import into non-empty sqlite dir rejected',
    );

    // Self-managed installation (`iam.sqlite` + `control-seal.key`)
    const selfManagedDir = path.join(root, 'self-managed-v2');
    const portSm = await availablePort();
    server = spawnProduction(selfManagedDir, portSm, {
      identityMode: 'self-managed',
      controlSealKey: SEAL_KEY,
      fields: { data_layout: 'v2' },
    });
    await waitForPort(portSm);
    await stopServer(server);
    server = null;
    fs.mkdirSync(path.join(selfManagedDir, 'identity'), { recursive: true });
    fs.writeFileSync(path.join(selfManagedDir, 'identity', 'control-seal.key'), SEAL_KEY);
    const smExportNoKey = path.join(root, 'sm-no-key.zip');
    assertOk(
      runAwaken(bin, home, ['data', 'export', '--data-dir', selfManagedDir, '--output', smExportNoKey]),
      'self-managed export without seal key',
    );
    const smExportWithKey = path.join(root, 'sm-with-key.zip');
    assertOk(
      runAwaken(bin, home, ['data', 'export', '--include-seal-key', '--data-dir', selfManagedDir, '--output', smExportWithKey]),
      'self-managed export with seal key',
    );
    const smMismatchTarget = path.join(root, 'sm-mismatch-target');
    fs.mkdirSync(path.join(smMismatchTarget, 'identity'), { recursive: true });
    fs.writeFileSync(path.join(smMismatchTarget, 'identity', 'control-seal.key'), 'ff'.repeat(32));
    assertErr(
      runAwaken(bin, home, ['data', 'import', '--input', smExportNoKey, '--data-dir', smMismatchTarget]),
      /target_not_empty|non-empty|seal_key/iu,
      'FM4 non-empty target with existing seal key rejected',
    );
    const smImportedTarget = path.join(root, 'sm-imported');
    assertOk(
      runAwaken(bin, home, ['data', 'import', '--input', smExportWithKey, '--data-dir', smImportedTarget]),
      'self-managed import with seal key succeeds',
    );
    pass('adversarial portable archives and self-managed seal-key export/import verified');

    const sqliteImportedDir = path.join(root, 'sqlite-imported');
    assertOk(
      runAwaken(bin, home, ['data', 'import', '--dry-run', `--input=${portableJsonZip}`, `--data-dir=${sqliteImportedDir}`]),
      'portable sqlite dry-run text',
    );
    assert.equal(fs.existsSync(sqliteImportedDir), false, 'dry-run did not create target dir');
    assertOk(
      runAwaken(bin, home, ['data', 'import', '--dry-run', '--json', '-i', portableJsonZip, '--data-dir', sqliteImportedDir]),
      'portable sqlite dry-run json',
    );
    assertOk(
      runAwaken(bin, home, ['data', 'import', '--input', portableJsonZip, '--data-dir', sqliteImportedDir]),
      'portable sqlite real import text',
    );
    const portSqliteImp = await availablePort();
    server = spawnProduction(sqliteImportedDir, portSqliteImp, {
      identityMode: 'no-login',
      controlSealKey: SEAL_KEY,
      fields: { data_layout: 'v2' },
    });
    await waitForPort(portSqliteImp);
    await verifySeededData(`http://127.0.0.1:${portSqliteImp}`, seeded, 'portable SQLite->SQLite', {
      checkEvents: false,
      resourcesDbPath: path.join(sqliteImportedDir, 'state', 'resources.db'),
    });
    await stopServer(server);
    server = null;

    // ── PostgreSQL + Adversarial Dialect Rollback + MinIO PostgresObject ──────
    const writePgConfig = (cfgPath, dataDir, url, extraLines = []) => {
      fs.writeFileSync(cfgPath, [
        `data_dir = ${JSON.stringify(dataDir)}`,
        `expected_platform_workspace_id = ${JSON.stringify(v1Workspace)}`,
        'identity_mode = "no-login"',
        `control_seal_key = ${JSON.stringify(SEAL_KEY)}`,
        `runtime_database_url = ${JSON.stringify(url)}`,
        `resource_database_url = ${JSON.stringify(url)}`,
        `catalog_db = ${JSON.stringify(url)}`,
        `credential_db = ${JSON.stringify(url)}`,
        `config_db = ${JSON.stringify(url)}`,
        `admin_db = ${JSON.stringify(url)}`,
        `data_subject_db = ${JSON.stringify(url)}`,
        `environment_db = ${JSON.stringify(url)}`,
        `sessions_db = ${JSON.stringify(url)}`,
        `captured_content_db = ${JSON.stringify(url)}`,
        ...extraLines,
      ].join('\n'));
    };

    pg = await startPostgres();
    const pgUrlFile = path.join(root, 'pg-primary.url');
    fs.writeFileSync(pgUrlFile, `${pg.urlPrimary}\n`);
    const pgDataDir = path.join(root, 'pg-primary-data');
    const pgPrimaryCfg = path.join(root, 'pg-primary.toml');
    writePgConfig(pgPrimaryCfg, pgDataDir, pg.urlPrimary);
    assertOk(
      runAwaken(bin, home, [
        'database', 'migrate', '--config', pgPrimaryCfg,
        '--initialize-installation', '--initialization-reference', 'local-storage-e2e-pg1',
      ]),
      'pre-migrate primary Postgres',
    );

    // Intersection 3a (Data x Control): PG adversarial dialect & rollback matrix (0 dirty rows)
    const pgAdvDataDir = path.join(root, 'pg-adv-data');
    const pgAdvCfg = path.join(root, 'pg-adv.toml');
    writePgConfig(pgAdvCfg, pgAdvDataDir, pg.urlAdversarial);
    assertOk(
      runAwaken(bin, home, [
        'database', 'migrate', '--config', pgAdvCfg,
        '--initialize-installation', '--initialization-reference', 'local-storage-e2e-pg-adv',
      ]),
      'pre-migrate adversarial Postgres',
    );
    const pgAdvUrlFile = path.join(root, 'pg-adv.url');
    fs.writeFileSync(pgAdvUrlFile, `${pg.urlAdversarial}\n`);

    const makeMutatedTableZip = (outPath, tableName, mutationCode) => {
      const indentedMutation = mutationCode
        .trim()
        .split('\n')
        .map((line) => `    ${line}`)
        .join('\n');
      mutateZip(portableJsonZip, outPath, `
import json, struct, sys, zipfile

IV = [0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A, 0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19]
MSG_PERM = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8]
CHUNK_START, CHUNK_END, PARENT, ROOT = 1, 2, 4, 8

def rotr(x, n): return ((x >> n) | (x << (32 - n))) & 0xFFFFFFFF

def g(s, a, b, c, d, mx, my):
    s[a] = (s[a] + s[b] + mx) & 0xFFFFFFFF; s[d] = rotr(s[d] ^ s[a], 16)
    s[c] = (s[c] + s[d]) & 0xFFFFFFFF; s[b] = rotr(s[b] ^ s[c], 12)
    s[a] = (s[a] + s[b] + my) & 0xFFFFFFFF; s[d] = rotr(s[d] ^ s[a], 8)
    s[c] = (s[c] + s[d]) & 0xFFFFFFFF; s[b] = rotr(s[b] ^ s[c], 7)

def compress(cv, block, counter, block_len, flags):
    m = list(struct.unpack('<16I', block.ljust(64, b'\\x00')))
    s = list(cv) + IV[:4] + [counter & 0xFFFFFFFF, (counter >> 32) & 0xFFFFFFFF, block_len, flags]
    for r in range(7):
        for a, b, c, d, x, y in ((0,4,8,12,0,1),(1,5,9,13,2,3),(2,6,10,14,4,5),(3,7,11,15,6,7),(0,5,10,15,8,9),(1,6,11,12,10,11),(2,7,8,13,12,13),(3,4,9,14,14,15)):
            g(s, a, b, c, d, m[x], m[y])
        if r < 6:
            m = [m[i] for i in MSG_PERM]
    for i in range(8):
        s[i] ^= s[i + 8]
        s[i + 8] ^= cv[i]
    return s

def blake3_hex(data):
    def out_cv(o): return compress(o[0], o[1], o[2], o[3], o[4])[:8]
    def parent_out(l, r): return (IV, struct.pack('<8I8I', *l, *r), 0, 64, PARENT)
    cv_stack = []
    pos = 0
    chunk_idx = 0
    while True:
        chunk = data[pos:pos + 1024]
        pos += len(chunk)
        cv = list(IV)
        if not chunk:
            out = (cv, b'', chunk_idx, 0, CHUNK_START | CHUNK_END)
        else:
            for off in range(0, len(chunk), 64):
                blk = chunk[off:off + 64]
                fl = (CHUNK_START if off == 0 else 0) | (CHUNK_END if off + 64 >= len(chunk) else 0)
                if off + 64 >= len(chunk):
                    out = (cv, blk, chunk_idx, len(blk), fl)
                else:
                    cv = compress(cv, blk, chunk_idx, len(blk), fl)[:8]
        if pos >= len(data):
            while cv_stack:
                out = parent_out(cv_stack.pop(), out_cv(out))
            words = compress(out[0], out[1], out[2], out[3], out[4] | ROOT)[:8]
            return struct.pack('<8I', *words).hex()
        new_cv = out_cv(out)
        chunk_idx += 1
        total = chunk_idx
        while total & 1 == 0:
            new_cv = out_cv(parent_out(cv_stack.pop(), new_cv))
            total >>= 1
        cv_stack.append(new_cv)

with zipfile.ZipFile(sys.argv[1], 'r') as zin:
    manifest = json.loads(zin.read('export-manifest.json'))
    entry = next(t for t in manifest['tables'] if t['table'] == ${JSON.stringify(tableName)})
    orig_bytes = zin.read(entry['path'])
    assert blake3_hex(orig_bytes) == entry['sha256'], "blake3 self-check failed"
    lines = [json.loads(l) for l in orig_bytes.decode('utf-8').splitlines() if l.strip()]
    assert len(lines) > 0, "expected rows in ${tableName}"
${indentedMutation}
    new_bytes = ('\\n'.join(json.dumps(r, separators=(',', ':')) for r in lines) + '\\n').encode('utf-8')
    entry['sha256'] = blake3_hex(new_bytes)
    entry['row_count'] = len(lines)
    with zipfile.ZipFile(sys.argv[2], 'w', compression=zipfile.ZIP_DEFLATED) as zout:
        for info in zin.infolist():
            if info.filename == 'export-manifest.json':
                zout.writestr(info, json.dumps(manifest).encode('utf-8'))
            elif info.filename == entry['path']:
                zout.writestr(info, new_bytes)
            else:
                zout.writestr(info, zin.read(info.filename))
`);
    };

    const advNullZip = path.join(root, 'adv-null-not-null.zip');
    makeMutatedTableZip(advNullZip, 'managed_session', `
idx = entry['columns'].index('scope_id')
lines[0][idx] = None
`);
    assertErr(
      runAwaken(bin, home, ['data', 'import', '--input', advNullZip, '--database-url-file', pgAdvUrlFile]),
      /NULL|not-null|NOT NULL|type_conversion|constraint/iu,
      'PG adversarial NULL into NOT NULL rejected',
    );
    assert.equal(pgQuery(pg.container, 'awaken_adv', 'SELECT COUNT(*) FROM managed_session'), '0', 'PG NULL fault left 0 dirty rows');

    const advBadJsonZip = path.join(root, 'adv-bad-jsonb.zip');
    makeMutatedTableZip(advBadJsonZip, 'config_agent', `
idx = entry['columns'].index('data')
lines[0][idx] = {"s": "{broken-json-payload"}
`);
    assertErr(
      runAwaken(bin, home, ['data', 'import', '--input', advBadJsonZip, '--database-url-file', pgAdvUrlFile]),
      /invalid JSON|json|type_conversion/iu,
      'PG adversarial invalid JSONB rejected',
    );
    assert.equal(pgQuery(pg.container, 'awaken_adv', 'SELECT COUNT(*) FROM config_agent'), '0', 'PG bad JSONB fault left 0 dirty rows');

    const advBadColZip = path.join(root, 'adv-unknown-col.zip');
    makeMutatedTableZip(advBadColZip, 'managed_session', `
entry['columns'].append('nonexistent_bogus_column')
for r in lines:
    r.append({"s": "x"})
`);
    assertErr(
      runAwaken(bin, home, ['data', 'import', '--input', advBadColZip, '--database-url-file', pgAdvUrlFile]),
      /column|unknown|schema|missing/iu,
      'PG adversarial unknown column rejected',
    );
    assert.equal(pgQuery(pg.container, 'awaken_adv', 'SELECT COUNT(*) FROM managed_session'), '0', 'PG unknown-column fault left 0 dirty rows');

    const advBadTsZip = path.join(root, 'adv-bad-ts.zip');
    makeMutatedTableZip(advBadTsZip, 'config_agent', `
idx = entry['columns'].index('created_at')
lines[0][idx] = {"s": "not-a-valid-timestamp"}
`);
    assertErr(
      runAwaken(bin, home, ['data', 'import', '--input', advBadTsZip, '--database-url-file', pgAdvUrlFile]),
      /timestamp|date|time|invalid|type_conversion/iu,
      'PG adversarial invalid TIMESTAMPTZ rejected',
    );
    assert.equal(pgQuery(pg.container, 'awaken_adv', 'SELECT COUNT(*) FROM config_agent'), '0', 'PG bad-timestamp fault left 0 dirty rows');

    // SQLite adversarial NULL into NOT NULL must roll back cleanly with 0 dirty rows
    const advSqliteDir = path.join(root, 'adv-sqlite-rollback');
    assertErr(
      runAwaken(bin, home, ['data', 'import', '--input', advNullZip, '--data-dir', advSqliteDir]),
      /NOT NULL|constraint|failed/iu,
      'SQLite adversarial NULL into NOT NULL rejected',
    );
    if (fs.existsSync(path.join(advSqliteDir, 'state', 'sessions.db'))) {
      assert.deepEqual(
        sqliteQuery(path.join(advSqliteDir, 'state', 'sessions.db'), 'SELECT COUNT(*) FROM managed_session'),
        [[0]],
        'SQLite rollback left 0 dirty rows',
      );
    }
    pass('Intersection 3a: PG & SQLite adversarial dialect and atomic rollback matrix verified');

    // Standard PG import/export + live PG pagination + Intersection 4 (created_at_known = 0 on PG)
    assertOk(
      runAwaken(bin, home, [
        'data', 'import', '--dry-run', '--json',
        `--input=${portableJsonZip}`, `--database-url-file=${pgUrlFile}`,
      ]),
      'portable PG url-file dry-run json',
    );
    assertOk(
      runAwaken(bin, home, [
        'data', 'import', '--dry-run',
        `--input=${portableJsonZip}`, `--database-url-file=${pgUrlFile}`,
      ]),
      'portable PG url-file dry-run text',
    );
    const pgImportSummary = JSON.parse(assertOk(
      runAwaken(bin, home, [
        'data', 'import', '--json',
        '--input', portableJsonZip, '--database-url-file', pgUrlFile,
      ]),
      'portable PG url-file import',
    ).stdout);
    assert.ok(pgImportSummary.rows > 0, `PG import rows: ${JSON.stringify(pgImportSummary)}`);

    assertErr(
      runAwaken(bin, home, ['data', 'import', '--input', portableJsonZip, '--database-url-file', pgUrlFile]),
      /non-empty|not empty|already contains|existing|target_not_empty/iu,
      'FM7 PG non-empty target rejected',
    );

    const badWorkspaceZip = path.join(root, 'bad-workspace.zip');
    mutateZip(portableJsonZip, badWorkspaceZip, `
import json, sys, zipfile
with zipfile.ZipFile(sys.argv[1], 'r') as zin, zipfile.ZipFile(sys.argv[2], 'w') as zout:
    for info in zin.infolist():
        data = zin.read(info.filename)
        if info.filename == 'export-manifest.json':
            m = json.loads(data); m['platform_workspace_id'] = 'workspace_wrong_fm5'; data = json.dumps(m).encode()
        zout.writestr(info, data)
`);
    assertErr(
      runAwaken(bin, home, ['data', 'import', '--dry-run', '--input', badWorkspaceZip, '--database-url-file', pgUrlFile]),
      /workspace_identity_mismatch/u,
      'FM5 PG workspace mismatch rejected',
    );

    const portPgLive = await availablePort();
    server = spawnProduction(pgDataDir, portPgLive, {
      identityMode: 'no-login',
      controlSealKey: SEAL_KEY,
      fields: {
        expected_platform_workspace_id: v1Workspace,
        runtime_database_url: pg.urlPrimary,
        resource_database_url: pg.urlPrimary,
        catalog_db: pg.urlPrimary,
        credential_db: pg.urlPrimary,
        config_db: pg.urlPrimary,
        admin_db: pg.urlPrimary,
        data_subject_db: pg.urlPrimary,
        environment_db: pg.urlPrimary,
        sessions_db: pg.urlPrimary,
        captured_content_db: pg.urlPrimary,
      },
    });
    await waitForPort(portPgLive);
    await exerciseSessionPaginationMatrix(`http://127.0.0.1:${portPgLive}`, seeded, 'PostgreSQL', {
      setUnknown: (sid) => pgQuery(pg.container, 'awaken_url', `UPDATE managed_session_catalog SET created_at_known = 0 WHERE session_id = '${sid}'`),
      restoreKnown: (sid) => pgQuery(pg.container, 'awaken_url', `UPDATE managed_session_catalog SET created_at_known = 1 WHERE session_id = '${sid}'`),
    });
    await stopServer(server);
    server = null;

    const pgExportZip = path.join(root, 'from-pg-url.zip');
    const pgExportSummary = JSON.parse(assertOk(
      runAwaken(bin, home, [
        'data', 'export', '--json',
        '--database-url-file', pgUrlFile, '--output', pgExportZip,
      ]),
      'portable PG url-file export',
    ).stdout);
    assert.ok(pgExportSummary.rows > 0, `PG export rows: ${JSON.stringify(pgExportSummary)}`);

    // Secondary PG `--config` import/export with external `object_blobs`
    const pgSecondaryDataDir = path.join(root, 'pg-secondary-data');
    const pgSecondaryCfg = path.join(root, 'pg-secondary.toml');
    writePgConfig(pgSecondaryCfg, pgSecondaryDataDir, pg.urlSecondary);
    assertOk(
      runAwaken(bin, home, [
        'database', 'migrate', '--config', pgSecondaryCfg,
        '--initialize-installation', '--initialization-reference', 'local-storage-e2e-pg2',
      ]),
      'pre-migrate secondary Postgres',
    );
    assertOk(
      runAwaken(bin, home, [
        'data', 'import', '--input', objectBlobZip, `--config=${pgSecondaryCfg}`,
      ]),
      'portable PG --config import with external object_blobs',
    );
    const pgCfgExportZip = path.join(root, 'from-pg-cfg.zip');
    assertOk(
      runAwaken(bin, home, [
        'data', 'export', `--config=${pgSecondaryCfg}`, `--output=${pgCfgExportZip}`,
      ]),
      'portable PG --config export',
    );

    // Intersection 3b (Data x Control): REAL MinIO `PostgresObject` (PG + S3) <-> SQLite round-trip
    minio = await startMinio();
    if (minio) {
      const objDir = path.join(root, 'pg-obj-data');
      fs.mkdirSync(objDir, { recursive: true });
      const manifestPath = path.join(objDir, 'workspace-data-manifest.json');
      const leasePath = path.join(objDir, 'workspace-data-lease.json');
      fs.writeFileSync(manifestPath, JSON.stringify({
        contract_version: 1,
        backing_id: 'backing-e2e',
        workspace: { product: 'awaken', workspace_id: v1Workspace },
        data_shard_id: 'shard-e2e',
        data_authority_epoch: 1,
        manifest_revision: 1,
        resources: {
          resources_database: { database_ref: 'databases/e2e', schema_ref: 'schemas/resources' },
          files: {
            protocol: 's3',
            bucket_ref: minio.bucket,
            prefix_ref: 'workspaces/e2e/files',
            encryption_key_ref: 'keys/e2e',
            region: minio.region,
            endpoint: minio.endpoint,
          },
        },
      }));
      fs.writeFileSync(leasePath, JSON.stringify({
        contract_version: 1,
        lease_id: 'lease-e2e',
        workspace: { product: 'awaken', workspace_id: v1Workspace },
        backing_id: 'backing-e2e',
        data_shard_id: 'shard-e2e',
        runtime: { region_id: 'region-e2e', cell_id: 'cell-e2e', cell_incarnation: 'inc-e2e' },
        data_authority_epoch: 1,
        runtime_placement_epoch: 1,
        valid_from_ms: 1,
        expires_at_ms: 4_000_000_000_000,
        state: 'granted',
        access: {
          resources_database: {
            principal_ref: 'principals/e2e',
            connection_secret_ref: 'secrets/db',
            connection_secret_key: 'url',
          },
          files: { identity_ref: 'identities/files' },
        },
        aggregate_version: 1,
      }));
      const pgObjCfg = path.join(root, 'pg-object.toml');
      writePgConfig(pgObjCfg, objDir, pg.urlObject, [
        '[workspace_data]',
        `manifest_file = ${JSON.stringify(manifestPath)}`,
        `access_lease_file = ${JSON.stringify(leasePath)}`,
        `workspace_id = ${JSON.stringify(v1Workspace)}`,
        'runtime_region_id = "region-e2e"',
        'runtime_cell_id = "cell-e2e"',
        'runtime_cell_incarnation = "inc-e2e"',
        'runtime_placement_epoch = 1',
      ]);
      assertOk(
        runAwaken(bin, home, [
          'database', 'migrate', '--config', pgObjCfg,
          '--initialize-installation', '--initialization-reference', 'local-storage-e2e-pg-obj',
        ], minio.env),
        'pre-migrate PostgresObject DB',
      );
      // Dry-run validates blobs for ObjectFileStore (`validate_blobs_for_object_store`)
      assertOk(
        runAwaken(bin, home, [
          'data', 'import', '--dry-run', '--json',
          '--input', portableJsonZip, '--config', pgObjCfg,
        ], minio.env),
        'PostgresObject dry-run blob verification',
      );
      // Real import streams `file_store_blob` rows to real MinIO S3 (`stream_blobs_to_object_store`)
      const objImpSummary = JSON.parse(assertOk(
        runAwaken(bin, home, [
          'data', 'import', '--json',
          '--input', portableJsonZip, '--config', pgObjCfg,
        ], minio.env),
        'PostgresObject SQLite->PG+MinIO import',
      ).stdout);
      assert.ok(objImpSummary.object_blobs >= 1, `expected uploaded MinIO blobs: ${JSON.stringify(objImpSummary)}`);
      // Export back from PG + MinIO S3 into portable archive
      const fromPgObjZip = path.join(root, 'from-pg-object.zip');
      const objExpSummary = JSON.parse(assertOk(
        runAwaken(bin, home, [
          'data', 'export', '--json',
          '--config', pgObjCfg, '--output', fromPgObjZip,
        ], minio.env),
        'PostgresObject PG+MinIO export',
      ).stdout);
      assert.ok(objExpSummary.object_blobs >= 1, `expected exported MinIO blobs: ${JSON.stringify(objExpSummary)}`);
      // Import PG+MinIO export back into clean SQLite dir and verify file content bytes end-to-end
      const objRoundtripSqlite = path.join(root, 'roundtrip-pg-object-sqlite');
      assertOk(
        runAwaken(bin, home, [
          'data', 'import', '--input', fromPgObjZip, '--data-dir', objRoundtripSqlite,
        ]),
        'PostgresObject PG+MinIO -> SQLite import',
      );
      const portObjRt = await availablePort();
      server = spawnProduction(objRoundtripSqlite, portObjRt, {
        identityMode: 'no-login',
        controlSealKey: SEAL_KEY,
        fields: { data_layout: 'v2' },
      });
      await waitForPort(portObjRt);
      await verifySeededData(
        `http://127.0.0.1:${portObjRt}`,
        seeded,
        'PostgresObject (PG+MinIO S3) <-> SQLite round-trip',
        { checkEvents: false, resourcesDbPath: path.join(objRoundtripSqlite, 'state', 'resources.db') },
      );
      await stopServer(server);
      server = null;
      pass('Intersection 3b: real MinIO PostgresObject (PG+S3) <-> SQLite round-trip verified');
    } else {
      console.log(`SKIP PostgresObject MinIO arm: ${MINIO_IMAGE} / ${MC_IMAGE} not present locally`);
    }

    // Self-managed PG import skipping embedded IAM tables
    const pgSmDataDir = path.join(root, 'pg-sm-data');
    const pgSmCfg = path.join(root, 'pg-sm.toml');
    const smWorkspace = readIdentityFile(selfManagedDir, 'platform-workspace-id');
    fs.writeFileSync(pgSmCfg, [
      `data_dir = ${JSON.stringify(pgSmDataDir)}`,
      `expected_platform_workspace_id = ${JSON.stringify(smWorkspace)}`,
      'identity_mode = "no-login"',
      `control_seal_key = ${JSON.stringify(SEAL_KEY)}`,
      `runtime_database_url = ${JSON.stringify(pg.urlSelfManaged)}`,
      `resource_database_url = ${JSON.stringify(pg.urlSelfManaged)}`,
      `catalog_db = ${JSON.stringify(pg.urlSelfManaged)}`,
      `credential_db = ${JSON.stringify(pg.urlSelfManaged)}`,
      `config_db = ${JSON.stringify(pg.urlSelfManaged)}`,
      `admin_db = ${JSON.stringify(pg.urlSelfManaged)}`,
      `data_subject_db = ${JSON.stringify(pg.urlSelfManaged)}`,
      `environment_db = ${JSON.stringify(pg.urlSelfManaged)}`,
      `sessions_db = ${JSON.stringify(pg.urlSelfManaged)}`,
      `captured_content_db = ${JSON.stringify(pg.urlSelfManaged)}`,
    ].join('\n'));
    assertOk(
      runAwaken(bin, home, [
        'database', 'migrate', '--config', pgSmCfg,
        '--initialize-installation', '--initialization-reference', 'local-storage-e2e-pg-sm',
      ]),
      'pre-migrate self-managed Postgres',
    );
    const pgSmOut = assertOk(
      runAwaken(bin, home, ['data', 'import', '--input', smExportWithKey, '--config', pgSmCfg]),
      'portable PG import skipping embedded IAM tables',
    );
    assert.match(pgSmOut.stdout, /skipped iam/iu, `expected skipped iam summary: ${pgSmOut.stdout}`);

    // Import Postgres export back into a clean Layout v2 SQLite directory, boot it, and run SQLite pagination + V2 unknown-time check
    const roundtripSqliteDir = path.join(root, 'roundtrip-sqlite');
    assertOk(
      runAwaken(bin, home, [
        'data', 'import', '--json',
        '--input', pgExportZip, '--data-dir', roundtripSqliteDir,
      ]),
      'portable PG -> SQLite import',
    );
    const portRoundtrip = await availablePort();
    server = spawnProduction(roundtripSqliteDir, portRoundtrip, {
      identityMode: 'no-login',
      controlSealKey: SEAL_KEY,
      fields: { data_layout: 'v2' },
    });
    await waitForPort(portRoundtrip);
    await verifySeededData(`http://127.0.0.1:${portRoundtrip}`, seeded, 'portable SQLite->PG->SQLite round-trip', {
      checkEvents: false,
      resourcesDbPath: path.join(roundtripSqliteDir, 'state', 'resources.db'),
    });
    const roundtripSessionsDb = path.join(roundtripSqliteDir, 'state', 'sessions.db');
    await exerciseSessionPaginationMatrix(`http://127.0.0.1:${portRoundtrip}`, seeded, 'SQLite', {
      setUnknown: (sid) => sqliteQuery(roundtripSessionsDb, `UPDATE managed_session_catalog SET created_at_known = 0 WHERE session_id = '${sid}'`),
      restoreKnown: (sid) => sqliteQuery(roundtripSessionsDb, `UPDATE managed_session_catalog SET created_at_known = 1 WHERE session_id = '${sid}'`),
    });
    await stopServer(server);
    server = null;

    // Fast CLI negative & --config target coverage for data_layout & portable_data_transfer:
    {
    const layoutEdgeRoot = path.join(root, 'layout-transfer-edges');
    fs.mkdirSync(layoutEdgeRoot, { recursive: true });

    // 1. data_layout.rs: ambiguous v1+v2 directory, v1 conflict on v2, v2 conflict on v1
    const ambigDir = path.join(layoutEdgeRoot, 'ambiguous');
    fs.mkdirSync(path.join(ambigDir, 'state'), { recursive: true });
    fs.writeFileSync(path.join(ambigDir, 'sessions.db'), '');
    const ambigRes = runAwaken(bin, home, ['data', 'status', '--data-dir', ambigDir]);
    assert.notEqual(ambigRes.status, 0, 'ambiguous v1+v2 dir must fail');
    assert.match(ambigRes.stderr + ambigRes.stdout, /ambiguous local data directory/iu);

    const v2NoManifest = path.join(layoutEdgeRoot, 'v2-no-manifest');
    fs.mkdirSync(path.join(v2NoManifest, 'state'), { recursive: true });
    const v1ConflictCfg = path.join(layoutEdgeRoot, 'v1-conflict.toml');
    fs.writeFileSync(v1ConflictCfg, [
      `data_dir = ${JSON.stringify(v2NoManifest)}`,
      'data_layout = "v1"',
      'identity_mode = "no-login"',
      `control_seal_key = ${JSON.stringify(SEAL_KEY)}`,
    ].join('\n'));
    const v1ConflictRes = runAwaken(bin, home, [
      'data', 'export', '--config', v1ConflictCfg, '--output', path.join(layoutEdgeRoot, 'unused1.zip'),
    ]);
    assert.notEqual(v1ConflictRes.status, 0, 'data_layout=v1 on v2 dir must fail');
    assert.match(v1ConflictRes.stderr + v1ConflictRes.stdout, /data_layout=v1 conflicts/iu);

    const v1NoManifest = path.join(layoutEdgeRoot, 'v1-no-manifest');
    fs.mkdirSync(v1NoManifest, { recursive: true });
    fs.writeFileSync(path.join(v1NoManifest, 'sessions.db'), '');
    const v2ConflictCfg = path.join(layoutEdgeRoot, 'v2-conflict.toml');
    fs.writeFileSync(v2ConflictCfg, [
      `data_dir = ${JSON.stringify(v1NoManifest)}`,
      'data_layout = "v2"',
      'identity_mode = "no-login"',
      `control_seal_key = ${JSON.stringify(SEAL_KEY)}`,
    ].join('\n'));
    const v2ConflictRes = runAwaken(bin, home, [
      'data', 'export', '--config', v2ConflictCfg, '--output', path.join(layoutEdgeRoot, 'unused2.zip'),
    ]);
    assert.notEqual(v2ConflictRes.status, 0, 'data_layout=v2 on v1 dir must fail');
    assert.match(v2ConflictRes.stderr + v2ConflictRes.stdout, /data_layout=v2 requested for existing v1/iu);

    // 2. portable_data_transfer.rs: unsupported backends (store="fs", agent_object_storage),
    // PG flag/data-dir rejections, URL-file validation, and SQLite --config export/import.
    const fsStoreCfg = path.join(layoutEdgeRoot, 'fs-store.toml');
    fs.writeFileSync(fsStoreCfg, [
      `data_dir = ${JSON.stringify(roundtripSqliteDir)}`,
      'store = "fs"',
      'identity_mode = "no-login"',
      `control_seal_key = ${JSON.stringify(SEAL_KEY)}`,
    ].join('\n'));
    const fsStoreRes = runAwaken(bin, home, [
      'data', 'export', '--config', fsStoreCfg, '--output', path.join(layoutEdgeRoot, 'unused3.zip'),
    ]);
    assert.notEqual(fsStoreRes.status, 0, 'store="fs" export must fail');
    assert.match(fsStoreRes.stderr + fsStoreRes.stdout, /store = "fs"/iu);

    const agentObjCfg = path.join(layoutEdgeRoot, 'agent-obj.toml');
    fs.writeFileSync(agentObjCfg, [
      `data_dir = ${JSON.stringify(roundtripSqliteDir)}`,
      'identity_mode = "no-login"',
      `control_seal_key = ${JSON.stringify(SEAL_KEY)}`,
      '[agent_object_storage]',
      'bucket = "awaken-test-bucket"',
      'region = "us-east-1"',
    ].join('\n'));
    const agentObjRes = runAwaken(bin, home, [
      'data', 'export', '--config', agentObjCfg, '--output', path.join(layoutEdgeRoot, 'unused4.zip'),
    ]);
    assert.notEqual(agentObjRes.status, 0, 'agent_object_storage export must fail');
    assert.match(agentObjRes.stderr + agentObjRes.stdout, /agent_object_storage/iu);

    const pgDataDirRes = runAwaken(bin, home, [
      'data', 'export', '--config', pgSmCfg, '--data-dir', roundtripSqliteDir,
      '--output', path.join(layoutEdgeRoot, 'unused5.zip'),
    ]);
    assert.notEqual(pgDataDirRes.status, 0, 'PG --config + --data-dir must fail');
    assert.match(pgDataDirRes.stderr + pgDataDirRes.stdout, /cannot combine --data-dir with a PostgreSQL/iu);

    const pgCkptRes = runAwaken(bin, home, [
      'data', 'export', '--config', pgSmCfg, '--include-checkpoints',
      '--output', path.join(layoutEdgeRoot, 'unused6.zip'),
    ]);
    assert.notEqual(pgCkptRes.status, 0, 'PG --include-checkpoints must fail');
    assert.match(pgCkptRes.stderr + pgCkptRes.stdout, /include-checkpoints is only supported for local SQLite/iu);

    const pgSealRes = runAwaken(bin, home, [
      'data', 'export', '--config', pgSmCfg, '--include-seal-key',
      '--output', path.join(layoutEdgeRoot, 'unused7.zip'),
    ]);
    assert.notEqual(pgSealRes.status, 0, 'PG --include-seal-key must fail');
    assert.match(pgSealRes.stderr + pgSealRes.stdout, /include-seal-key is only supported for local SQLite/iu);

    const emptyUrlFile = path.join(layoutEdgeRoot, 'empty.url');
    fs.writeFileSync(emptyUrlFile, '   \n');
    const emptyUrlRes = runAwaken(bin, home, [
      'data', 'export', '--database-url-file', emptyUrlFile,
      '--output', path.join(layoutEdgeRoot, 'unused8.zip'),
    ]);
    assert.notEqual(emptyUrlRes.status, 0, 'empty database-url-file must fail');
    assert.match(emptyUrlRes.stderr + emptyUrlRes.stdout, /is empty/iu);

    const badSchemeUrlFile = path.join(layoutEdgeRoot, 'bad.url');
    fs.writeFileSync(badSchemeUrlFile, 'mysql://127.0.0.1/test\n');
    const badSchemeRes = runAwaken(bin, home, [
      'data', 'export', '--database-url-file', badSchemeUrlFile,
      '--output', path.join(layoutEdgeRoot, 'unused9.zip'),
    ]);
    assert.notEqual(badSchemeRes.status, 0, 'non-postgres URL scheme must fail');
    assert.match(badSchemeRes.stderr + badSchemeRes.stdout, /must start with postgres:\/\//iu);

    const missingUrlRes = runAwaken(bin, home, [
      'data', 'export', '--database-url-file', path.join(layoutEdgeRoot, 'does-not-exist.url'),
      '--output', path.join(layoutEdgeRoot, 'unused10.zip'),
    ]);
    assert.notEqual(missingUrlRes.status, 0, 'missing database-url-file must fail');
    assert.match(missingUrlRes.stderr + missingUrlRes.stdout, /read database URL file/iu);

    const sqliteExportCfg = path.join(layoutEdgeRoot, 'sqlite-export.toml');
    fs.writeFileSync(sqliteExportCfg, [
      `data_dir = ${JSON.stringify(roundtripSqliteDir)}`,
      'data_layout = "v2"',
      'identity_mode = "no-login"',
      `control_seal_key = ${JSON.stringify(SEAL_KEY)}`,
    ].join('\n'));
    const sqliteCfgZip = path.join(layoutEdgeRoot, 'sqlite-cfg-export.zip');
    assertOk(
      runAwaken(bin, home, ['data', 'export', '--config', sqliteExportCfg, '--output', sqliteCfgZip]),
      'portable SQLite --config export',
    );
    const sqliteImportTargetDir = path.join(layoutEdgeRoot, 'sqlite-import-target');
    const sqliteImportCfg = path.join(layoutEdgeRoot, 'sqlite-import.toml');
    fs.writeFileSync(sqliteImportCfg, [
      `data_dir = ${JSON.stringify(sqliteImportTargetDir)}`,
      'data_layout = "v2"',
      'identity_mode = "no-login"',
      `control_seal_key = ${JSON.stringify(SEAL_KEY)}`,
    ].join('\n'));
    assertOk(
      runAwaken(bin, home, ['data', 'import', '--input', sqliteCfgZip, '--config', sqliteImportCfg, '--dry-run']),
      'portable SQLite --config --dry-run import',
    );
    pass('layout conflict & portable_data_transfer --config/negative CLI edges verified');
    }

    console.log('E2E PASS: local-storage three-flow hardening (doctor matrix, v1->v2 shared ledger, FsCheckpointStore tamper/retire/FM1/FM8, concurrent --online, PG rollback, MinIO PostgresObject, and V2 unknown-time fail-closed) verified.');
    process.exitCode = 0;
  } catch (err) {
    console.error('E2E FAIL:', err);
    process.exitCode = 1;
  } finally {
    if (server) await stopServer(server);
    stopContainer(pg?.container);
    stopContainer(minio?.container);
    await upstream.close();
    cleanupFixtureTree(root);
  }
}

main();
