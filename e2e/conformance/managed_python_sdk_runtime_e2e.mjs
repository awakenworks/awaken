import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { availableParallelism, tmpdir } from 'node:os';
import { resolve } from 'node:path';

import {
  availablePort,
  deploymentEnv,
  hardKillServer,
  realServerEnv,
  spawnServer,
  startUpstream,
  stopServer,
  waitForPort,
  withScenarioServer,
  withServer,
} from '../harness.mjs';
import { extractOperations } from '../../packages/managed-sdk-oracle/src/extract-operations.mjs';
import {
  extractRequestContractsFromPackageRoot,
  extractResponseContractsFromPackageRoot,
} from '../../packages/managed-sdk-oracle/src/extract-wire-contracts.mjs';
import { resolveSdkPackage } from '../../packages/managed-sdk-oracle/src/package-source.mjs';
import {
  canonicalPythonOperationID,
} from '../../packages/managed-sdk-oracle/src/python-operation-identity.mjs';
import { buildRequestWitnessBundle } from './managed_sdk_request_contract.mjs';

const REPO = resolve(import.meta.dirname, '../..');
const LOCK = resolve(REPO, 'packages/managed-sdk-oracle/python/requirements.lock');
const MATRIX_LOCK = resolve(
  REPO,
  'packages/managed-sdk-oracle/python/runtime-matrix-requirements.lock',
);
const ORACLE = resolve(REPO, 'contracts/anthropic-managed/python-upstream-oracle.generated.json');
const SCOPE = resolve(REPO, 'packages/managed-sdk-oracle/config/scope.json');
const DRIVER = resolve(import.meta.dirname, 'managed_python_sdk_runtime_e2e.py');
const HELPER_DRIVER = resolve(import.meta.dirname, 'managed_python_sdk_helpers_e2e.py');
const MATRIX_DRIVER = resolve(import.meta.dirname, 'managed_python_sdk_matrix_e2e.py');
const AUTH_CONTEXT_DRIVER = resolve(
  import.meta.dirname,
  'managed_python_sdk_auth_context_e2e.py',
);
const RESPONSE_CONTRACT_DRIVER = resolve(
  import.meta.dirname,
  'managed_python_sdk_response_contract_e2e.py',
);
const REQUEST_CONTRACT_DRIVER = resolve(
  import.meta.dirname,
  'managed_python_sdk_request_contract_e2e.py',
);
const PORT = Number(process.env.E2E_PORT ?? 38199);
const AUTH_CONTEXT_SEAL_KEY =
  'abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789';

function commandSucceeds(command, args) {
  const result = spawnSync(command, args, { stdio: 'ignore' });
  return !result.error && result.status === 0;
}

function pythonSdkCacheRoot(tag, inputs) {
  if (process.env.AWAKEN_PYTHON_SDK_CACHE === '0') return null;
  const base = process.env.AWAKEN_PYTHON_SDK_CACHE_DIR?.trim()
    ? resolve(process.env.AWAKEN_PYTHON_SDK_CACHE_DIR)
    : resolve(process.env.CARGO_TARGET_DIR?.trim() || resolve(REPO, 'target'), 'python-sdk-cache');
  const hash = createHash('sha256');
  hash.update(`v1\0${tag}\0${process.platform}\0`);
  for (const item of inputs) {
    hash.update(item);
    hash.update('\0');
  }
  return resolve(base, `${tag}-${hash.digest('hex').slice(0, 16)}`);
}

function pythonSdkJobs(defaultMax = 6) {
  const raw = process.env.AWAKEN_PYTHON_SDK_JOBS?.trim();
  if (raw) {
    const parsed = Number.parseInt(raw, 10);
    if (Number.isInteger(parsed) && parsed >= 1) return Math.min(12, parsed);
  }
  return Math.min(defaultMax, Math.max(2, Math.floor((availableParallelism?.() ?? 4) / 4)));
}

