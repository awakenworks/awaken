import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const packageRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const defaultCoveragePath = path.resolve(
  packageRoot,
  '../../contracts/anthropic-managed/operation-coverage.generated.json',
);

function concretePath(template, operationID) {
  const suffix = encodeURIComponent(`qualification-missing-${operationID.replaceAll('.', '-')}`);
  return template.replaceAll('{}', suffix);
}

// Collection endpoints whose official SDK signature requires a query parameter
// (for example `policy` on `beta.userProfiles.eligibilityLists.list`). Probing
// the bare path exercises their deterministic 4xx validation partition instead
// of assuming an unfiltered 200 list.
const REQUIRED_QUERY_COLLECTION_READS = new Set([
  'beta.userProfiles.eligibilityLists.list',
]);

function isCollectionRead(operation) {
  return operation.method === 'GET'
    && !operation.path.includes('{}')
    && !REQUIRED_QUERY_COLLECTION_READS.has(operation.id);
}

export function buildDeployedProbePlan(coverage) {
  assert.equal(coverage.schema_version, 2, 'unsupported operation coverage schema');
  const seen = new Set();
  const gaProjectedBetaResources = new Set();
  for (const resource of new Set(coverage.operations.map((operation) => operation.resource))) {
    const betaOperations = coverage.operations.filter(
      (operation) => operation.resource === resource && operation.id.startsWith('beta.'),
    );
    const hasGaSurface = coverage.operations.some(
      (operation) => operation.resource === resource
        && !operation.id.startsWith('beta.') && !operation.id.startsWith('documented.'),
    );
    if (hasGaSurface && betaOperations.length > 0 && betaOperations.some(
      (operation) => operation.betas.length === 0,
    )) {
      gaProjectedBetaResources.add(resource);
    }
  }
  return coverage.operations.map((operation) => {
    assert.ok(!seen.has(operation.id), `duplicate deployed probe ${operation.id}`);
    seen.add(operation.id);
    const documentedTunnel = operation.id.startsWith('documented.organizationTunnels.');
    const beta = operation.betas.length > 0 ? operation.betas.join(',') : undefined;
    assert.ok(
      beta || gaProjectedBetaResources.has(operation.resource) || !operation.id.startsWith('beta.'),
      `${operation.id}: no public beta policy`,
    );
    return {
      ...operation,
      path: `${concretePath(operation.path, operation.id)}${
        operation.transport_query ? `?${operation.transport_query}` : ''
      }`,
      beta,
      auth: operation.resource === 'tunnels' && !documentedTunnel ? 'bearer' : 'api_key',
      expectedClass: isCollectionRead(operation) ? 'collection' : 'error',
    };
  });
}

function responseShape(body) {
  if (body === null || typeof body !== 'object' || Array.isArray(body)) return typeof body;
  const shape = { keys: Object.keys(body).sort() };
  if (Array.isArray(body.data)) shape.data = 'array';
  if ('has_more' in body) shape.has_more = typeof body.has_more;
  if ('next_page' in body) shape.next_page = body.next_page === null ? 'null' : typeof body.next_page;
  if (body.error && typeof body.error === 'object') {
    shape.error = {
      keys: Object.keys(body.error).sort(),
      type: body.error.type,
      message: body.error.message,
    };
  }
  return shape;
}

function assertCanonicalResponse(probe, status, body, targetName) {
  const observed = `status=${status} body=${JSON.stringify(body)}`;
  assert.ok(status < 500, `${targetName}/${probe.id}: public operation returned ${observed}`);
  if (probe.expectedClass === 'collection') {
    assert.equal(status, 200, `${targetName}/${probe.id}: collection read; ${observed}`);
    assert.ok(Array.isArray(body?.data), `${targetName}/${probe.id}: collection data; ${observed}`);
    return;
  }
  assert.ok(
    status >= 400 && status < 500,
    `${targetName}/${probe.id}: negative partition; ${observed}`,
  );
  assert.equal(body?.type, 'error', `${targetName}/${probe.id}: error envelope type; ${observed}`);
  assert.equal(
    typeof body?.error?.type,
    'string',
    `${targetName}/${probe.id}: error kind; ${observed}`,
  );
  assert.equal(
    typeof body?.error?.message,
    'string',
    `${targetName}/${probe.id}: error message; ${observed}`,
  );
}

