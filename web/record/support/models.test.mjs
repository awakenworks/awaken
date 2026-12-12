import assert from "node:assert/strict";
import http from "node:http";
import { test } from "node:test";
import { boundFixturePort, repositoryReviewResponse } from "./models.mjs";
import { REVIEW_SOURCE, verifyReviewSourceFiles, sha256, reviewSourceRead, reviewSourceMetadata } from "./review-source.mjs";
import { BACKEND, createManagedSession } from "./control-plane.mjs";
import { MANAGED_HEADERS } from "./betas.mjs";
import { readFileSync } from "node:fs";

test("recording fixtures use their actual reserved ports", async () => {
  /**
   * Causes: R1 no listener; R2 two concurrent fixtures request port zero;
   * R3 an address is not a TCP socket. Effects: R1/R3 refuse an unusable URL;
   * R2 each advertised port matches its listener and the ports are distinct.
   * A user-pinned port remains Node's ordinary listen(port) contract; no
   * separate allocation registry or fixed-port retry path is introduced.
   */
  const first = http.createServer();
  const second = http.createServer();
  assert.throws(() => boundFixturePort(first), /did not bind/);
  try {
    await Promise.all([first, second].map((server) => new Promise((resolve, reject) => {
      server.once("error", reject);
      server.listen(0, "127.0.0.1", resolve);
    })));
    assert.equal(boundFixturePort(first), first.address().port);
    assert.equal(boundFixturePort(second), second.address().port);
    assert.notEqual(boundFixturePort(first), boundFixturePort(second));
    assert.throws(() => boundFixturePort({ address: () => "fixture.sock" }), /did not bind/);
  } finally {
    await Promise.all([first, second].map((server) => new Promise((resolve) => server.close(resolve))));
  }
});

const sources = REVIEW_SOURCE.files.map((file) => ({ ...file,
  source: readFileSync(new URL(`../../../${file.path}`, import.meta.url), "utf8") }));
const sourcePacket = { revision: "abcdef123456", entry: REVIEW_SOURCE.entry,
  files: sources.map(({ path, toolPath, source }) => ({ path, toolPath,
    sha256: sha256(source) })) };
const expectedMetadataRefs = [
  { path: "examples/application/managed.mjs", toolPath: "/mnt/session/uploads/mnt/files/managed.mjs", sha256: sha256(sources[0].source) },
  { path: "examples/application/support.mjs", toolPath: "/mnt/session/uploads/mnt/files/support.mjs", sha256: sha256(sources[1].source) },
];
const readResult = (index) => ({ type: "tool_result", tool_use_id: `toolu_recording_source_read_${index}`, content: sources[index].source });
const reviewPayload = (results = [], packet = sourcePacket) => ({
  system: [{ type: "text", text: `Source packet: ${JSON.stringify(packet)}` }],
  messages: [{ role: "user", content: results }],
});

test("controlled review reads every real application dependency before proposing its protected write", async () => {
  // DT-PACKET P1 no result -> entry read; P2 only entry result -> helper read;
  // P3 both actual results -> one proposed write carrying BOTH path/digests;
  // P4 actual write result -> final handoff. This is a deterministic protocol
  // fixture, not provider review quality; 04 independently hashes actual reads.
  // DT-METADATA M1 complete packet -> the same three wire strings and every
  // literal path/toolPath/digest in order, without input mutation. M2 quoted,
  // backslashed and Unicode coordinates -> lossless JSON text, not coercion.
  // M3 the shared Session transport preserves encoded AND deliberately raw
  // metadata/headers; Native, not this helper, rejects invalid wire values.
  // M5 the current complete two-file value is 353<=512 chars with 3<=16 pairs;
  // no API limit, source coordinate or independent read oracle is weakened.
  const before = structuredClone(sourcePacket);
  const metadata = reviewSourceMetadata(sourcePacket);
  assert.deepEqual(Object.keys(metadata), ["repository_revision", "source_entry", "source_files"]);
  assert.equal(metadata.repository_revision, "abcdef123456");
  assert.equal(metadata.source_entry, "examples/application/managed.mjs");
  assert.ok(Object.values(metadata).every((value) => typeof value === "string"));
  assert.deepEqual(JSON.parse(metadata.source_files), expectedMetadataRefs);
  assert.equal(metadata.source_files.length, 353);
  assert.ok([...metadata.source_files].length <= 512);
  assert.ok(Object.keys(metadata).length <= 16);
  assert.deepEqual(sourcePacket, before);

  const quoted = { revision: 'revision"\\版本', entry: 'nested/"entry"\\入口.mjs',
    files: [{ path: 'nested/"source"\\资料.mjs', toolPath: '/mnt/"source"\\资料.mjs', sha256: "a".repeat(64) }] };
  const quotedBefore = structuredClone(quoted);
  const quotedMetadata = reviewSourceMetadata(quoted);
  assert.equal(quotedMetadata.repository_revision, 'revision"\\版本');
  assert.equal(quotedMetadata.source_entry, 'nested/"entry"\\入口.mjs');
  assert.deepEqual(JSON.parse(quotedMetadata.source_files), [
    { path: 'nested/"source"\\资料.mjs', toolPath: '/mnt/"source"\\资料.mjs', sha256: "a".repeat(64) },
  ]);
  assert.deepEqual(quoted, quotedBefore);

  const requests = [];
  const headers = MANAGED_HEADERS;
  const page = { request: { post: async (url, options) => {
    requests.push({ url, ...options });
    return { ok: () => true, json: async () => ({ id: "metadata-transport-fixture" }) };
  } } };
  await createManagedSession(page, { agent: "reviewer", metadata }, headers);
  assert.deepEqual(requests[0], { url: BACKEND + "/v1/sessions", headers,
    data: { environment_id: "env_default", agent: "reviewer", metadata } });
  for (const rawMetadata of [
    { source_files: sourcePacket.files }, { raw: { nested: true } },
    { source_files: "{" }, {},
  ]) {
    await createManagedSession(page, { agent: "reviewer", metadata: rawMetadata }, headers);
    assert.equal(requests.at(-1).data.metadata, rawMetadata);
    assert.equal(requests.at(-1).headers, headers);
  }

  verifyReviewSourceFiles(sources);
  const first = repositoryReviewResponse(reviewPayload());
  assert.equal(first.name, "read");
  assert.equal(first.input.file_path, REVIEW_SOURCE.files[0].toolPath);
  const next = repositoryReviewResponse(reviewPayload([readResult(0)]));
  assert.equal(next.name, "read");
  assert.equal(next.input.file_path, REVIEW_SOURCE.files[1].toolPath);
  const write = repositoryReviewResponse(reviewPayload([readResult(0), readResult(1)]));
  assert.equal(write.name, "write");
  for (const file of sourcePacket.files) {
    assert.ok(write.input.content.includes(file.path));
    assert.ok(write.input.content.includes(file.sha256));
  }
  const done = repositoryReviewResponse(reviewPayload([readResult(0), readResult(1),
    { type: "tool_result", tool_use_id: write.id, content: "actual controlled write result" }]));
  assert.match(done.text, /Repository checked[\s\S]*Approval[\s\S]*Artifact/);
});

