// Durable Skill bundle + Session pin end to end.
//
// This drives the production management composition: the edge resolves the
// Workspace and enforces resource actions, while the Skill repository sees only
// that trusted Workspace coordinate. It proves binary-safe bundles, one-time
// Session resolution, logical version retirement, and restart rehydration.
//
// Test design. Causes: C1=a binary-safe Skill v1 is published and selected
// exactly or by latest; C2=v2 supersedes it; C3=the process restarts; C4=the
// durable aggregate is corrupt; C5=the fixture explicitly selects self-managed
// IAM so its admin authoring proof is local and deterministic.
// Effects: E1=old Sessions retain v1 while new
// Sessions resolve v2; E2=bundle bytes and exact version survive restart;
// E3=C4 fails closed before projection/execution; E4=the Managed filesystem
// prompt advertises only metadata/path, the model loads the frozen body through
// `read`, and no list_skills/Skill parallel path is used; E5=unrelated Cloud IAM
// cannot affect this Resource test. Constraints/invariant: one Skill aggregate
// plus each Session's frozen pin own version selection.
// Decision rules: S1=C1=>E1(v1); S2=C1+C2=>old-v1/new-v2;
// S3=S2+C3=>E2; S4=C4=>E3; S5=C1+filesystem tools=>E4; S6=C5=>E5.
// S7=S1/S2/S3 + native OnToolUse => reply through `read` while the durable
// Environment remains unmaterialized, including a bundle with binary support.
// The exact Session aggregate is observed after the receipt-scoped Run settles;
// a fast HTTP create or a stale earlier reply cannot satisfy this rule.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import Anthropic from '@anthropic-ai/sdk';
import { SKILLS_BETA, dbFilePath, pass, readIdentityFile, skillsDirPath, spawnServer, stopServer, waitForPort, waitForSessionEventReceipt } from './harness.mjs';
import { sqliteScalar } from './sqlite.mjs';

const PORT = Number(process.env.E2E_PORT ?? 38237);
const BETAS = ['managed-agents-2026-04-01'];
const SEAL_KEY = '00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff';
const AGENT = 'skill-pin-agent';
const V1 = 'PINNED_SKILL_V1_7119';
const V2 = 'CURRENT_SKILL_V2_8120';
const BINARY = Uint8Array.from([0, 159, 146, 150, 255, 13, 0, 10]);
let adminToken = '';
let environmentId;

function skillMarkdown(marker) {
  return `---\nname: greet\ndescription: deterministic pinned skill\n---\n${marker}`;
}