async function runPool(items, concurrency, worker) {
  let next = 0;
  let firstError = null;
  const count = Math.min(Math.max(1, concurrency), Math.max(1, items.length));
  await Promise.all(
    Array.from({ length: count }, async () => {
      while (firstError === null) {
        const index = next;
        if (index >= items.length) return;
        next += 1;
        try {
          await worker(items[index], index);
        } catch (error) {
          if (firstError === null) firstError = error;
          return;
        }
      }
    }),
  );
  if (firstError) throw firstError;
}

function provisionPython(directory) {
  const explicit = process.env.AWAKEN_PYTHON_SDK_PYTHON;
  const candidates = explicit
    ? [explicit]
    : ['python3', 'python3.14', 'python3.13', 'python3.12', 'python3.11', 'python3.10'];
  const lockBytes = readFileSync(LOCK, 'utf8');
  const matrixLockBytes = readFileSync(MATRIX_LOCK, 'utf8');
  for (const candidate of candidates) {
    const probe = spawnSync(
      candidate,
      ['-c', 'import sys; raise SystemExit(sys.version_info < (3, 10)); print(sys.version)'],
      { encoding: 'utf8' },
    );
    if (probe.error || probe.status !== 0) {
      continue;
    }
    const verProbe = spawnSync(candidate, ['-c', 'import sys; print(sys.executable, sys.version_info[:3])'], { encoding: 'utf8' });
    const cacheDir = pythonSdkCacheRoot('venv', [lockBytes, matrixLockBytes, verProbe.stdout.trim()]);
    const pyRel = process.platform === 'win32' ? 'Scripts/python.exe' : 'bin/python';
    if (cacheDir) {
      const ready = resolve(cacheDir, '.ready');
      const cachedVenv = resolve(cacheDir, 'venv');
      const cachedPython = resolve(cachedVenv, pyRel);
      if (existsSync(ready) && existsSync(cachedPython)) {
        return { python: cachedPython, cacheRoot: cacheDir };
      }
      mkdirSync(resolve(cacheDir, '..'), { recursive: true });
      const staging = mkdtempSync(resolve(cacheDir, '..', '.venv-stage-'));
      try {
        const stagedVenv = resolve(staging, 'venv');
        if (!commandSucceeds(candidate, ['-m', 'venv', stagedVenv])) {
          rmSync(staging, { recursive: true, force: true });
          continue;
        }
        const stagedPython = resolve(stagedVenv, pyRel);
        const install = spawnSync(stagedPython, [
          '-m',
          'pip',
          'install',
          '--disable-pip-version-check',
          '--no-input',
          '--requirement',
          LOCK,
          '--requirement',
          MATRIX_LOCK,
        ], { stdio: 'inherit' });
        if (install.status !== 0) throw new Error(`failed to install Python SDK closure with ${candidate}`);
        writeFileSync(resolve(staging, '.ready'), 'ok\n');
        try {
          rmSync(cacheDir, { recursive: true, force: true });
          renameSync(staging, cacheDir);
        } catch {
          if (!existsSync(ready)) throw new Error(`failed to publish cached Python venv at ${cacheDir}`);
          rmSync(staging, { recursive: true, force: true });
        }
        return { python: cachedPython, cacheRoot: cacheDir };
      } catch (error) {
        rmSync(staging, { recursive: true, force: true });
        throw error;
      }
    }
    const environment = resolve(directory, 'venv');
    rmSync(environment, { recursive: true, force: true });
    if (!commandSucceeds(candidate, ['-m', 'venv', environment])) continue;
    const python = resolve(environment, pyRel);
    const install = spawnSync(python, [
      '-m',
      'pip',
      'install',
      '--disable-pip-version-check',
      '--no-input',
      '--requirement',
      LOCK,
    ], { stdio: 'inherit' });
    if (install.status !== 0) throw new Error(`failed to install Python SDK closure with ${candidate}`);
    return { python, cacheRoot: null };
  }
  throw new Error('Python Managed SDK E2E requires Python >=3.10 with the venv module');
}

