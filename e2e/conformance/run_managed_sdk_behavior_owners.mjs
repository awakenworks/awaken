// Execute every distinct real-process scenario that owns an official Managed
// SDK operation. The operation-to-owner relation is derived from the canonical
// generated SDK ledger by managed_ts_sdk_method_manifest.mjs; this runner owns
// no second resource list, method list, or package-script copy.

import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import {
  existsSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import path, { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import {
  AWAKEN_BIN_ENV,
  SCENARIO_HOST_BIN_ENV,
  cargoExecutable,
  cargoScenarioHostBundle,
} from '../cargo_binary.mjs';
import { extractOperationsFromPackageRoot } from '../../packages/managed-sdk-oracle/src/extract-operations.mjs';
import {
  auditRequestTypesFromPackageRoot,
  extractRequestContractsFromPackageRoot,
  extractResponseContractsFromPackageRoot,
} from '../../packages/managed-sdk-oracle/src/extract-wire-contracts.mjs';
import { resolveSdkPackage } from '../../packages/managed-sdk-oracle/src/package-source.mjs';
import { officialBetaResourceProjection } from '../../packages/managed-sdk-oracle/src/conformance/resource-projection.mjs';
import { projectWireResponseContracts } from '../../packages/managed-sdk-oracle/src/conformance/wire-response-projection.mjs';
import {
  managedTsMethodManifestForOperations,
  managedTsSdkHelperMethods,
} from './managed_ts_sdk_method_manifest.mjs';
import {
  MANAGED_SDK_RESPONSE_FINGERPRINT_KEY,
  assertOwnerOperationReceipts,
} from './managed_sdk_operation_receipts.mjs';
import { managedSdkOwnerProcessEnvironment } from './managed_sdk_process_environment.mjs';

const E2E = resolve(import.meta.dirname, '..');
const TSX_CLI = resolve(E2E, 'node_modules/tsx/dist/cli.mjs');
const RECEIPT_HOOK = resolve(import.meta.dirname, 'managed_sdk_receipt_hook.mjs');
const PACKAGE_HOOK = resolve(import.meta.dirname, 'managed_sdk_package_hook.mjs');
const BASE_OWNER_PROCESS_ENVIRONMENT = managedSdkOwnerProcessEnvironment(process.env, E2E);
const RECEIPT_NODE_OPTIONS = [
  process.env.NODE_OPTIONS,
  `--import=${PACKAGE_HOOK}`,
  `--import=${RECEIPT_HOOK}`,
]
  .filter(Boolean)
  .join(' ');
const candidateModule = process.env.ANTHROPIC_SDK_CONFORMANCE_CANDIDATE;
const candidateVersion = process.env.ANTHROPIC_SDK_CONFORMANCE_CANDIDATE_VERSION;
const configuredPackageRoot = process.env.ANTHROPIC_SDK_RUNTIME_PACKAGE_ROOT;
const expectedVersion = candidateVersion ?? process.env.AWAKEN_MANAGED_SDK_EXPECTED_VERSION;
const historicalMode = process.env.AWAKEN_MANAGED_SDK_HISTORICAL_SUBSET ?? '0';
assert.match(historicalMode, /^(?:0|1)$/u, 'historical SDK subset mode must be 0 or 1');
const historicalSubset = historicalMode === '1';
if (candidateModule || candidateVersion) {
  assert.equal(
    candidateModule,
    '@anthropic-ai/sdk-candidate',
    'candidate behavior owners require the reviewed exact package alias',
  );
  assert.match(
    candidateVersion ?? '',
    /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/u,
    'candidate behavior owners require one exact reviewed version',
  );
}
if (candidateVersion && !configuredPackageRoot) {
  throw new Error('candidate behavior owners require ANTHROPIC_SDK_RUNTIME_PACKAGE_ROOT');
}
if (candidateVersion && historicalSubset) {
  throw new Error('a candidate SDK cannot use the historical operation-subset rule');
}
if (configuredPackageRoot && !expectedVersion) {
  throw new Error('a configured behavior-owner root requires one exact expected SDK version');
}
const sdkRoot = realpathSync(
  configuredPackageRoot ?? resolve(E2E, 'node_modules/@anthropic-ai/sdk'),
);
const sdkManifest = JSON.parse(readFileSync(resolve(sdkRoot, 'package.json'), 'utf8'));
if (expectedVersion && sdkManifest.version !== expectedVersion) {
  throw new Error(
    `behavior-owner root ${sdkManifest.version} does not match ${expectedVersion}`,
  );
}
const sdkVersion = sdkManifest.version;
const scope = JSON.parse(readFileSync(resolve(
  E2E,
  '../packages/managed-sdk-oracle/config/scope.json',
), 'utf8'));
const extractedOperations = extractOperationsFromPackageRoot(sdkRoot, scope);
assert.equal(
  extractedOperations.version,
  sdkVersion,
  'selected operation source must belong to the selected SDK manifest',
);
const selectedOperations = extractedOperations.operations;
auditRequestTypesFromPackageRoot(
  sdkRoot,
  scope,
  selectedOperations.map(({ id }) => id),
);
const responseContracts = extractResponseContractsFromPackageRoot(
  sdkRoot,
  scope,
  selectedOperations.map(({ id }) => id),
);
const requestContracts = extractRequestContractsFromPackageRoot(
  sdkRoot,
  scope,
  selectedOperations.map(({ id }) => id),
);
const sdkModule = await import(pathToFileURL(path.join(sdkRoot, 'index.mjs')));
const helperMethods = managedTsSdkHelperMethods(new sdkModule.default({
  apiKey: 'behavior-owner-helper-inventory', // awaken-allow(secret):
}));

// Derive operation-local negative capability evidence from every admitted SDK,
// rather than maintaining a Files/Skills header list in the test harness. This
// matters at the 0.121 -> 0.122 change point: a caller-supplied legacy header
// must not make a query-only candidate request look generated-correct. Betas
// belonging to another operation family remain orthogonal and are allowed.
const anchorConfig = JSON.parse(readFileSync(resolve(
  E2E,
  '../packages/managed-sdk-oracle/config/anchors.json',
), 'utf8'));
const oracle = JSON.parse(readFileSync(resolve(
  E2E,
  '../contracts/anthropic-managed/upstream-oracle.generated.json',
), 'utf8'));
const canonicalRoot = resolveSdkPackage(oracle.current.module).root;
const currentOperations = extractOperationsFromPackageRoot(canonicalRoot, scope).operations;
const operationBetaUniverse = new Map();
for (const root of [
  ...anchorConfig.anchors.map(({ module }) => resolveSdkPackage(module).root),
  sdkRoot,
]) {
  for (const operation of extractOperationsFromPackageRoot(root, scope).operations) {
    const values = operationBetaUniverse.get(operation.id) ?? new Set();
    for (const beta of operation.betas) values.add(beta);
    operationBetaUniverse.set(operation.id, values);
  }
}
// Every SDK executes its exact generated request code. Identical request
// coordinates receive the declaration-derived additive wire contract because
// the API never versions by User-Agent. A changed beta capability selects a
// distinct public projection. This applies equally to historical anchors and
// a forward candidate whose response declaration changed in place.
const currentResponseContracts = extractResponseContractsFromPackageRoot(
  canonicalRoot,
  scope,
  selectedOperations.map(({ id }) => id),
);
const wireResponseContracts = projectWireResponseContracts({
  selectedOperations,
  currentOperations,
  selectedResponseContracts: responseContracts,
  currentResponseContracts,
});
function requestParamProperties(operationID) {
  const params = requestContracts[operationID]?.parameters.find(
    ({ name }) => name === 'params' || name === 'query',
  );
  const names = new Set();
  const collect = (value) => {
    if (value?.kind === 'object') {
      for (const key of Object.keys(value.properties)) names.add(key);
    } else if (value?.kind === 'union') {
      for (const variant of value.variants) collect(variant);
    }
  };
  collect(params?.value);
  return names;
}
const behaviorManifest = managedTsMethodManifestForOperations(selectedOperations, {
  allowHistoricalSubset: historicalSubset,
  helperMethods,
  responseContracts,
  wireResponseContracts,
}).map((operation) => {
  if (!operation.method) return operation;
  const selectedBetas = new Set(operation.betas);
  const betaMirrorId = operation.sdkMethod.startsWith('beta.')
    ? operation.sdkMethod
    : `beta.${operation.sdkMethod}`;
  const familyBetas = new Set([
    ...(operationBetaUniverse.get(operation.sdkMethod) ?? []),
    ...(operationBetaUniverse.get(betaMirrorId) ?? []),
  ]);
  // Historical `user-profiles-2026-09-04` sits between anchors 0.121.0 (08-18)
  // and 1.18.0 (GA) and selects the legacy `trust_grants` projection.
  if (familyBetas.has('user-profiles-2026-08-18')) {
    familyBetas.add('user-profiles-2026-09-04');
  }
  const forbiddenBetas = [...familyBetas]
    .filter((beta) => !selectedBetas.has(beta))
    .sort();
  const ownParams = requestParamProperties(operation.sdkMethod);
  const forbidAnyBeta = !operation.sdkMethod.startsWith('beta.')
    && operation.betas.length === 0
    && !ownParams.has('betas');
  const forbiddenQueryKeys = !operation.sdkMethod.startsWith('beta.')
    && operation.method === 'GET'
    && Object.hasOwn(requestContracts, betaMirrorId)
    ? [...requestParamProperties(betaMirrorId)]
      .filter((key) => key !== 'betas' && !ownParams.has(key))
      .sort()
    : [];
  return Object.freeze({
    ...operation,
    forbidAnyBeta,
    forbiddenBetas: Object.freeze(forbiddenBetas),
    forbiddenQueryKeys: Object.freeze(forbiddenQueryKeys),
  });
});
const skillsProjection = officialBetaResourceProjection(selectedOperations, 'skills').projection;
const selectedUserProfiles = officialBetaResourceProjection(selectedOperations, 'userProfiles');
const userProfilesProjection = selectedUserProfiles.projection === 'ga'
  ? 'ga'
  : selectedUserProfiles.capability === 'user-profiles-2026-03-24'
    ? 'legacy'
    : 'current';
function requestOwnsProperty(operationID, property) {
  const params = requestContracts[operationID]?.parameters.find(({ name }) => name === 'params');
  const owns = (value) => value?.kind === 'object'
    ? Object.hasOwn(value.properties, property)
    : value?.kind === 'union' && value.variants.some(owns);
  return owns(params?.value);
}
const userProfilesRelationship = requestOwnsProperty('beta.userProfiles.create', 'relationship');
const userProfilesOnboardedAt = requestOwnsProperty(
  'beta.userProfiles.create',
  'external_user_onboarded_at',
);
const userProfilesOrderBy = requestOwnsProperty('beta.userProfiles.list', 'order_by');
const userProfilesExternalDetails = requestOwnsProperty(
  'beta.userProfiles.create',
  'external_user_details',
);
const selectedOperationIDs = new Set(selectedOperations.map(({ id }) => id));
const owners = [...new Set(behaviorManifest.map(({ owner }) => owner))].sort();
const OWNER_TIMEOUT_MS = Number(process.env.AWAKEN_MANAGED_OWNER_TIMEOUT_MS ?? 180_000);
if (!Number.isSafeInteger(OWNER_TIMEOUT_MS) || OWNER_TIMEOUT_MS <= 0) {
  throw new Error('AWAKEN_MANAGED_OWNER_TIMEOUT_MS must be a positive safe integer');
}

const repositoryRoot = resolve(E2E, '..');
async function executeOwner(owner, receiptFile, resolutionFile, ownerEnvironment) {
  const args = owner.endsWith('.ts') ? [TSX_CLI, owner] : [owner];
  await new Promise((resolveOwner, rejectOwner) => {
    const child = spawn(process.execPath, args, {
      cwd: E2E,
      env: {
        ...ownerEnvironment,
        AWAKEN_MANAGED_SDK_RECEIPT_FILE: receiptFile,
        AWAKEN_MANAGED_SDK_PACKAGE_ROOT: sdkRoot,
        AWAKEN_MANAGED_SDK_PACKAGE_VERSION: sdkVersion,
        AWAKEN_MANAGED_SDK_RESOLUTION_FILE: resolutionFile,
        AWAKEN_MANAGED_SDK_SKILLS_PROJECTION: skillsProjection,
        AWAKEN_MANAGED_SDK_USER_PROFILES_PROJECTION: userProfilesProjection,
        AWAKEN_MANAGED_SDK_USER_PROFILES_RELATIONSHIP: userProfilesRelationship ? '1' : '0',
        AWAKEN_MANAGED_SDK_USER_PROFILES_ONBOARDED_AT: userProfilesOnboardedAt ? '1' : '0',
        AWAKEN_MANAGED_SDK_USER_PROFILES_ORDER_BY: userProfilesOrderBy ? '1' : '0',
        AWAKEN_MANAGED_SDK_USER_PROFILES_EXTERNAL_DETAILS: userProfilesExternalDetails ? '1' : '0',
        AWAKEN_MANAGED_SDK_HAS_GA_FILES: selectedOperationIDs.has('files.upload') ? '1' : '0',
        AWAKEN_MANAGED_SDK_HAS_GA_SKILLS: selectedOperationIDs.has('skills.create') ? '1' : '0',
        AWAKEN_MANAGED_SDK_HAS_GA_USER_PROFILES: selectedOperationIDs.has('userProfiles.create') ? '1' : '0',
        AWAKEN_MANAGED_SDK_RESPONSE_FINGERPRINT_KEY: MANAGED_SDK_RESPONSE_FINGERPRINT_KEY,
        NODE_OPTIONS: RECEIPT_NODE_OPTIONS,
      },
      stdio: ['inherit', 'pipe', 'pipe'],
    });
    let output = '';
    let timedOut = false;
    const timeout = setTimeout(() => {
      timedOut = true;
      child.kill('SIGKILL');
    }, OWNER_TIMEOUT_MS);
    const tee = (chunk, destination) => {
      const text = chunk.toString();
      output += text;
      destination.write(text);
    };
    child.stdout.on('data', (chunk) => tee(chunk, process.stdout));
    child.stderr.on('data', (chunk) => tee(chunk, process.stderr));
    child.once('error', (error) => {
      clearTimeout(timeout);
      rejectOwner(error);
    });
    child.once('close', (status, signal) => {
      clearTimeout(timeout);
      if (timedOut) {
        rejectOwner(new Error(`${owner}: exceeded ${OWNER_TIMEOUT_MS}ms timeout`));
      } else if (signal) {
        rejectOwner(new Error(`${owner}: terminated by ${signal}`));
      } else if (status !== 0) {
        rejectOwner(new Error(`${owner}: exited with status ${status}`));
      } else if (/^\s*(?:E2E )?SKIP:/mu.test(output)) {
        rejectOwner(new Error(`${owner}: skipped and therefore supplied no compatibility evidence`));
      } else {
        resolveOwner();
      }
    });
  });
}

function loadReceipts(receiptFile) {
  return (existsSync(receiptFile) ? readFileSync(receiptFile, 'utf8') : '')
    .split('\n')
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function assertExactSdkResolution(owner, resolutionFile) {
  const resolutions = loadReceipts(resolutionFile);
  assert.ok(resolutions.length > 0, `${owner}: did not import the official Managed SDK`);
  for (const resolution of resolutions) {
    assert.equal(resolution.version, sdkVersion, `${owner}: loaded an adjacent SDK version`);
    assert.match(resolution.specifier, /^@anthropic-ai\/sdk(?:\/|$)/u);
    const resolvedPath = realpathSync(new URL(resolution.url));
    const relative = path.relative(sdkRoot, resolvedPath);
    assert.ok(
      !relative.startsWith('..') && !path.isAbsolute(relative),
      `${owner}: SDK import escaped selected package root`,
    );
  }
}

// Causal coverage graph:
// C1 the current official SDK generates one canonical HTTP operation ledger;
// C2 the ownership projection binds every operation/helper to one scenario;
// C3 this runner executes every distinct owner in a fresh child process.
// C4 an official-SDK-only transport hook records every runtime HTTP edge;
// C5 package self-resolution and x-stainless-package-version both equal the
// selected exact SDK root/version.
// Effects: E1 no owner is skipped because a package script was hand-edited;
// E2 one owner shared by many methods executes once; E3 a signal, spawn error,
// non-zero result, capability skip, missing operation receipt, or adjacent SDK
// resolution fails the gate. Decision table: C1+C2+C3+C4+C5 => E1+E2;
// failed/skipped/misresolved child => E3. Static source invocation and exact
// SDK-surface checks run immediately before this gate; the receipts prove those
// attributed calls execute from the selected SDK rather than merely exist.
let receiptCount = 0;
const ownerFailures = [];
const executableDirectory = mkdtempSync(resolve(tmpdir(), 'awaken-managed-sdk-binaries-'));
try {
  // Build outside behavior timeouts. The canonical resolver pins each exact
  // build through an exclusive Cargo output directory and independent copy;
  // child scenarios never observe a later rebuild or re-enter Cargo.
  const { scenarioHost: scenarioHostSnapshot } = cargoScenarioHostBundle({
    cwd: repositoryRoot,
    environment: BASE_OWNER_PROCESS_ENVIRONMENT,
    prebuiltEnvironmentName: SCENARIO_HOST_BIN_ENV,
    snapshotDirectory: executableDirectory,
  });
  const productionAwakenSnapshot = cargoExecutable({
    cwd: repositoryRoot,
    packageName: 'awaken-cli',
    targetName: 'awaken',
    environment: BASE_OWNER_PROCESS_ENVIRONMENT,
    prebuiltEnvironmentName: AWAKEN_BIN_ENV,
    snapshotDestination: resolve(executableDirectory, process.platform === 'win32' ? 'awaken.exe' : 'awaken'),
  });
  const ownerEnvironment = {
    ...BASE_OWNER_PROCESS_ENVIRONMENT,
    [AWAKEN_BIN_ENV]: productionAwakenSnapshot,
    [SCENARIO_HOST_BIN_ENV]: scenarioHostSnapshot,
  };
  const receiptDirectory = mkdtempSync(resolve(tmpdir(), 'awaken-managed-sdk-receipts-'));
  try {
    for (const [index, owner] of owners.entries()) {
      console.log(`[managed-sdk ${index + 1}/${owners.length}] ${owner}`);
      const receiptFile = resolve(receiptDirectory, `${index}.jsonl`);
      const resolutionFile = resolve(receiptDirectory, `${index}.resolution.jsonl`);
      try {
        await executeOwner(owner, receiptFile, resolutionFile, ownerEnvironment);
        assertExactSdkResolution(owner, resolutionFile);
        receiptCount += assertOwnerOperationReceipts(
          behaviorManifest,
          owner,
          loadReceipts(receiptFile),
          sdkVersion,
        );
      } catch (error) {
        ownerFailures.push(error);
      }
    }
  } finally {
    rmSync(receiptDirectory, { recursive: true, force: true });
  }
} finally {
  rmSync(executableDirectory, { recursive: true, force: true });
}

if (ownerFailures.length > 0) {
  throw new AggregateError(
    ownerFailures,
    `${ownerFailures.length} Managed SDK behavior owner(s) failed for ${sdkVersion}`,
  );
}

console.log(
  `Managed SDK ${sdkVersion} behavior owners PASS: ${receiptCount} HTTP operations + `
    + `${behaviorManifest.filter(({ method }) => !method).length} helpers -> `
    + `${owners.length} real-process scenarios.`,
);