export function assertManagedResponseContext({
  requestID,
  workspaceID,
  expectedWorkspaceID,
  seenRequestIDs,
  label,
}) {
  // Response coordinates are scalar protocol fields. A proxy that duplicates
  // either field commonly exposes a comma-joined value through Fetch/Node; it
  // must not be mistaken for one valid SDK identity.
  const one = (value, name) => {
    assert.ok(
      typeof value === 'string' && value.trim().length > 0 && !value.includes(','),
      `${label}: official SDK response context requires exactly one non-empty ${name}`,
    );
    return value.trim();
  };
  const normalizedRequestID = one(requestID, 'request-id');
  const normalizedWorkspaceID = one(workspaceID, 'anthropic-workspace-id');
  if (seenRequestIDs) {
    assert.ok(
      !seenRequestIDs.has(normalizedRequestID),
      `${label}: request-id must identify exactly one response`,
    );
    seenRequestIDs.add(normalizedRequestID);
  }
  if (expectedWorkspaceID !== undefined) {
    assert.ok(
      normalizedWorkspaceID === expectedWorkspaceID,
      `${label}: response workspace must equal authenticated workspace`,
    );
  }
  return { requestID: true, workspaceID: true };
}

async function executeProbe(probe, target, fetchImpl, seenRequestIDs) {
  const headers = {
    accept: 'application/json',
    'anthropic-version': '2023-06-01',
  };
  if (probe.beta) headers['anthropic-beta'] = probe.beta;
  if (probe.auth === 'bearer') headers.authorization = `Bearer ${target.tunnelAccessToken}`;
  else headers['x-api-key'] = target.apiKey;
  const request = { method: probe.method, headers, signal: AbortSignal.timeout(15_000) };
  if (!['GET', 'HEAD', 'DELETE'].includes(probe.method)) {
    headers['content-type'] = 'application/json';
    // A syntactically malformed document is an operation-independent negative
    // witness. `{}` is valid for defaultable resources such as User Profiles,
    // while malformed JSON must fail before every JSON mutation and also
    // exercises the media-type boundary of multipart operations. Bodyless
    // actions still reject their generated absent resource identifiers.
    request.body = '{';
  }
  const response = await fetchImpl(new URL(probe.path, target.baseURL), request);
  const responseContext = assertManagedResponseContext({
    requestID: response.headers.get('request-id'),
    workspaceID: response.headers.get('anthropic-workspace-id'),
    expectedWorkspaceID: target.workspaceId,
    seenRequestIDs,
    label: `${target.name}/${probe.id}`,
  });
  const contentType = response.headers.get('content-type')?.split(';', 1)[0].trim().toLowerCase();
  assert.ok(
    contentType === 'application/json' || contentType?.endsWith('+json'),
    `${target.name}/${probe.id}: expected JSON media type, received ${contentType ?? 'absent'}`,
  );
  const text = await response.text();
  let body = null;
  if (text) {
    try {
      body = JSON.parse(text);
    } catch (error) {
      assert.fail(`${target.name}/${probe.id}: non-JSON response: ${error.message}`);
    }
  }
  assertCanonicalResponse(probe, response.status, body, target.name);
  return {
    id: probe.id,
    status: response.status,
    responseContext,
    shape: responseShape(body),
  };
}

export function compareDeployedResults(actual, reference) {
  assert.deepEqual(
    actual.map(({ id }) => id),
    reference.map(({ id }) => id),
    'actual and reference operation order',
  );
  for (let index = 0; index < actual.length; index += 1) {
    assert.deepEqual(actual[index], reference[index], `${actual[index].id}: differential semantics`);
  }
}

export async function exerciseDeployedOperationSweep({
  actual,
  reference,
  coverage,
  coveragePath = defaultCoveragePath,
  fetchImpl = fetch,
  actualSeenRequestIDs = new Set(),
  referenceSeenRequestIDs = new Set(),
}) {
  const contract = coverage ?? JSON.parse(fs.readFileSync(coveragePath, 'utf8'));
  const probes = buildDeployedProbePlan(contract);
  const run = async (target, seenRequestIDs) => {
    assert.ok(target?.baseURL && target?.apiKey, `${target?.name ?? 'target'} credentials`);
    assert.ok(target.tunnelAccessToken, `${target.name} Tunnel bearer`);
    assert.ok(seenRequestIDs instanceof Set, `${target.name} request identity ledger`);
    if (target.workspaceId !== undefined) {
      assert.ok(
        typeof target.workspaceId === 'string'
          && target.workspaceId.length > 0
          && target.workspaceId === target.workspaceId.trim(),
        `${target.name} Workspace identity`,
      );
    }
    const results = [];
    for (const probe of probes) {
      results.push(await executeProbe(probe, target, fetchImpl, seenRequestIDs));
    }
    return results;
  };
  const actualResults = await run(actual, actualSeenRequestIDs);
  if (reference) {
    compareDeployedResults(actualResults, await run(reference, referenceSeenRequestIDs));
  }
  return actualResults;
}