async function provisionHistoricalSdks(python, directory, anchors, cacheRoot) {
  if (!cacheRoot) {
    const closure = spawnSync(python, [
      '-m',
      'pip',
      'install',
      '--disable-pip-version-check',
      '--no-input',
      '--requirement',
      MATRIX_LOCK,
    ], { encoding: 'utf8' });
    if (closure.status !== 0) {
      throw new Error(`failed to install Python history closure:\n${closure.stdout}\n${closure.stderr}`);
    }
  }
  const versionsBase = cacheRoot ? resolve(cacheRoot, 'versions') : resolve(directory, 'versions');
  mkdirSync(versionsBase, { recursive: true });
  const roots = new Map();
  await runPool(anchors, Math.min(4, pythonSdkJobs(4)), async (anchor) => {
    const target = resolve(versionsBase, `${anchor.version}-${anchor.wheel.sha256.slice(0, 12)}`);
    const ready = resolve(target, '.ready');
    if (cacheRoot && existsSync(ready)) {
      roots.set(anchor.version, target);
      return;
    }
    const staging = mkdtempSync(resolve(versionsBase, `.stage-${anchor.version}-`));
    const requirement = resolve(directory, `anthropic-${anchor.version}.txt`);
    writeFileSync(
      requirement,
      `anthropic==${anchor.version} --hash=sha256:${anchor.wheel.sha256}\n`,
    );
    try {
      await new Promise((resolveInstall, rejectInstall) => {
        const child = spawn(python, [
          '-m',
          'pip',
          'install',
          '--disable-pip-version-check',
          '--no-input',
          '--only-binary=:all:',
          '--no-deps',
          '--require-hashes',
          '--target',
          staging,
          '--requirement',
          requirement,
        ], { stdio: ['ignore', 'pipe', 'pipe'] });
        let out = '';
        child.stdout?.on('data', (chunk) => { out += chunk.toString('utf8'); });
        child.stderr?.on('data', (chunk) => { out += chunk.toString('utf8'); });
        child.once('error', rejectInstall);
        child.once('close', (status) => {
          if (status !== 0) rejectInstall(new Error(`failed to install anthropic ${anchor.version}:\n${out}`));
          else resolveInstall();
        });
      });
      writeFileSync(resolve(staging, '.ready'), 'ok\n');
      try {
        rmSync(target, { recursive: true, force: true });
        renameSync(staging, target);
      } catch {
        if (!existsSync(ready)) throw new Error(`failed to publish cached wheel ${anchor.version}`);
        rmSync(staging, { recursive: true, force: true });
      }
      roots.set(anchor.version, target);
    } catch (error) {
      rmSync(staging, { recursive: true, force: true });
      throw error;
    }
  });
  return roots;
}

function runDriver(python, driver, baseURL, { args = [], extraEnv = {} } = {}) {
  return new Promise((resolveDriver, rejectDriver) => {
    const child = spawn(python, [driver, ...args], {
      env: {
        ...process.env,
        AWAKEN_MANAGED_BASE_URL: baseURL,
        AWAKEN_PYTHON_REQUIREMENTS_LOCK: LOCK,
        AWAKEN_PYTHON_ORACLE: ORACLE,
        ...extraEnv,
      },
      stdio: 'inherit',
    });
    child.once('error', rejectDriver);
    child.once('close', (status, signal) => {
      if (signal) rejectDriver(new Error(`Python Managed SDK driver terminated by ${signal}`));
      else if (status !== 0) rejectDriver(new Error(`Python Managed SDK driver exited ${status}`));
      else resolveDriver();
    });
  });
}

