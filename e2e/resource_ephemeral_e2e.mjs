// Real-process resource lifecycle for `awaken` no-login/no-storage mode. This
// drives the production ephemeral adapter family (in-memory File/Skill/lifecycle
// plus VolatileMemoryRepository) through public HTTP. IAM is absent; the
// composition root injects one explicit platform Workspace and resource stores
// enforce ownership/state independently.

import assert from 'node:assert/strict';
import {
  FILES_BETA,
  managedFileUploadForm,
  spawnServer,
  stopServer,
  waitForPort,
} from './harness.mjs';

const PORT = Number(process.env.E2E_PORT ?? 38437);
const WORKSPACE = `ephemeral-resource-${process.pid}`;
const OTHER = `ephemeral-resource-other-${process.pid}`;
const MANAGED_BETA = 'managed-agents-2026-04-01';
const MEMORY_BETA = 'agent-memory-2026-07-22';
const SKILLS_BETA = 'skills-2025-10-02';
const sleep = (milliseconds) => new Promise((resolve) => setTimeout(resolve, milliseconds));

function start() {
  return spawnServer('resource-ephemeral', PORT).server;
}

async function ready(child) {
  await waitForPort(PORT, 60_000, child);
}

async function stop(child) {
  await stopServer(child);
}

const scoped = (workspace, tail) =>
  `http://127.0.0.1:${PORT}/v1/workspaces/${workspace}/${tail}`;

