// Deterministic (no API key) resource-plane HTTP e2e (ADR-0038): exercises the
// Files API and memory-store API surfaces of awaken-server directly through
// the official Anthropic TypeScript SDK, with no model in the loop. This complements
// the live-model `managed_resources_e2e.mjs` (which proves mount/read/write/harvest
// with a real model) by covering the pure request/response paths — metadata, raw
// input-download denial, empty + unknown scopes, memory create/read, and the 404s — that a model
// run does not deterministically reach.
//
// Runs in the default (keyless) coverage arm, so it always contributes to the
// resource-surface coverage figure.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import Anthropic, { toFile } from '@anthropic-ai/sdk';
import { withRealServer, pass } from './harness.mjs';

const sdkVersion = process.env.AWAKEN_MANAGED_SDK_PACKAGE_VERSION
  || JSON.parse(readFileSync(new URL('./node_modules/@anthropic-ai/sdk/package.json', import.meta.url), 'utf8')).version;
const isLegacyBetaFiles = /^0\./u.test(sdkVersion);

const MEMORY_HEADERS = { 'anthropic-beta': 'agent-memory-2026-07-22' };

async function request(baseUrl, method, route, body) {
  const response = await fetch(`${baseUrl}${route}`, {
    method,
    headers: {
      ...(route.startsWith('/v1/memory_stores') ? MEMORY_HEADERS : {}),
      ...(body === undefined ? {} : { 'content-type': 'application/json' }),
    },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await response.text();
  let value = text;
  try { value = JSON.parse(text); } catch {}
  return { status: response.status, body: value };
}

async function main() {
  try {
    await withRealServer('echo', Number(process.env.E2E_PORT), async (baseUrl) => {
      const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: baseUrl });

      // ── Files API: upload → metadata → input-download denial → idempotency ─────
      const body = 'resource-plane-fixture-bytes';
      const up = await client.beta.files.upload({
        file: await toFile(Buffer.from(body), 'fixture.txt'),
      });
      assert.ok(up.id, 'upload returns a content id');
      assert.equal(up.size_bytes, body.length, 'upload reports byte size');
      pass(`file uploaded: ${up.id.slice(0, 12)} (${up.size_bytes} bytes)`);

      // Metadata projection decision: C1 an uploaded input has no Session
      // scope; C2 the selected exact SDK owns its generated Beta selector and
      // capability. E1 under 0.x (files-api-2025-04-14 or ?beta=true), the
      // typed Beta response carries `scope:null`; under 1.18+ (wire-identical
      // to GA without a beta selector), GA omits the Beta-only scope field.
      const meta = await client.beta.files.retrieveMetadata(up.id);
      assert.equal(meta.id, up.id);
      assert.equal(meta.size_bytes, body.length);
      assert.equal(meta.type, 'file');
      if (isLegacyBetaFiles) {
        assert.equal(
          Object.hasOwn(meta, 'scope'),
          true,
          'the legacy Beta File contract retains explicit Session scope metadata',
        );
        assert.equal(meta.scope, null, 'an uploaded Workspace input has no Session scope');
      } else {
        assert.equal(
          Object.hasOwn(meta, 'scope'),
          false,
          'wire-identical 1.18+ Files metadata omits the legacy Beta-only scope field',
        );
      }
      assert.equal(meta.downloadable, false);
      pass('file metadata reflects stored size');

      // File download decision table:
      // R1 uploaded input (downloadable=false) -> 400, bytes stay host-private;
      // R2 harvested artifact (downloadable=true) -> exact bytes (covered by the
      // resource/full-chain E2E); R3 unknown/deleted id -> 404 below.
      await assert.rejects(
        () => client.beta.files.download(up.id),
        (error) => error?.status === 400 && String(error).includes('not downloadable'),
        'an uploaded input is not a downloadable Agent artifact',
      );
      pass('uploaded input download fails closed');

      // Identity/dedup decision table:
      // R4 same bytes + no idempotency key -> distinct public File records while
      // the private immutable blob may deduplicate; R5 same command key -> one
      // logical record (covered at the FileApplication owner).
      const up2 = await client.beta.files.upload({
        file: await toFile(Buffer.from(body), 'again.txt'),
      });
      assert.notEqual(up2.id, up.id, 'equal bytes do not collapse distinct public File identities');
      pass('equal uploads keep distinct public identities over private blob deduplication');

      // A missing id is a 404.
      await assert.rejects(
        () => client.beta.files.retrieveMetadata('blob_does_not_exist'),
        (e) => String(e).includes('404'),
        'unknown file id is a 404',
      );
      pass('unknown file id → 404');

      // ── files.list scoping: Workspace-global inputs vs Session artifacts ────────
      // R6 omitted scope -> all active Workspace Files; R7 exact unknown Session
      // scope -> empty. Listing is a pure catalog query and never scans a sandbox.
      const noScope = [];
      for await (const f of client.beta.files.list()) noScope.push(f);
      assert.deepEqual(
        new Set(noScope.map((file) => file.id)),
        new Set([up.id, up2.id]),
        'no scope_id lists active Workspace input Files',
      );
      const unknownScope = [];
      for await (const f of client.beta.files.list({ scope_id: 'sesn_absent' })) {
        unknownScope.push(f);
      }
      assert.equal(unknownScope.length, 0, 'unknown scope ⇒ empty list');
      pass('files.list separates Workspace-global inputs from exact Session scope');

      const deletedFile = await request(baseUrl, 'DELETE', `/v1/files/${up.id}`);
      assert.equal(deletedFile.status, 200);
      assert.equal(deletedFile.body.type, 'file_deleted');
      await assert.rejects(
        () => client.beta.files.retrieveMetadata(up.id),
        (e) => String(e).includes('404'),
        'logical File deletion denies reads before asynchronous reclamation',
      );
      assert.equal((await request(baseUrl, 'DELETE', `/v1/files/${up.id}`)).status, 404);
      assert.equal(
        (await client.beta.files.retrieveMetadata(up2.id)).id,
        up2.id,
        'deleting one logical File does not delete another identity over the same blob',
      );
      assert.equal((await request(baseUrl, 'DELETE', `/v1/files/${up2.id}`)).status, 200);
      pass('file deletion commits immediate logical denial and is idempotently absent');

      // ── MemoryStore: catalog patch + CAS heads + versions + redaction + delete ─
      const mem = await client.post('/v1/memory_stores', {
        headers: MEMORY_HEADERS,
        body: {
          name: 'embedded-memory',
          description: 'initial',
          metadata: { phase: 'created', remove_me: 'yes' },
        },
      });
      assert.ok(mem.id?.startsWith('memstore_'), 'memory store gets a memstore_ id');
      const read = await client.get(`/v1/memory_stores/${mem.id}`, { headers: MEMORY_HEADERS });
      assert.equal(read.id, mem.id);
      assert.equal(read.content, undefined, 'store definition does not duplicate mutable content');
      assert.equal(read.size_bytes, undefined);
      const memories = await client.get(`/v1/memory_stores/${mem.id}/memories`, {
        headers: MEMORY_HEADERS,
      });
      assert.deepEqual(memories.data, [], 'a fresh memory store has no memory heads');
      pass(`memory store created and reads back empty: ${mem.id}`);

      const stores = await request(baseUrl, 'GET', '/v1/memory_stores');
      assert.equal(stores.status, 200);
      assert.ok(stores.body.data.some((store) => store.id === mem.id));
      const patched = await request(baseUrl, 'POST', `/v1/memory_stores/${mem.id}`, {
        description: 'updated',
        metadata: { phase: 'updated', remove_me: null },
      });
      assert.equal(patched.status, 200);
      assert.equal(patched.body.description, 'updated');
      assert.deepEqual(patched.body.metadata, { phase: 'updated' });

      assert.equal(
        (await request(baseUrl, 'POST', `/v1/memory_stores/${mem.id}/memories`, {
          content: 'missing path',
        })).status,
        400,
      );
      const created = await request(baseUrl, 'POST', `/v1/memory_stores/${mem.id}/memories`, {
        path: '/fact.md',
        content: 'embedded v1',
      });
      assert.equal(created.status, 200);
      const memoryId = created.body.id;
      const initialSha = created.body.content_sha256;
      assert.equal(
        (await request(baseUrl, 'POST', `/v1/memory_stores/${mem.id}/memories`, {
          path: '/fact.md',
          content: 'duplicate path',
        })).status,
        409,
      );
      assert.equal(
        (await request(baseUrl, 'POST', `/v1/memory_stores/${mem.id}/memories/${memoryId}`, {
          content: 'stale must not win',
          precondition: { type: 'content_sha256', content_sha256: '0'.repeat(64) },
        })).status,
        409,
      );
      const updated = await request(
        baseUrl,
        'POST',
        `/v1/memory_stores/${mem.id}/memories/${memoryId}`,
        {
          path: '/renamed.md',
          content: 'embedded v2',
          precondition: { type: 'content_sha256', content_sha256: initialSha },
        },
      );
      assert.equal(updated.status, 200);
      assert.equal(updated.body.path, '/renamed.md');
      const basic = await request(
        baseUrl,
        'GET',
        `/v1/memory_stores/${mem.id}/memories?path_prefix=/&view=basic`,
      );
      assert.equal(basic.status, 200);
      assert.equal(basic.body.data[0].content, null);
      assert.equal(
        (await request(baseUrl, 'GET', `/v1/memory_stores/${mem.id}/memories/${memoryId}`)).status,
        200,
      );

      const versions = await request(
        baseUrl,
        'GET',
        `/v1/memory_stores/${mem.id}/memory_versions`,
      );
      assert.equal(versions.status, 200);
      assert.ok(versions.body.data.length >= 2);
      const firstVersion = versions.body.data[0].id;
      assert.equal(
        (await request(
          baseUrl,
          'GET',
          `/v1/memory_stores/${mem.id}/memory_versions/${firstVersion}`,
        )).status,
        200,
      );
      const redacted = await request(
        baseUrl,
        'POST',
        `/v1/memory_stores/${mem.id}/memory_versions/${firstVersion}/redact`,
      );
      assert.equal(redacted.status, 200);
      assert.equal(redacted.body.content, null);
      assert.notEqual(redacted.body.redacted_at, null);

      assert.equal(
        (await request(
          baseUrl,
          'DELETE',
          `/v1/memory_stores/${mem.id}/memories/${memoryId}`,
        )).status,
        200,
      );
      assert.equal(
        (await request(baseUrl, 'GET', `/v1/memory_stores/${mem.id}/memories/${memoryId}`)).status,
        404,
      );

      const archived = await request(baseUrl, 'POST', `/v1/memory_stores/${mem.id}/archive`);
      assert.equal(archived.status, 200);
      assert.notEqual(archived.body.archived_at, null);
      assert.equal(
        (await request(baseUrl, 'POST', `/v1/memory_stores/${mem.id}/memories`, {
          path: '/denied.md',
          content: 'must not write',
        })).status,
        404,
      );
      assert.equal((await request(baseUrl, 'DELETE', `/v1/memory_stores/${mem.id}`)).status, 200);
      assert.equal(
        (await request(baseUrl, 'GET', `/v1/memory_stores/${mem.id}/memories`)).status,
        404,
      );
      pass('embedded MemoryStore preserves CAS, version, redaction, and lifecycle invariants');

      await assert.rejects(
        () => client.get('/v1/memory_stores/memstore_absent', { headers: MEMORY_HEADERS }),
        (e) => String(e).includes('404'),
        'unknown memory store is a 404',
      );
      pass('unknown memory store → 404');
    });

    console.log('E2E PASS: resource-plane HTTP surface (files + memory-store) verified deterministically.');
    process.exitCode = 0;
  } catch (err) {
    console.error('E2E FAIL:', err);
    process.exitCode = 1;
  }
}

main();