function writePythonResponseContracts(temporary) {
  // One authority projection: Python ids differ only by generator spelling;
  // response structure comes exclusively from the current TypeScript oracle,
  // already proven transport-equivalent to the current Python oracle. A newer
  // independently qualified candidate must not widen another language's
  // request or response contract before that Python wheel declares the same
  // field and both current anchors are promoted.
  const module = JSON.parse(readFileSync(
    resolve(REPO, 'contracts/anthropic-managed/upstream-oracle.generated.json'),
    'utf8',
  )).current.module;
  const sdk = resolveSdkPackage(module);
  const scope = JSON.parse(readFileSync(SCOPE, 'utf8'));
  const typescriptOperations = extractOperations(module, scope).operations;
  const typescriptContracts = extractResponseContractsFromPackageRoot(
    sdk.root,
    scope,
    typescriptOperations.map(({ id }) => id),
  );
  const python = JSON.parse(readFileSync(ORACLE, 'utf8')).current;
  const typescriptIDs = new Set(typescriptOperations.map(({ id }) => id));
  const canonical = python.operations.map(({ id }) => canonicalPythonOperationID(id));
  assert.equal(new Set(canonical).size, canonical.length, 'Python operation mapping is injective');
  assert.deepEqual(new Set(canonical), typescriptIDs, 'Python and candidate operation sets');

  const contracts = Object.fromEntries(python.operations.map(({ id }) => {
    const typescriptID = canonicalPythonOperationID(id);
    return [id, typescriptContracts[typescriptID]];
  }));
  const destination = resolve(temporary, 'python-response-contracts.json');
  writeFileSync(destination, `${JSON.stringify({
    python_version: python.version,
    typescript_version: sdk.version,
    operations: python.operations,
    contracts,
  })}\n`);
  return destination;
}

async function writePythonRequestContracts(temporary) {
  // One declaration and one executable authority: the current TS oracle
  // supplies both its finite request graph and generated serializer.
  // Python operation ids are an injective spelling projection only; every
  // admitted witness retains the TS-emitted semantic Request as its expected
  // result; a rejected path retains the actual SDK refusal with no wire body.
  // A newer TS candidate remains on its own qualification axis.
  const module = JSON.parse(readFileSync(
    resolve(REPO, 'contracts/anthropic-managed/upstream-oracle.generated.json'),
    'utf8',
  )).current.module;
  const sdk = resolveSdkPackage(module);
  const scope = JSON.parse(readFileSync(SCOPE, 'utf8'));
  const operations = extractOperations(module, scope).operations;
  const contracts = extractRequestContractsFromPackageRoot(
    sdk.root,
    scope,
    operations.map(({ id }) => id),
  );
  const python = JSON.parse(readFileSync(ORACLE, 'utf8')).current;
  const pythonByTypescript = new Map(
    python.operations.map(({ id }) => [canonicalPythonOperationID(id), id]),
  );
  assert.equal(pythonByTypescript.size, python.operations.length, 'Python request mapping is injective');
  assert.deepEqual(
    new Set(pythonByTypescript.keys()),
    new Set(operations.map(({ id }) => id)),
    'Python and candidate request operation sets',
  );
  const bundle = await buildRequestWitnessBundle({ packageRoot: sdk.root, operations, contracts });
  const witnesses = bundle.witnesses.map((witness) => ({
    ...witness,
    python_operation_id: pythonByTypescript.get(witness.operation_id),
  }));
  const upstreamRejections = bundle.upstream_rejections.map((rejection) => ({
    ...rejection,
    python_operation_id: pythonByTypescript.get(rejection.operation_id),
  }));
  assert.ok(witnesses.every(({ python_operation_id }) => python_operation_id));
  assert.ok(upstreamRejections.every(({ python_operation_id }) => python_operation_id));
  const destination = resolve(temporary, 'python-request-contracts.json');
  writeFileSync(destination, `${JSON.stringify({
    operation_count: operations.length,
    python_version: python.version,
    typescript_version: sdk.version,
    upstream_rejections: upstreamRejections,
    witness_count: witnesses.length,
    witnesses,
  })}\n`);
  return destination;
}

async function exercisePythonResponseContracts(python, contracts) {
  await runDriver(python, RESPONSE_CONTRACT_DRIVER, 'http://managed-response.invalid', {
    extraEnv: { AWAKEN_MANAGED_PYTHON_RESPONSE_CONTRACTS: contracts },
  });
}