test("controlled review refuses missing or changed dependencies and unsuccessful read evidence", () => {
  // DT-PACKET N1 missing helper/wrong relative import/removed create -> false
  // premise before Session setup. N2 foreign path/bad digest -> no read/write
  // proposal; N3 failed, duplicated or out-of-order result -> no verified Ask.
  // DT-METADATA M4: the formatter is not a repair/validation authority.
  // Missing/invalid files stay visible to the wire/readback guards; foreign,
  // truncated and reordered packets retain their exact difference from the
  // independent complete refs. 04's raw-string/one-parse/equality checkpoint
  // rejects those results rather than silently replacing them with this packet.
  assert.equal(reviewSourceMetadata({ ...sourcePacket, files: undefined }).source_files, undefined);
  assert.equal(reviewSourceMetadata({ ...sourcePacket, files: "invalid refs" }).source_files, '"invalid refs"');
  for (const refs of [
    sourcePacket.files.slice(0, 1),
    sourcePacket.files.map((file, index) => index ? file : { ...file, path: "foreign/entry.mjs" }),
    sourcePacket.files.map((file, index) => index ? file : { ...file, toolPath: "/foreign/tool/path" }),
    sourcePacket.files.map((file, index) => index ? file : { ...file, sha256: "0".repeat(64) }),
    [...sourcePacket.files].reverse(),
  ]) {
    const metadata = reviewSourceMetadata({ ...sourcePacket, files: refs });
    assert.deepEqual(JSON.parse(metadata.source_files), refs);
    assert.notDeepEqual(JSON.parse(metadata.source_files), expectedMetadataRefs);
  }

  for (const files of [sources.slice(0, 1),
    sources.map((file, index) => index ? file : { ...file, source: file.source.replace("'./support.mjs'", "'./other.mjs'") }),
    sources.map((file, index) => !index ? file : { ...file, source: file.source.replace("await client.beta.sessions.create(", "await client.beta.sessions.retrieve(") })]) {
    assert.throws(() => verifyReviewSourceFiles(files), /verified premise/);
  }
  for (const files of [sourcePacket.files.slice(0, 1),
    sourcePacket.files.map((file, index) => index ? { ...file, toolPath: "/other/file" } : file),
    sourcePacket.files.map((file, index) => index ? { ...file, sha256: "unknown" } : file)]) {
    assert.throws(() => repositoryReviewResponse(reviewPayload([], { ...sourcePacket, files })), /exact readonly/);
  }
  assert.throws(() => repositoryReviewResponse(reviewPayload([{ ...readResult(0), is_error: true }])), /failed/);
  assert.throws(() => repositoryReviewResponse(reviewPayload([readResult(0), readResult(0)])), /ambiguous/);
  assert.throws(() => repositoryReviewResponse(reviewPayload([readResult(1)])), /earlier read/);
});

test("verified source review requires the exact successful readonly result bytes", () => {
  // DT-READ: positive exact call+text+digest -> verified result; missing result
  // or wrong requested path -> incomplete, never Ask; error/nontext/mismatch
  // -> explicit refusal. The test invokes 04's SAME pure event/hash projection.
  const source = { ...sources[0], sha256: sha256(sources[0].source) };
  const read = { type: "agent.tool_use", id: "observed-entry-read", name: "read", input: { file_path: source.toolPath } };
  const result = { type: "agent.tool_result", tool_use_id: read.id, content: [{ type: "text", text: source.source }] };
  assert.equal(reviewSourceRead(source, [read, result]).result, result);
  assert.equal(reviewSourceRead(source, [read]).result, undefined);
  assert.equal(reviewSourceRead(source, [{ ...read, input: { file_path: "/wrong/file" } }, result]).result, undefined);
  for (const invalid of [{ ...result, is_error: true }, { ...result, content: [] },
    { ...result, content: [{ type: "image", data: "not source text" }] },
    { ...result, content: [{ type: "text", text: `${source.source}changed` }] }]) {
    assert.throws(() => reviewSourceRead(source, [read, invalid]), /exact pinned source/);
  }
});
