// Freeze file + memory_store resources into a session, then exercise realization.
// The default deterministic scenario owns the Workdir tier: it can realize writable
// Memory but cannot OS-enforce a read-only File, so that combination must fail closed
// before inference. Namespace/container happy paths are covered by their substrate
// suites. Deterministic, CI-safe.

import assert from 'node:assert/strict';
import Anthropic, { toFile } from '@anthropic-ai/sdk';
import {
  assertPermanentRunAdmissionRefusal,
  pass,
  waitForSessionEventReceipt,
  waitForValue,
  withRealServer,
} from './harness.mjs';

const BETAS = ['managed-agents-2026-04-01'];
const MEMORY_BETAS = ['agent-memory-2026-07-22'];
const MEMORY_HEADERS = { 'anthropic-beta': MEMORY_BETAS[0] };

async function main() {
  await withRealServer('echo', Number(process.env.E2E_PORT), async (base, upstream) => {
    const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: base });

    // Supply: a content-addressed file + a memory store.
    const file = await client.beta.files.upload({
      file: await toFile(Buffer.from('mounted file bytes'), 'doc.txt'),
      betas: BETAS,
    });
    assert.ok(file.id, 'file uploaded');
    const mem = await client.post('/v1/memory_stores', {
      body: { name: 'resource-mount-memory' },
      headers: MEMORY_HEADERS,
    });
    assert.ok(mem.id, 'memory store created');

    // Resource realization decision table:
    // R1 valid File+Memory bindings -> create/freeze succeeds;
    // R2 Workdir + required read-only File -> turn fails before inference;
    // R3 Workdir + writable Memory only -> turn runs;
    // R4 archived frozen Memory -> next turn is refused before inference.
    const session = await client.beta.sessions.create({
      agent: 'assistant',
      environment_id: 'env_default',
      resources: [
        { type: 'file', file_id: file.id, mount_path: '/workspace/doc.txt' },
        { type: 'memory_store', memory_store_id: mem.id },
      ],
      betas: BETAS,
    });
    assert.ok(session.id.startsWith('sesn_'), `session with resources: ${session.id}`);
    pass('session froze file + memory_store bindings');

    const modelRequestsBeforeDeny = upstream.requests.length;
    assert.deepEqual(
      (await client.get(`/v1/memory_stores/${mem.id}/memories`, { headers: MEMORY_HEADERS })).data,
      [],
      'R2 starts with an empty MemoryStore',
    );
    // R2a the admitted batch returns the original unprocessed receipt.
    // R2b Workdir's permanent read-only File refusal settles that receipt
    // without a model/tool effect or a MemoryStore mutation.
    const deniedReceipt = await client.beta.sessions.events.send(session.id, {
      events: [{ type: 'user.message', content: [{ type: 'text', text: 'work with the files' }] }],
      betas: BETAS,
    });
    await assertPermanentRunAdmissionRefusal({
      client,
      sessionId: session.id,
      receipt: deniedReceipt.data[0],
      betas: BETAS,
      expectedReason: /read-only mount .* requested but backend does not enforce read-only/u,
      description: 'R2b denied read-only activation',
    });
    assert.equal(upstream.requests.length, modelRequestsBeforeDeny, 'R2b no Provider request');
    assert.deepEqual(
      (await client.get(`/v1/memory_stores/${mem.id}/memories`, { headers: MEMORY_HEADERS })).data,
      [],
      'R2b denied activation does not mutate the bound MemoryStore',
    );
    pass('Workdir settled the read-only refusal without execution effects');

    const memorySession = await client.beta.sessions.create({
      agent: 'assistant',
      environment_id: 'env_default',
      resources: [{ type: 'memory_store', memory_store_id: mem.id }],
      betas: BETAS,
    });
    // C1=exact writable-Memory receipt; C2=reply+terminal. E1=C2 after C1.
    // K: negative mount/lifecycle effects retain their durable User receipts;
    // only this success path waits for reply+terminal. Decision M1 C1&&!C2=>
    // retry; M2 C1+C2=>assert execution.
    const receipt = await client.beta.sessions.events.send(memorySession.id, {
      events: [{ type: 'user.message', content: [{ type: 'text', text: 'work with memory' }] }],
      betas: BETAS,
    });
    const receiptId = receipt.data[0]?.id;
    assert.equal(typeof receiptId, 'string', 'M1 exact writable-Memory User Event receipt');
    const { events: listed } = await waitForSessionEventReceipt(
      client,
      memorySession.id,
      receiptId,
      BETAS,
      ({ delta }) => delta.some((event) => event.type === 'agent.message')
        && delta.some((event) => event.type === 'session.status_idle'),
      'M1 writable-Memory Run to commit',
    );
    const events = listed.map((event) => event.type);
    assert.ok(events.includes('agent.message'), `the writable Memory turn ran: ${events}`);
    pass('the Session ran with its writable frozen Memory binding');

    // Lifecycle state is deliberately live. Archiving the store must deny the
    // next use even though the immutable frozen binding still exists.
    const existingResources = [];
    for await (const resource of client.beta.sessions.resources.list(memorySession.id, { betas: BETAS })) {
      existingResources.push(resource);
    }
    assert.ok(existingResources.some((resource) => resource.memory_store_id === mem.id),
      'R4 starts with an active binding to the original MemoryStore');
    const archivedMemory = await client.beta.memoryStores.archive(mem.id, { betas: MEMORY_BETAS });
    assert.ok(archivedMemory.archived_at, 'R4 archived MemoryStore lifecycle state');
    const modelRequestsBeforeArchiveDeny = upstream.requests.length;
    // Archived-resource causes: C1=the next User batch is durably admitted;
    // C2=the frozen binding names an archived MemoryStore. R4a admits the exact
    // unprocessed receipt. R4b the permanent lifecycle refusal settles it
    // without inference. R4c verified terminal cleanup clears the active
    // Session resources, while the original MemoryStore stays archived.
    const archiveDeniedReceipt = await client.beta.sessions.events.send(memorySession.id, {
      events: [{ type: 'user.message', content: [{ type: 'text', text: 'try archived memory' }] }],
      betas: BETAS,
    });
    await assertPermanentRunAdmissionRefusal({
      client,
      sessionId: memorySession.id,
      receipt: archiveDeniedReceipt.data[0],
      betas: BETAS,
      expectedReason: /resource .* is not active \(Archived\)/u,
      description: 'R4b archived Resource reuse',
    });
    assert.equal(upstream.requests.length, modelRequestsBeforeArchiveDeny, 'R4b no Provider request');
    await waitForValue(
      async () => {
        const resources = [];
        for await (const resource of client.beta.sessions.resources.list(memorySession.id, { betas: BETAS })) {
          resources.push(resource);
        }
        return resources;
      },
      (resources) => resources.length === 0,
      'R4c verified terminal cleanup releases the active resources',
    );
    const retainedStore = await client.beta.memoryStores.retrieve(mem.id, { betas: MEMORY_BETAS });
    assert.equal(retainedStore.archived_at, archivedMemory.archived_at, 'R4c original archive timestamp');
    pass('archived Resource reuse refused inference and released the Session binding');

    // A missing file reference fails the mount closed.
    const bad = await fetch(`${base}/v1/sessions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'anthropic-beta': BETAS[0] },
      body: JSON.stringify({
        agent: 'assistant',
        resources: [{ type: 'file', file_id: 'file_does_not_exist', mount_path: '/x' }],
      }),
    });
    assert.ok(bad.status >= 400, `a missing file resource fails the create (got ${bad.status})`);
    pass('mounting a missing file resource fails closed');
  });
  console.log('E2E PASS: file + memory_store resource mounting into a session.');
  process.exitCode = 0;
}

main().catch((err) => {
  console.error('E2E FAIL:', err);
  process.exitCode = 1;
});