async function exercisePythonRequestContracts(python, contracts) {
  await runDriver(python, REQUEST_CONTRACT_DRIVER, 'http://managed-request.invalid', {
    extraEnv: { AWAKEN_MANAGED_PYTHON_REQUEST_CONTRACTS: contracts },
  });
}

async function exerciseRecovery(python, temporary) {
  // Cross-process cause/effect graph: Node owns only topology and shutdown;
  // the exact Python wheel owns all API encoding/decoding in both phases. One
  // upstream survives A->B while the same durable directory is reopened.
  // Effects: the state JSON carries ids and cursors, hard kill loses process state,
  // and a fresh client/process must prove Session/Event/Memory/File/Skill
  // recovery. Any child, bind, shutdown, or verification failure rejects.
  const storage = resolve(temporary, 'recovery-storage');
  const state = resolve(temporary, 'recovery-state.json');
  mkdirSync(storage, { recursive: true });
  const port = await availablePort(PORT + 2);
  const upstream = await startUpstream('echo');
  const environment = {
    ...deploymentEnv(storage, { identityMode: 'no-login' }),
    ...realServerEnv('echo', upstream, { mode: 'management' }),
  };
  let running;
  try {
    const first = spawnServer('management', port, environment);
    running = first.server;
    await waitForPort(port, 900_000, running);
    await runDriver(python, DRIVER, first.baseUrl, { args: ['prepare-recovery', state] });
    await hardKillServer(running, 'official Python SDK recovery');
    running = undefined;

    const second = spawnServer('management', port, environment);
    running = second.server;
    await waitForPort(port, 900_000, running);
    await runDriver(python, DRIVER, second.baseUrl, { args: ['verify-recovery', state] });
  } finally {
    if (running) await stopServer(running);
    upstream.close();
  }
}

async function exerciseHistoricalMatrix(
  python,
  temporary,
  responseContracts,
  selectedVersion,
  cacheRoot,
) {
  // Version-axis graph: all configured historical rows are reviewed change
  // points, never arbitrary patches. Each target installation is constrained
  // by the generated official wheel SHA; one shared exact dependency closure
  // avoids ambient packages. The Python driver then re-extracts source evidence
  // and owns every SDK call. One live server is shared because service behavior
  // is invariant; wheel state is isolated by one subprocess/PYTHONPATH per row.
  const oracle = JSON.parse(readFileSync(ORACLE, 'utf8'));
  const historical = oracle.anchors.filter(({ role }) => role !== 'current_oracle');
  const anchors = selectedVersion
    ? historical.filter(({ version }) => version === selectedVersion)
    : historical;
  if (anchors.length === 0) {
    throw new Error(`unknown historical Python Managed SDK version ${JSON.stringify(selectedVersion)}`);
  }
  const roots = await provisionHistoricalSdks(python, temporary, anchors, cacheRoot);
  const driverJobs = pythonSdkJobs(6);
  await withScenarioServer('management', 'echo', PORT + 3, async (baseURL) => {
    await runPool(anchors, driverJobs, async (anchor) => {
      await runDriver(python, MATRIX_DRIVER, baseURL, {
        args: [anchor.version, baseURL],
        extraEnv: {
          AWAKEN_MANAGED_PYTHON_RESPONSE_CONTRACTS: responseContracts,
          PYTHONPATH: roots.get(anchor.version),
        },
      });
    });
  });

  // Reuse the exact current venv plus every already provisioned historical
  // wheel against one real self-managed IAM process. The Python driver owns all
  // SDK calls; Node owns only process topology and one-time fixture credentials.
  const authStorage = resolve(temporary, 'auth-context-storage');
  mkdirSync(authStorage, { recursive: true });
  const authPort = await availablePort(PORT + 4);
  const authEnvironment = deploymentEnv(authStorage, {
    identityMode: 'self-managed',
    controlSealKey: AUTH_CONTEXT_SEAL_KEY,
  });
  let authServer;
  try {
    const running = spawnServer('management', authPort, authEnvironment);
    authServer = running.server;
    await waitForPort(authPort, 900_000, authServer);
    const adminToken = readFileSync(resolve(authStorage, 'admin-token'), 'utf8').trim();
    const workspace = readFileSync(
      resolve(authStorage, 'platform-workspace-id'),
      'utf8',
    ).trim();
    const minted = await fetch(`${running.baseUrl}/v1/config/iam/tokens`, {
      method: 'POST',
      headers: {
        authorization: `Bearer ${adminToken}`,
        'content-type': 'application/json',
      },
      body: JSON.stringify({
        workspace_id: workspace,
        role: 'workspace_restricted_developer',
      }),
    });
    const issued = await minted.json();
    assert.equal(minted.status, 201, 'mint Python restricted fixture');
    assert.equal(typeof issued.token, 'string', 'Python restricted fixture token');
    const authEnvironmentVariables = {
      AWAKEN_MANAGED_ADMIN_TOKEN: adminToken,
      AWAKEN_MANAGED_RESTRICTED_TOKEN: issued.token,
      AWAKEN_MANAGED_WORKSPACE_ID: workspace,
    };
    await runDriver(python, AUTH_CONTEXT_DRIVER, running.baseUrl, {
      extraEnv: authEnvironmentVariables,
    });
    await runPool(anchors, driverJobs, async (anchor) => {
      await runDriver(python, AUTH_CONTEXT_DRIVER, running.baseUrl, {
        extraEnv: {
          ...authEnvironmentVariables,
          PYTHONPATH: roots.get(anchor.version),
        },
      });
    });
  } finally {
    if (authServer) await stopServer(authServer);
  }
}