async function request(baseUrl, method, route, body) {
  const skillHeaders = route === '/v1/skills' || route.startsWith('/v1/skills/')
    ? { 'anthropic-beta': SKILLS_BETA }
    : {};
  const response = await fetch(`${baseUrl}${route}`, {
    method,
    headers: {
      ...skillHeaders,
      authorization: `Bearer ${adminToken}`,
      ...(body === undefined ? {} : { 'content-type': 'application/json' }),
    },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const bytes = new Uint8Array(await response.arrayBuffer());
  const text = new TextDecoder().decode(bytes);
  let value = text;
  try { value = JSON.parse(text); } catch {}
  return { status: response.status, body: value, bytes };
}

async function uploadBundle(baseUrl, route, marker, binary = undefined) {
  const form = new FormData();
  form.append('file', new Blob([skillMarkdown(marker)], { type: 'text/markdown' }), 'SKILL.md');
  if (binary !== undefined) {
    form.append('file', new Blob([binary], { type: 'application/octet-stream' }), 'assets/data.bin');
  }
  const response = await fetch(`${baseUrl}${route}`, {
    method: 'POST',
    headers: {
      'anthropic-beta': SKILLS_BETA,
      authorization: `Bearer ${adminToken}`,
    },
    body: form,
  });
  const body = await response.json().catch(() => ({}));
  assert.equal(response.status, 200, `${route}: ${JSON.stringify(body)}`);
  return body;
}

async function publishAgent(baseUrl, skillId) {
  const config = {
    id: AGENT,
    system: 'Use the selected skill.',
    max_steps: 8,
    model: { id: 'management-skills' },
    tools: [],
    plugins: [],
    plugin_config: {},
    skills: [{ id: skillId }],
  };
  const put = await request(baseUrl, 'PUT', `/v1/config/agents/${AGENT}`, config);
  assert.equal(put.status, 200, `agent config stored: ${JSON.stringify(put.body)}`);
  const published = await request(baseUrl, 'POST', `/v1/config/agents/${AGENT}/publish`);
  assert.equal(published.status, 200, `agent config published: ${JSON.stringify(published.body)}`);
  assert.equal(published.body.installed, true, 'agent publication installed');
}

async function createSession(client, skillSelection = undefined) {
  return client.beta.sessions.create({
    agent: skillSelection === undefined ? AGENT : {
      id: AGENT,
      type: 'agent_with_overrides',
      skills: skillSelection,
    },
    environment_id: environmentId,
    betas: BETAS,
  });
}

async function runAndReadLastReply(client, sessionId, text) {
  // Skill-pin Run rule S1: C1=the Session retains earlier history; C2=this send
  // returns one exact User Event receipt; C3=the frozen Skill Run settles after
  // admission. Effects: E1=C2 becomes processed; E2=a later Agent Message and
  // Session idle belong to this Run; E3=older replies cannot satisfy the pin
  // assertion. S1(C1+C2+C3)->E1+E2+E3. Constraints/invariant: the exact
  // accepted Event fences observations to this Run and frozen Skill pin.
  const receipt = await client.beta.sessions.events.send(sessionId, {
    events: [{ type: 'user.message', content: [{ type: 'text', text }] }],
    betas: BETAS,
  });
  const acceptedId = receipt.data[0]?.id;
  assert.equal(typeof acceptedId, 'string', 'S1 exact accepted User Event id');
  const { delta: events } = await waitForSessionEventReceipt(
    client,
    sessionId,
    acceptedId,
    BETAS,
    ({ delta }) => delta.some((event) => event.type === 'agent.message')
      && delta.some((event) => event.type === 'session.status_idle'),
    `S1 Skill Run for ${JSON.stringify(text)} to settle`,
    { timeoutMs: 120_000, pollMs: 100 },
  );
  const replies = events.filter((event) => event.type === 'agent.message');
  assert.ok(replies.length > 0, `session emitted a new agent message for ${JSON.stringify(text)}`);
  return { reply: JSON.stringify(replies.at(-1).content), events };
}

function onlySkillAggregate(storageDir) {
  const root = skillsDirPath(storageDir);
  const files = fs.readdirSync(root, { withFileTypes: true })
    .filter((entry) => entry.isDirectory())
    .flatMap((workspace) => fs.readdirSync(path.join(root, workspace.name), { withFileTypes: true })
      .filter((entry) => entry.isFile() && entry.name.endsWith('.json'))
      .map((entry) => path.join(root, workspace.name, entry.name)));
  assert.equal(files.length, 1, `one durable Skill aggregate exists: ${JSON.stringify(files)}`);
  return files[0];
}

async function assertCorruptAggregateRejected(baseUrl, aggregatePath, clean, label, mutate) {
  const damaged = structuredClone(clean);
  mutate(damaged);
  fs.writeFileSync(aggregatePath, JSON.stringify(damaged));
  try {
    const response = await request(baseUrl, 'GET', `/v1/skills/${clean.definition.id}/versions/2`);
    assert.equal(response.status, 500, `${label} fails closed: ${JSON.stringify(response.body)}`);
    assert.match(
      JSON.stringify(response.body),
      /invalid persisted Skill aggregate/u,
      `${label} reports repository corruption`,
    );
  } finally {
    fs.writeFileSync(aggregatePath, JSON.stringify(clean));
  }
}

async function main() {
  const managementDir = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-skill-pin-mgmt-'));
  const homeDir = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-skill-pin-home-'));
  const configDir = path.join(homeDir, '.awaken');
  fs.mkdirSync(configDir, { recursive: true });
  fs.writeFileSync(path.join(configDir, 'config.toml'), [
    `data_dir = ${JSON.stringify(managementDir)}`,
    `control_seal_key = ${JSON.stringify(SEAL_KEY)}`,
    'identity_mode = "self-managed"',
    'sandbox_tier = "local"',
    '',
  ].join('\n'));
  const env = {
    HOME: homeDir,
  };
  let server = null;
  try {
    // Lifetime A: publish v1, freeze it into a Session, then publish v2.
    const first = spawnServer('management-skills', PORT, env);
    server = first.server;
    await waitForPort(PORT);
    adminToken = readIdentityFile(managementDir, 'admin-token');
    let client = new Anthropic({ apiKey: adminToken, baseURL: first.baseUrl });

    const environment = await client.beta.environments.create({
      name: 'pinned-skill-on-tool-use', config: { type: 'self_hosted' }, betas: BETAS,
    });
    environmentId = environment.id;

    const policy = await request(first.baseUrl, 'POST', '/v1/awaken/sandbox-execution-policies', {
      id: `skill-lazy-${process.pid}`, config: {}, provisioning: 'on_tool_use', disabled: false,
    });
    assert.equal(policy.status, 201, JSON.stringify(policy.body));
    const bound = await request(first.baseUrl, 'POST', `/v1/awaken/environments/${environmentId}/sandbox-execution-policy`, {
      policy_id: policy.body.id, version: policy.body.version,
    });
    assert.equal(bound.status, 200, JSON.stringify(bound.body));
    const assertNoSandbox = (sessionId) => {
      const phase = sqliteScalar(dbFilePath(managementDir, 'sessions.db'),
        "SELECT json_extract(aggregate_json, '$.aggregate.environment.phase') FROM managed_session WHERE session_id = ?",
        sessionId);
      assert.equal(phase, 'unmaterialized', `S7 pinned read must not create Sandbox for ${sessionId}`);
    };

    const created = await uploadBundle(first.baseUrl, '/v1/skills', V1, BINARY);
    const skillId = created.id;
    assert.match(skillId, /^skill_[0-9a-f]{16}$/u, 'multipart upload returned a stable catalog id');

    const binary = await request(
      first.baseUrl,
      'GET',
      `/v1/skills/${skillId}/versions/1/files/assets/data.bin`,
    );
    assert.equal(binary.status, 200, 'support file is retrievable');
    assert.deepEqual(binary.bytes, BINARY, 'support file is binary-safe');
    pass('full binary Skill bundle persisted without UTF-8 coercion');

    await publishAgent(first.baseUrl, skillId);
    const pinned = await createSession(client);
    const firstRun = await runAndReadLastReply(client, pinned.id, 'use the frozen skill');
    const firstReply = firstRun.reply;
    assert.ok(firstReply.includes(V1), `the Session resolved Skill v1: ${firstReply}`);
    const firstToolNames = firstRun.events
      .filter((event) => event.type === 'agent.tool_use')
      .map((event) => event.name);
    assert.deepEqual(firstToolNames, ['read'], 'filesystem Skill is loaded through its advertised path');
    assert.ok(!firstToolNames.includes('list_skills') && !firstToolNames.includes('Skill'),
      'filesystem Skill delivery exposes no parallel semantic activation path');
    assertNoSandbox(pinned.id);

    const version2 = await uploadBundle(
      first.baseUrl,
      `/v1/skills/${skillId}/versions`,
      V2,
    );
    assert.equal(version2.version, '2', 'v2 appended monotonically');

    // Causes: the published Agent selects `latest`, while a create-time override
    // selects exact v1 after v2 exists. Constraint: the override replaces the
    // root Agent list and resolution occurs once before preparation. Effects:
    // P1 latest -> v2; P2 exact "1" -> v1; both persist immutable pins.
    const exactV1 = await createSession(client, [{
      type: 'custom', skill_id: skillId, version: '1',
    }]);
    const { reply: exactReply } = await runAndReadLastReply(client, exactV1.id, 'use exact version one');
    assert.ok(exactReply.includes(V1), `P2 exact selector resolved v1 after v2 existed: ${exactReply}`);
    assert.ok(!exactReply.includes(V2), 'P2 exact selector did not drift to latest');
    assertNoSandbox(exactV1.id);
    pass('create-time exact custom Skill selector replaces latest and pins v1');

    const retired = await request(
      first.baseUrl,
      'DELETE',
      `/v1/skills/${skillId}/versions/1`,
    );
    assert.equal(retired.status, 200, `v1 retired: ${JSON.stringify(retired.body)}`);
    const hidden = await request(first.baseUrl, 'GET', `/v1/skills/${skillId}/versions/1`);
    assert.equal(hidden.status, 404, 'retired v1 is hidden from the management API');
    pass('v1 retired from management views after v2 publication');

    // Lifetime B: old Session reloads its durable v1 pin; a new Session selects v2.
    await stopServer(first.server);
    server = null;
    const second = spawnServer('management-skills', PORT, env);
    server = second.server;
    await waitForPort(PORT);
    client = new Anthropic({ apiKey: adminToken, baseURL: second.baseUrl });

    const { reply: restoredReply } = await runAndReadLastReply(client, pinned.id, 'use it again after restart');
    assert.ok(restoredReply.includes(V1), 'rehydrated old Session still loads retained v1 bytes');
    assert.ok(!restoredReply.includes(V2), 'old Session did not drift to current v2');
    assertNoSandbox(pinned.id);

    const current = await createSession(client);
    const { reply: currentReply } = await runAndReadLastReply(client, current.id, 'use the current skill');
    assert.ok(currentReply.includes(V2), 'new Session resolves current v2');
    assert.ok(!currentReply.includes(V1), 'new Session does not select retired v1');
    assertNoSandbox(current.id);
    pass('S7 exact and latest Skill reads complete before Sandbox, including cold restart');
    pass('restart preserves old Session pin while a new Session selects v2');

    // The repository must reject damaged durable state before either its API or
    // runtime can project it. Exercise every persisted aggregate invariant through
    // the real HTTP composition, restoring the valid bytes between faults.
    const aggregatePath = onlySkillAggregate(managementDir);
    const cleanAggregate = JSON.parse(fs.readFileSync(aggregatePath, 'utf8'));
    const corruptions = [
      ['Workspace identity mismatch', (value) => { value.definition.workspace_id = 'forged'; }],
      ['Skill identity mismatch', (value) => { value.definition.id = 'forged'; }],
      ['empty version history', (value) => { value.versions = {}; }],
      ['last version drift', (value) => { value.definition.last_version = 99; }],
      ['unknown retired version', (value) => { value.retired_versions.push(99); }],
      ['no visible version', (value) => { value.retired_versions = [1, 2]; }],
      ['latest version drift', (value) => { value.definition.latest_version = 1; }],
      ['zero version', (value) => {
        value.versions = { 0: { ...value.versions['2'], version: 0 }, 1: value.versions['1'] };
        value.definition.last_version = 1;
        value.definition.latest_version = 0;
      }],
      ['version key drift', (value) => { value.versions['2'].version = 1; }],
      ['version owner drift', (value) => { value.versions['2'].skill_id = 'forged'; }],
      ['empty bundle', (value) => { value.versions['2'].files = []; }],
      ['missing SKILL.md', (value) => { value.versions['2'].files[0].path = 'README.md'; }],
      ['bundle content changed', (value) => {
        const content = value.versions['2'].files[0].content;
        content[content.length - 1] ^= 1;
      }],
    ];
    for (const [label, mutate] of corruptions) {
      await assertCorruptAggregateRejected(
        second.baseUrl,
        aggregatePath,
        cleanAggregate,
        label,
        mutate,
      );
    }
    fs.writeFileSync(aggregatePath, '{');
    try {
      const malformed = await request(second.baseUrl, 'GET', `/v1/skills/${skillId}/versions/2`);
      assert.equal(malformed.status, 500, 'malformed aggregate JSON fails closed');
      assert.match(JSON.stringify(malformed.body), /malformed JSON/u);
    } finally {
      fs.writeFileSync(aggregatePath, JSON.stringify(cleanAggregate));
    }
    const forgedPath = path.join(path.dirname(aggregatePath), '00.json');
    fs.writeFileSync(forgedPath, JSON.stringify(cleanAggregate));
    try {
      const poisonedList = await request(second.baseUrl, 'GET', '/v1/skills');
      assert.equal(poisonedList.status, 500, 'aggregate under a forged filesystem key fails closed');
      assert.match(JSON.stringify(poisonedList.body), /filesystem key/u);
    } finally {
      fs.rmSync(forgedPath, { force: true });
    }
    pass('all durable Skill aggregate corruption is rejected at the repository boundary');

    // A cold process must not trust a stale in-memory catalog. Cause/effect table:
    // C1 immutable stored bytes are corrupt; C2 startup synchronizes the canonical
    // Skill lifecycle reference index. C1+C2 => E1 reject startup before listening
    // or model execution, E2 preserve the repository-corruption taxonomy already
    // proven through the live read boundary above, and E3 make neither retained-pin
    // nor fresh-resolution traffic reachable. Invalid client input would be 400;
    // this is durable damage and therefore prevents a partially initialized server.
    await stopServer(second.server);
    server = null;
    const damaged = structuredClone(cleanAggregate);
    const retainedContent = damaged.versions['1'].files[0].content;
    retainedContent[retainedContent.length - 1] ^= 1;
    fs.writeFileSync(aggregatePath, JSON.stringify(damaged));
    const third = spawnServer('management-skills', PORT, env);
    server = third.server;
    await assert.rejects(
      waitForPort(PORT),
      /server exited before it listened/u,
      'cold startup rejects the corrupt retained bundle before serving traffic',
    );
    assert.equal(third.server.exitCode, 101, 'corrupt durable Skill state is a terminal startup error');
    await stopServer(third.server);
    server = null;
    pass('restart rejects corrupt Skill state before retained or newly resolved Sessions can run');

    console.log('E2E PASS: binary bundle + exact pin + restart and corruption fail-closed.');
  } finally {
    if (server) await stopServer(server);
    fs.rmSync(managementDir, { recursive: true, force: true });
    fs.rmSync(homeDir, { recursive: true, force: true });
  }
}

main().catch((error) => {
  console.error('E2E FAIL:', error);
  process.exitCode = 1;
});