async function json(method, workspace, tail, body) {
  // Protocol decision rules: Session/Memory/Skill/File tails select exactly
  // Managed/Memory/Skill/Files beta respectively. Replacement betas are not a
  // union: a missing or cross-family beta rejects before lifecycle behavior.
  const beta = tail.startsWith('sessions')
    ? MANAGED_BETA
    : tail.startsWith('memory_stores')
      ? MEMORY_BETA
      : tail.startsWith('skills')
        ? SKILLS_BETA
        : tail.startsWith('files')
          ? FILES_BETA
          : undefined;
  const response = await fetch(scoped(workspace, tail), {
    method,
    headers: {
      ...(beta === undefined ? {} : { 'anthropic-beta': beta }),
      ...(body === undefined ? {} : { 'content-type': 'application/json' }),
    },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await response.text();
  return { status: response.status, body: text ? JSON.parse(text) : null };
}

async function upload(workspace, content) {
  const response = await fetch(scoped(workspace, 'files'), {
    method: 'POST',
    headers: { 'anthropic-beta': FILES_BETA },
    body: managedFileUploadForm(content, 'input.txt'),
  });
  assert.equal(response.status, 200);
  return response.json();
}

async function uploadSkill(workspace, content) {
  const form = new FormData();
  form.append('display_title', 'Volatile Skill');
  form.append('files[]', new Blob([content], { type: 'text/markdown' }), 'SKILL.md');
  const response = await fetch(scoped(workspace, 'skills'), {
    method: 'POST',
    headers: { 'anthropic-beta': SKILLS_BETA },
    body: form,
  });
  const text = await response.text();
  assert.equal(response.status, 200, `create Skill: ${text}`);
  return JSON.parse(text);
}

async function main() {
  // Test design (ephemeral adapters). Causes: C1=same/different bytes are
  // uploaded within one or two Workspaces; C2=File, Skill, and Repository
  // metadata/content are addressed through logical public ids; C3=an id is
  // requested from the wrong Workspace. Effects: E1=each upload owns a distinct
  // public id despite possible private blob dedupe; E2=all resource families
  // round-trip through one logical adapter contract; E3=C3 is denied.
  // Constraints/invariant: Workspace+logical id owns authorization; private
  // content hashes are neither public identity nor cross-Workspace authority.
  // Decision rules: R1=C1(same scope)+C2=>E1+E2; R2=C1(other scope)+C3=>E3.
  const server = start();
  try {
    await ready(server);

    // Cause/effect decision table for logical File identity:
    // same bytes + same Workspace + distinct upload -> distinct public File ids;
    // same bytes + other Workspace -> distinct id and independent ownership;
    // all three may share one private content-addressed blob, which is not exposed.
    // Constraints/invariant: logical File id plus Workspace, never blob hash,
    // controls public retrieval. Decision rules are the three rows above.
    const file = await upload(WORKSPACE, 'same immutable bytes');
    const duplicate = await upload(WORKSPACE, 'same immutable bytes');
    const otherWorkspaceFile = await upload(OTHER, 'same immutable bytes');
    assert.notEqual(duplicate.id, file.id);
    assert.notEqual(otherWorkspaceFile.id, file.id);
    assert.equal((await json('GET', WORKSPACE, `files/${file.id}`)).body.id, file.id);
    assert.equal((await json('GET', WORKSPACE, `files/${duplicate.id}`)).body.id, duplicate.id);
    assert.equal((await json('GET', OTHER, `files/${otherWorkspaceFile.id}`)).body.id, otherWorkspaceFile.id);
    assert.equal(
      (await fetch(scoped(WORKSPACE, `files/${file.id}/content`))).status,
      400,
      'uploaded inputs are not downloadable Agent artifacts',
    );
    assert.equal((await json('DELETE', WORKSPACE, `files/${file.id}`)).status, 200);
    assert.equal((await fetch(scoped(WORKSPACE, `files/${file.id}/content`))).status, 404);
    assert.equal((await json('GET', WORKSPACE, `files/${duplicate.id}`)).status, 200);
    assert.equal((await json('GET', OTHER, `files/${otherWorkspaceFile.id}`)).status, 200);

    // The no-storage composition still runs the same authorization-independent
    // lifecycle state machine over its in-memory adapter. This Session has no
    // User Event, so the accepted binding has not realized the File and cannot
    // use the idle-only archive command; the durable reclaimer E2E separately
    // proves physical retention for a realized live Session edge.
    // The existing delete lifecycle closes an unused Preparing Session and
    // releases its binding without reading a logically deleted File.
    // | Rule | Session | File | Effect |
    // | R1 | Preparing | live | accept the binding command |
    // | R2 | Preparing | deleted | deny public File; no lazy read grant |
    // | R3 | Preparing/deleting | deleted | delete Session and its intent |
    const heldFile = await upload(WORKSPACE, 'ephemeral session-held bytes');
    const heldSession = await json('POST', WORKSPACE, 'sessions', {
      agent: 'assistant',
      environment_id: 'env_default',
    });
    assert.equal(heldSession.status, 200, JSON.stringify(heldSession.body));
    assert.equal(
      (await json('POST', WORKSPACE, `sessions/${heldSession.body.id}/resources`, {
        type: 'file',
        file_id: heldFile.id,
        mount_path: '/workspace/held.txt',
      })).status,
      200,
    );
    assert.equal((await json('DELETE', WORKSPACE, `files/${heldFile.id}`)).status, 200);
    assert.equal((await json('GET', WORKSPACE, `files/${heldFile.id}`)).status, 404, 'R2 public File is denied');
    assert.equal(
      (await json('DELETE', WORKSPACE, `sessions/${heldSession.body.id}`)).status,
      200,
    );
    assert.equal((await json('GET', WORKSPACE, `sessions/${heldSession.body.id}`)).status, 404, 'R3 Session is deleted');

    const createdStore = await json('POST', WORKSPACE, 'memory_stores', { name: 'volatile' });
    assert.equal(createdStore.status, 200);
    const store = createdStore.body.id;
    // Cause/effect boundary rule: formerly accepted behavior/config paths all
    // terminate as 404; malformed payloads cannot create a hidden extension.
    assert.equal((await json('GET', WORKSPACE, 'memory_stores/missing/config')).status, 404);
    assert.equal((await json('GET', WORKSPACE, `memory_stores/${store}/config_versions/not-a-number`)).status, 404);
    assert.equal(
      (await json('POST', WORKSPACE, `memory_stores/${store}/config`, {
        expected_config_version: 1,
      })).status,
      404,
      'the compatible surface has no resource behavior publication route',
    );
    for (const invalid of ['relative.md', '/', '/a/../b.md', '/a//b.md', '/a/./b.md']) {
      assert.equal(
        (await json('POST', WORKSPACE, `memory_stores/${store}/memories`, {
          path: invalid,
          content: 'invalid',
        })).status,
        400,
        `invalid path ${invalid}`,
      );
    }
    const first = await json('POST', WORKSPACE, `memory_stores/${store}/memories`, {
      path: '/notes/a.md', content: 'alpha',
    });
    assert.equal(first.status, 200);
    const duplicateMemory = await json('POST', WORKSPACE, `memory_stores/${store}/memories`, {
      path: '/notes/a.md', content: 'duplicate',
    });
    assert.equal(duplicateMemory.status, 409, JSON.stringify(duplicateMemory.body));
    const displaced = await json('POST', WORKSPACE, `memory_stores/${store}/memories`, {
      path: '/notes/b.md', content: 'displaced',
    });
    assert.equal(displaced.status, 200);
    assert.notEqual(displaced.body.content_sha256, first.body.content_sha256,
      'two different durable heads provide a real stale digest');
    await json('POST', WORKSPACE, `memory_stores/${store}/memories`, {
      path: '/root.md', content: 'root',
    });
    const prefix = await json('GET', WORKSPACE, `memory_stores/${store}/memories?path_prefix=/notes/`);
    assert.deepEqual(prefix.body.data.map((entry) => entry.path), ['/notes/a.md', '/notes/b.md']);
    const versionsBeforeRejectedUpdate = await json(
      'GET', WORKSPACE, `memory_stores/${store}/memory_versions`,
    );
    assert.equal(
      (await json('POST', WORKSPACE, `memory_stores/${store}/memories/${first.body.id}`, {
        content: 'must-not-commit',
        path: 'relative.md',
        precondition: { type: 'content_sha256', content_sha256: first.body.content_sha256 },
      })).status,
      400,
    );
    const afterInvalidPath = await json(
      'GET', WORKSPACE, `memory_stores/${store}/memories/${first.body.id}`,
    );
    assert.equal(afterInvalidPath.body.path, '/notes/a.md');
    assert.equal(afterInvalidPath.body.content, 'alpha');
    assert.equal(
      (await json('GET', WORKSPACE, `memory_stores/${store}/memory_versions`)).body.data.length,
      versionsBeforeRejectedUpdate.body.data.length,
      'invalid target path rolls back content and history',
    );
    // Memory precondition decision table: M1 malformed digest -> 400 before
    // mutation; M2 valid digest of another head + different target -> 409;
    // M3 old valid digest + already-current content/path -> idempotent 200.
    const malformed = await json(
      'POST', WORKSPACE, `memory_stores/${store}/memories/${first.body.id}`, {
        content: 'alpha', path: '/notes/stale-move.md',
        precondition: { type: 'content_sha256', content_sha256: 'stale' },
      },
    );
    assert.equal(malformed.status, 400, JSON.stringify(malformed.body));
    const staleMove = await json(
      'POST', WORKSPACE, `memory_stores/${store}/memories/${first.body.id}`, {
        content: 'alpha',
        path: '/notes/stale-move.md',
        precondition: { type: 'content_sha256', content_sha256: displaced.body.content_sha256 },
      },
    );
    assert.equal(staleMove.status, 409, JSON.stringify(staleMove.body));
    assert.equal(
      (await json('POST', WORKSPACE, `memory_stores/${store}/memories/missing-memory`, {
        content: 'cannot update an absent head',
      })).status,
      404,
    );
    assert.equal(
      (await json('GET', WORKSPACE, `memory_stores/${store}/memories/${first.body.id}`)).body.path,
      '/notes/a.md',
      'matching content cannot make a stale path mutation idempotent',
    );
    // Projection rule: update defaults to basic (content=null); this rule needs
    // to observe the replacement bytes, so it explicitly selects the full view.
    const updated = await json('POST', WORKSPACE, `memory_stores/${store}/memories/${first.body.id}?view=full`, {
      content: 'beta',
      path: '/notes/b.md',
      precondition: { type: 'content_sha256', content_sha256: first.body.content_sha256 },
    });
    assert.equal(updated.status, 200);
    assert.equal(updated.body.path, '/notes/b.md');
    assert.equal(updated.body.content, 'beta');
    assert.equal(
      (await json('GET', WORKSPACE, `memory_stores/${store}/memory_versions`)).body.data.length,
      versionsBeforeRejectedUpdate.body.data.length + 2,
      'rename-replace appends displaced delete plus one combined head update',
    );
    const idempotent = await json('POST', WORKSPACE, `memory_stores/${store}/memories/${first.body.id}`, {
      content: 'beta', precondition: { type: 'content_sha256', content_sha256: first.body.content_sha256 },
    });
    assert.equal(idempotent.status, 200);
    assert.equal(idempotent.body.memory_version_id, updated.body.memory_version_id);
    const versions = await json('GET', WORKSPACE, `memory_stores/${store}/memory_versions`);
    assert.ok(versions.body.data.some((version) => version.operation === 'deleted'));
    assert.equal((await json('GET', OTHER, `memory_stores/${store}`)).status, 404);
    assert.equal((await json('DELETE', WORKSPACE, `memory_stores/${store}/memories/${first.body.id}`)).status, 200);
    assert.equal((await json('DELETE', WORKSPACE, `memory_stores/${store}`)).status, 200);
    assert.equal(
      (await json('POST', WORKSPACE, `memory_stores/${store}/config`, {
        expected_config_version: 1,
      })).status,
      404,
      'archiving does not expose a removed behavior route',
    );

    // Cause/effect rule: the one ephemeral ResourceComponent deliberately owns
    // all resource adapters, including its canonical InMemorySkillStore; a
    // Skill write therefore succeeds through that same aggregate boundary.
    const skillName = `volatile-skill-${process.pid}`;
    const skill = await uploadSkill(
      WORKSPACE,
      `---\nname: ${skillName}\ndescription: ephemeral\n---\nUse safely.`,
    );
    assert.equal(typeof skill.id, 'string');

    assert.equal((await json('DELETE', OTHER, `files/${otherWorkspaceFile.id}`)).status, 200);
    await sleep(5_500);
    console.log('E2E PASS: ephemeral resource adapters are scoped and share one lifecycle-complete ResourceComponent.');
  } finally {
    await stop(server);
  }
}

main().catch((error) => {
  console.error('E2E FAIL:', error);
  process.exitCode = 1;
});