// Multi-language runtime cause/effect graph:
// C1 the reviewed lock provisions one isolated official Python client closure;
// C2 the real Awaken process speaks to a real fake-provider socket; C3 the
// core driver crosses sync/async, beta/GA, paging, SSE, errors and multipart
// boundaries; C4 the helper driver crosses the official poller, SessionToolRunner,
// EnvironmentWorker and local Agent Toolset against their owning topology.
// Effects: E1 no globally installed package can impersonate the oracle; E2
// client encoding/decoding and handwritten helper composition are end-to-end;
// E3 install, child, signal, or protocol failure fails the release gate.
// Decision table: C1+C2+C3+C4=>E1+E2; missing venv/install/nonzero/signal=>E3.
const temporary = mkdtempSync(resolve(tmpdir(), 'awaken-python-managed-sdk-'));
try {
  const { python, cacheRoot } = provisionPython(temporary);
  const responseContracts = writePythonResponseContracts(temporary);
  const selectedVersion = process.argv[2];
  if (selectedVersion === '--request-contract-only') {
    const requestContracts = await writePythonRequestContracts(temporary);
    await exercisePythonRequestContracts(python, requestContracts);
  } else if (selectedVersion) {
    // Explicit CLI selection is a developer diagnostic only. The release npm
    // command supplies no argument and therefore cannot silently narrow the
    // configured matrix.
    await exerciseHistoricalMatrix(
      python,
      temporary,
      responseContracts,
      selectedVersion,
      cacheRoot,
    );
    process.exitCode = 0;
  } else {
    const requestContracts = await writePythonRequestContracts(temporary);
    await exercisePythonRequestContracts(python, requestContracts);
    await exercisePythonResponseContracts(python, responseContracts);
    await withScenarioServer('management', 'echo', PORT, async (baseURL) => {
      await runDriver(python, DRIVER, baseURL);
    });
    await withServer('worker', PORT + 1, async (baseURL) => {
      await runDriver(python, HELPER_DRIVER, baseURL);
    });
    await exerciseRecovery(python, temporary);
    await exerciseHistoricalMatrix(python, temporary, responseContracts, undefined, cacheRoot);
    const pinned = readFileSync(LOCK, 'utf8').match(/^anthropic==(\S+)$/mu)?.[1];
    console.log(`E2E PASS: official Python Managed SDK ${pinned} runtime compatibility.`);
  }
} finally {
  rmSync(temporary, { recursive: true, force: true });
}
