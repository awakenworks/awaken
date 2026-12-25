// Canonical deterministic E2E executor. Suite membership stays in package.json;
// this file expands it, snapshots the common Rust binaries once, records
// per-command timings, and optionally selects one duration-balanced CI shard.
//
//   npm run test:deterministic -- --shard 1/4
//   AWAKEN_E2E_TIMINGS_INPUT=target/test-timings/e2e-1-of-1.json \
//     npm run test:deterministic -- --shard 1/4
//   AWAKEN_E2E_PREBUILT_DIR=target/e2e-prebuilt \
//     npm run test:deterministic -- --prebuild-only

import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { createHash } from 'node:crypto';
import { execFileSync, spawn, spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import {
  AWAKEN_BIN_ENV,
  SCENARIO_HOST_BIN_ENV,
  WORKER_BIN_ENV,
  cargoExecutable,
  cargoScenarioHostBundle,
  checkoutLocalCargoEnvironment,
  requirePrebuiltExecutable,
  scenarioHandCompanionPath,
} from './cargo_binary.mjs';
import { withoutAmbientProviderKeys } from './process_environment.mjs';

export { withoutAmbientProviderKeys } from './process_environment.mjs';

const E2E_ROOT = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(E2E_ROOT, '..');

function canBindPort(port) {
  return new Promise((resolve) => {
    const server = net.createServer();
    server.once('error', () => resolve(false));
    server.listen(port, '127.0.0.1', () => {
      server.close(() => resolve(true));
    });
  });
}

async function isPortBlockFree(base, width = 100) {
  for (let offset = 0; offset < width; offset += 1) {
    if (!(await canBindPort(base + offset))) return false;
  }
  return true;
}

export async function allocateWorkerPortBlocks(
  workerCount,
  { minPort = 24_000, maxPort = 30_000, blockWidth = 100 } = {},
) {
  const span = maxPort - minPort;
  const totalBlocks = Math.floor(span / blockWidth);
  const stride = Math.max(blockWidth, Math.floor(span / Math.max(1, workerCount) / blockWidth) * blockWidth);
  const reserved = new Set();
  const blocks = [];
  for (let workerId = 0; workerId < workerCount; workerId += 1) {
    const preferred = minPort + ((workerId * stride) % span);
    let chosen = null;
    for (let step = 0; step < totalBlocks; step += 1) {
      const candidate = minPort + ((preferred - minPort + step * blockWidth) % span);
      if (reserved.has(candidate)) continue;
      if (await isPortBlockFree(candidate, blockWidth)) {
        chosen = candidate;
        break;
      }
    }
    if (chosen === null) {
      throw new Error(
        `no free ${blockWidth}-port E2E block available in ${minPort}..${maxPort - 1} for worker ${workerId}`,
      );
    }
    reserved.add(chosen);
    blocks.push(chosen);
  }
  return blocks;
}

export function splitCommands(script) {
  return script.split(/\s*&&\s*/).filter(Boolean);
}

export function expandSuites(scripts, suiteNames) {
  const expanded = [];
  const visit = (name, stack = []) => {
    if (stack.includes(name)) {
      throw new Error(`cyclic npm suite: ${[...stack, name].join(' -> ')}`);
    }
    if (!(name in scripts)) throw new Error(`unknown npm suite: ${name}`);
    if (name === 'test' && scripts.pretest) visit('pretest', [...stack, name]);
    for (const command of splitCommands(scripts[name])) {
      const nested = command.match(/^npm run ([^ ]+)$/);
      if (nested && scripts[nested[1]]) visit(nested[1], [...stack, name]);
      else expanded.push({ command, owner: [...stack, name].join(' > ') });
    }
  };
  for (const name of suiteNames) visit(name);
  return expanded;
}

export function assertCanonicalPortOwnership(commands) {
  const override = commands.find(({ command }) => /(?:^|\s)E2E_(?:WORKER_)?PORT=/u.test(command));
  if (override) {
    throw new Error(
      `deterministic command overrides harness-owned port allocation: ${override.command}`,
    );
  }
}

export function parseShard(value) {
  if (!value) return { index: 0, total: 1 };
  const match = value.match(/^(\d+)\/(\d+)$/);
  if (!match) throw new Error(`invalid shard ${value}; expected INDEX/TOTAL`);
  const index = Number(match[1]);
  const total = Number(match[2]);
  if (total < 1 || index < 1 || index > total) {
    throw new Error(`invalid shard ${value}; INDEX is one-based and must not exceed TOTAL`);
  }
  return { index: index - 1, total };
}

export function assignShard(commands, shard, historicalDurations = new Map()) {
  if (shard.total === 1) return commands;
  const buckets = Array.from({ length: shard.total }, () => ({ weight: 0, commands: [] }));
  const weighted = commands
    .map((entry, order) => ({
      ...entry,
      order,
      weight: Math.max(1, historicalDurations.get(entry.command) ?? 1),
    }))
    .sort((left, right) => right.weight - left.weight || left.order - right.order);
  for (const entry of weighted) {
    const bucket = buckets.reduce((lightest, candidate) => (
      candidate.weight < lightest.weight ? candidate : lightest
    ));
    bucket.commands.push(entry);
    bucket.weight += entry.weight;
  }
  return buckets[shard.index].commands.sort((a, b) => a.order - b.order);
}

export function timingWeights(document) {
  const weights = new Map();
  for (const entry of document?.commands ?? []) {
    if (typeof entry.command === 'string' && Number.isFinite(entry.durationMs)) {
      weights.set(entry.command, Math.max(weights.get(entry.command) ?? 0, entry.durationMs));
    }
  }
  return weights;
}

export function prebuildFingerprint(environment = process.env) {
  const hash = createHash('sha256');
  const files = execFileSync(
    'git',
    ['ls-files', '-z', '--cached', '--others', '--exclude-standard'],
    { cwd: REPO_ROOT, maxBuffer: 64 * 1024 * 1024 },
  ).toString().split('\0').filter(Boolean).sort();
  for (const relative of files) {
    const source = path.join(REPO_ROOT, relative);
    if (!fs.statSync(source, { throwIfNoEntry: false })?.isFile()) continue;
    hash.update(relative).update('\0').update(fs.readFileSync(source)).update('\0');
  }
  hash.update(execFileSync('rustc', ['-Vv'], { encoding: 'utf8' }));
  hash.update(execFileSync('cargo', ['-V'], { encoding: 'utf8' }));
  hash.update(`${process.platform}\0${process.arch}\0`);
  const exactBuildEnvironmentKeys = new Set([
    'CARGO_BUILD_RUSTFLAGS',
    'CARGO_BUILD_TARGET',
    'CARGO_ENCODED_RUSTFLAGS',
    'RUSTC',
    'RUSTC_WORKSPACE_WRAPPER',
    'RUSTC_WRAPPER',
    'RUSTDOCFLAGS',
    'RUSTFLAGS',
    'SOURCE_DATE_EPOCH',
  ]);
  for (const [key, value] of Object.entries(environment).sort(([left], [right]) => (
    left.localeCompare(right)
  ))) {
    if (exactBuildEnvironmentKeys.has(key) || key.startsWith('CARGO_PROFILE_')) {
      hash.update(`${key}=${value}\0`);
    }
  }
  return `sha256:${hash.digest('hex')}`;
}

export function fileDigest(file) {
  const hash = createHash('sha256');
  const descriptor = fs.openSync(file, 'r');
  const buffer = Buffer.allocUnsafe(1024 * 1024);
  try {
    let bytesRead;
    while ((bytesRead = fs.readSync(descriptor, buffer, 0, buffer.length, null)) > 0) {
      hash.update(buffer.subarray(0, bytesRead));
    }
  } finally {
    fs.closeSync(descriptor);
  }
  return `sha256:${hash.digest('hex')}`;
}

// Keep the canonical prebuilt set under the repository target by default.
// Namespace E2Es bind that one generated tree writable while keeping the
// checkout and the rest of the host read-only; a host `/tmp` cache would be
// hidden by their private tmpfs and would force a forbidden in-sandbox build.
export function prebuiltDirectory(explicitDirectory) {
  return explicitDirectory ?? 'target/e2e-prebuilt';
}

export function validPrebuiltManifest(
  manifest,
  fingerprint,
  dependencyLockDigest,
  awaken,
  scenarioHost,
  handCompanion,
  worker,
) {
  return manifest?.version === 3
    && manifest.fingerprint === fingerprint
    && manifest.dependencyLockDigest === dependencyLockDigest
    && manifest.binaries?.awaken === fileDigest(awaken)
    && manifest.binaries?.scenarioHost === fileDigest(scenarioHost)
    && manifest.binaries?.handCompanion === fileDigest(handCompanion)
    && manifest.binaries?.worker === fileDigest(worker);
}

export function preparedEnvironment(environment, explicitDirectory) {
  // Leaf scenarios such as eval_e2e invoke Cargo after the canonical binaries
  // have been snapshotted. They must inherit the same checkout-local artifact
  // boundary as the one Cargo resolver, or an external user-level target-dir
  // can supply same-name artifacts built from a different worktree.
  const cleanEnvironment = checkoutLocalCargoEnvironment(
    REPO_ROOT,
    withoutAmbientProviderKeys(environment),
  );
  const inheritedAwaken = requirePrebuiltExecutable(AWAKEN_BIN_ENV, cleanEnvironment);
  const inheritedScenarioHost = requirePrebuiltExecutable(SCENARIO_HOST_BIN_ENV, cleanEnvironment);
  const inheritedWorker = requirePrebuiltExecutable(WORKER_BIN_ENV, cleanEnvironment);
  if (inheritedAwaken && inheritedScenarioHost && inheritedWorker) {
    cargoScenarioHostBundle({
      cwd: REPO_ROOT,
      environment: cleanEnvironment,
      prebuiltEnvironmentName: SCENARIO_HOST_BIN_ENV,
    });
    return { ...cleanEnvironment };
  }
  if (inheritedAwaken || inheritedScenarioHost || inheritedWorker) {
    throw new Error(
      `${AWAKEN_BIN_ENV}, ${SCENARIO_HOST_BIN_ENV}, and ${WORKER_BIN_ENV} must be supplied together`,
    );
  }

  const suffix = process.platform === 'win32' ? '.exe' : '';
  const directory = explicitDirectory
    ? path.resolve(REPO_ROOT, explicitDirectory)
    : fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-e2e-prebuilt-'));
  const awakenDestination = path.join(directory, `awaken${suffix}`);
  const scenarioHostDestination = path.join(directory, `awaken-scenario-host${suffix}`);
  const handCompanionDestination = scenarioHandCompanionPath(scenarioHostDestination);
  const workerDestination = path.join(directory, `awaken-worker${suffix}`);
  const manifestPath = path.join(directory, 'manifest.json');
  const fingerprint = prebuildFingerprint(cleanEnvironment);
  const dependencyLockDigest = fileDigest(path.join(E2E_ROOT, 'package-lock.json'));
  let manifest;
  try {
    manifest = JSON.parse(fs.readFileSync(manifestPath, 'utf8'));
  } catch {
    manifest = undefined;
  }
  const existingAwaken = fs.statSync(awakenDestination, { throwIfNoEntry: false })?.isFile();
  const existingScenarioHost = fs.statSync(
    scenarioHostDestination,
    { throwIfNoEntry: false },
  )?.isFile();
  const existingHandCompanion = fs.statSync(
    handCompanionDestination,
    { throwIfNoEntry: false },
  )?.isFile();
  const existingWorker = fs.statSync(workerDestination, { throwIfNoEntry: false })?.isFile();
  if (existingAwaken || existingScenarioHost || existingHandCompanion || existingWorker) {
    const complete = existingAwaken
      && existingScenarioHost
      && existingHandCompanion
      && existingWorker;
    // A current manifest is a publication receipt for one immutable four-file
    // set, so a missing member is corruption. An older manifest instead owns a
    // complete cache schema of its own (v2 had no hand companion): invalidate
    // it through the normal rebuild path rather than misclassifying it as a
    // partially published current set.
    if (manifest?.version === 3 && !complete) {
      throw new Error(`incomplete E2E prebuilt directory: ${directory}`);
    }
    if (complete && validPrebuiltManifest(
      manifest,
      fingerprint,
      dependencyLockDigest,
      awakenDestination,
      scenarioHostDestination,
      handCompanionDestination,
      workerDestination,
    )) {
      return {
        ...cleanEnvironment,
        [AWAKEN_BIN_ENV]: awakenDestination,
        [SCENARIO_HOST_BIN_ENV]: scenarioHostDestination,
        [WORKER_BIN_ENV]: workerDestination,
      };
    }
    fs.rmSync(awakenDestination, { force: true });
    fs.rmSync(scenarioHostDestination, { force: true });
    fs.rmSync(handCompanionDestination, { force: true });
    fs.rmSync(workerDestination, { force: true });
    fs.rmSync(manifestPath, { force: true });
  }
  if (!explicitDirectory) {
    process.on('exit', () => fs.rmSync(directory, { recursive: true, force: true }));
  }
  const awaken = cargoExecutable({
    cwd: REPO_ROOT,
    packageName: 'awaken-cli',
    targetName: 'awaken',
    environment: cleanEnvironment,
    snapshotDestination: awakenDestination,
  });
  const { scenarioHost } = cargoScenarioHostBundle({
    cwd: REPO_ROOT,
    environment: cleanEnvironment,
    snapshotDirectory: directory,
  });
  const worker = cargoExecutable({
    cwd: REPO_ROOT,
    packageName: 'awaken-worker',
    targetName: 'awaken-worker',
    environment: cleanEnvironment,
    snapshotDestination: workerDestination,
  });
  const prepared = {
    ...cleanEnvironment,
    [AWAKEN_BIN_ENV]: awaken,
    [SCENARIO_HOST_BIN_ENV]: scenarioHost,
    [WORKER_BIN_ENV]: worker,
  };
  fs.mkdirSync(directory, { recursive: true });
  const temporaryManifest = `${manifestPath}.${process.pid}.tmp`;
  fs.writeFileSync(
    temporaryManifest,
    `${JSON.stringify({
      version: 3,
      fingerprint,
      dependencyLockDigest,
      binaries: {
        awaken: fileDigest(awakenDestination),
        scenarioHost: fileDigest(scenarioHostDestination),
        handCompanion: fileDigest(handCompanionDestination),
        worker: fileDigest(workerDestination),
      },
    }, null, 2)}\n`,
  );
  fs.renameSync(temporaryManifest, manifestPath);
  return prepared;
}

function writeTimings(file, report) {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  const temporary = `${file}.${process.pid}.tmp`;
  fs.writeFileSync(temporary, `${JSON.stringify(report, null, 2)}\n`);
  fs.renameSync(temporary, file);
}

function loadPackage() {
  return JSON.parse(fs.readFileSync(path.join(E2E_ROOT, 'package.json'), 'utf8'));
}

export function verifyInstalledDependencies(
  packageDocument,
  lockDocument,
  installRoot = E2E_ROOT,
) {
  const drift = [];
  const declared = {
    ...(packageDocument.dependencies ?? {}),
    ...(packageDocument.devDependencies ?? {}),
  };
  for (const name of Object.keys(declared).sort()) {
    if (!lockDocument.packages?.[`node_modules/${name}`]?.version) {
      drift.push(`node_modules/${name}: installed=unknown, locked=missing`);
    }
  }
  const lockedPackages = Object.entries(lockDocument.packages ?? {})
    .filter(([relative, entry]) => relative.includes('node_modules/') && entry?.version)
    .sort(([left], [right]) => left.localeCompare(right));
  for (const [relative, lockedEntry] of lockedPackages) {
    const locked = lockedEntry.version;
    let installed;
    try {
      installed = JSON.parse(
        fs.readFileSync(path.join(installRoot, relative, 'package.json')),
      ).version;
    } catch {
      installed = undefined;
    }
    if (installed === undefined && lockedEntry.optional === true) continue;
    if (typeof locked !== 'string' || installed !== locked) {
      drift.push(`${relative}: installed=${installed ?? 'missing'}, locked=${locked ?? 'missing'}`);
    }
  }
  if (drift.length > 0) {
    throw new Error(
      `E2E dependencies do not match package-lock.json (${drift.join('; ')}); run npm --prefix e2e ci`,
    );
  }
}

function verifyNpmDependencyTree() {
  const result = spawnSync('npm', ['ls', '--all', '--json'], {
    cwd: E2E_ROOT,
    encoding: 'utf8',
  });
  if (result.status !== 0) {
    let detail = result.stderr.trim();
    try {
      const document = JSON.parse(result.stdout);
      if (Array.isArray(document.problems) && document.problems.length > 0) {
        detail = document.problems.join('; ');
      }
    } catch {
      // Keep npm's diagnostic when it did not emit JSON.
    }
    throw new Error(
      `E2E dependency tree is invalid (${detail || `npm ls exited ${result.status}`}); run npm --prefix e2e ci`,
    );
  }
}

function argumentValue(name) {
  const index = process.argv.indexOf(name);
  if (index === -1) return undefined;
  if (!process.argv[index + 1]) throw new Error(`${name} requires a value`);
  return process.argv[index + 1];
}

function availableMemoryBytes(meminfoPath = process.env.AWAKEN_E2E_MEMINFO_PATH || '/proc/meminfo') {
  if (process.platform === 'linux' || process.env.AWAKEN_E2E_MEMINFO_PATH) {
    try {
      const content = fs.readFileSync(meminfoPath, 'utf8');
      const match = /^MemAvailable:\s+(\d+)\s+kB/mu.exec(content);
      if (match) return Number.parseInt(match[1], 10) * 1024;
    } catch {
      // Fall back to os.freemem() when meminfo is unavailable.
    }
  }
  return os.freemem();
}

export function defaultDeterministicJobs(
  cpus = os.availableParallelism?.() ?? 4,
  availBytes = availableMemoryBytes(),
) {
  const cpuCap = Math.min(6, Math.max(2, Math.floor(cpus / 4)));
  const gib = 1024 * 1024 * 1024;
  // Reserve 6 GiB host headroom and ~2 GiB per concurrent E2E worker process tree.
  const memCap = availBytes <= 10 * gib
    ? 2
    : Math.max(2, Math.floor((availBytes - 6 * gib) / (2 * gib)));
  return Math.max(2, Math.min(cpuCap, memCap));
}

export function parseJobs(value, defaultJobs = defaultDeterministicJobs()) {
  if (value === undefined || value === null || String(value).trim() === '') return defaultJobs;
  const trimmed = String(value).trim();
  if (!/^[1-9]\d*$/u.test(trimmed)) {
    throw new Error(`invalid --jobs/AWAKEN_E2E_JOBS value ${JSON.stringify(value)}; expected a positive integer`);
  }
  const parsed = Number.parseInt(trimmed, 10);
  if (parsed > 16) {
    throw new Error(`invalid --jobs/AWAKEN_E2E_JOBS value ${parsed}; maximum is 16`);
  }
  return parsed;
}

const HEAVY_ORCHESTRATOR_PATTERN = /(?:stage_change_coverage_e2e\.ts|run_managed_sdk_anchor_behavior_owners\.mjs)/u;
// Harness lifecycle self-tests probe process-wide default port blocks
// (20000..29999) when E2E_PORT is unset; multi-server endurance tests
// (`v1_release_candidate_coverage_e2e.mjs`, `local_storage_data_ops_e2e.mjs`)
// each spin up 6-8 Rust server/worker processes with tight worker heartbeat
// proof windows; container-tier leaf suites share the host Docker/Podman daemon
// with `stage_change_coverage_e2e.ts`'s `container_docker` (which asserts exact
// daemon-wide `awaken.sandbox=1` container count and runs pre-test cleanup).
// Run all of these serially before the parallel phase so they never collide.
const SERIAL_PREPASS_PATTERN = /(?:(?:^|\s)node\s+(?:harness_process_lifecycle_e2e|v1_release_candidate_coverage_e2e|local_storage_data_ops_e2e)\.mjs(?:\s|$)|(?:^|\s)(?:SESSION_ENVIRONMENT_TIER|AWAKEN_E2E_CONTAINER_ENGINE)=[^\s]*(?:docker|podman)[^\s]*(?:\s|$))/u;

export function orderForConcurrency(entries, jobs) {
  if (jobs <= 1) return entries;
  const heavy = [];
  const regular = [];
  for (const entry of entries) {
    if (HEAVY_ORCHESTRATOR_PATTERN.test(entry.command)) heavy.push(entry);
    else regular.push(entry);
  }
  return [...heavy, ...regular];
}

export function partitionForConcurrency(entries, jobs) {
  if (jobs <= 1) return { serial: [], parallel: entries };
  const serial = [];
  const concurrent = [];
  for (const entry of entries) {
    if (SERIAL_PREPASS_PATTERN.test(entry.command)) serial.push(entry);
    else concurrent.push(entry);
  }
  return { serial, parallel: orderForConcurrency(concurrent, jobs) };
}

export function formatBufferedLeafOutput(header, timing, result, { verbose = false } = {}) {
  const durationSeconds = (timing.durationMs / 1000).toFixed(1);
  const passed = result.status === 0 && result.signal == null;
  if (passed && !verbose) {
    return `${header} (${durationSeconds}s) PASS\n`;
  }
  if (passed) {
    return `\n${header} (${durationSeconds}s) PASS\n${result.output}`;
  }
  return `\n${header} (${durationSeconds}s) FAIL (status=${result.status ?? result.signal})\n${result.output}`;
}

function runLeafCommand(command, env, buffered) {
  return new Promise((resolve, reject) => {
    const child = spawn(command, {
      cwd: E2E_ROOT,
      env,
      shell: true,
      stdio: buffered ? ['ignore', 'pipe', 'pipe'] : 'inherit',
    });
    let output = '';
    if (buffered) {
      child.stdout?.on('data', (chunk) => { output += chunk.toString('utf8'); });
      child.stderr?.on('data', (chunk) => { output += chunk.toString('utf8'); });
    }
    child.once('error', reject);
    child.once('close', (status, signal) => resolve({ status, signal, output }));
  });
}

export async function runMain() {
  const packageDocument = loadPackage();
  verifyInstalledDependencies(
    packageDocument,
    JSON.parse(fs.readFileSync(path.join(E2E_ROOT, 'package-lock.json'), 'utf8')),
  );
  verifyNpmDependencyTree();
  const suiteNames = packageDocument.awakenTest?.deterministicSuites;
  if (!Array.isArray(suiteNames) || suiteNames.length === 0) {
    throw new Error('package.json awakenTest.deterministicSuites must be a non-empty array');
  }
  const commands = expandSuites(packageDocument.scripts, suiteNames);
  assertCanonicalPortOwnership(commands);
  const duplicate = commands.find((entry, index) => (
    commands.findIndex((candidate) => candidate.command === entry.command) !== index
  ));
  if (duplicate) throw new Error(`duplicate deterministic command: ${duplicate.command}`);

  const shard = parseShard(argumentValue('--shard') ?? process.env.AWAKEN_E2E_SHARD);
  const timingInput = argumentValue('--timings') ?? process.env.AWAKEN_E2E_TIMINGS_INPUT;
  const weights = timingInput
    ? timingWeights(JSON.parse(fs.readFileSync(path.resolve(REPO_ROOT, timingInput), 'utf8')))
    : new Map();
  const selected = assignShard(commands, shard, weights);
  const shardLabel = `${shard.index + 1}-of-${shard.total}`;
  const timingFile = path.resolve(
    REPO_ROOT,
    process.env.AWAKEN_E2E_TIMINGS_FILE
      ?? `target/test-timings/e2e-${shardLabel}.json`,
  );
  const report = {
    shard: { index: shard.index + 1, total: shard.total },
    startedAt: new Date().toISOString(),
    commands: [],
  };

  if (process.argv.includes('--prebuild-only') && !process.env.AWAKEN_E2E_PREBUILT_DIR) {
    throw new Error('--prebuild-only requires AWAKEN_E2E_PREBUILT_DIR');
  }
  const prebuildStarted = performance.now();
  // The package entry executes the canonical shell sanitizer before Node starts.
  // Snapshot that environment once so every deterministic leaf and its children
  // inherit the same secretless boundary without a second JavaScript predicate.
  const selectedPrebuiltDirectory = prebuiltDirectory(process.env.AWAKEN_E2E_PREBUILT_DIR);
  const environment = preparedEnvironment(process.env, selectedPrebuiltDirectory);
  report.prebuildDurationMs = Math.round(performance.now() - prebuildStarted);
  report.prebuilt = {
    awaken: environment[AWAKEN_BIN_ENV],
    scenarioHost: environment[SCENARIO_HOST_BIN_ENV],
    handCompanion: scenarioHandCompanionPath(environment[SCENARIO_HOST_BIN_ENV]),
    worker: environment[WORKER_BIN_ENV],
  };
  writeTimings(timingFile, report);
  if (process.argv.includes('--prebuild-only')) {
    console.log(`E2E prebuilt binaries: ${selectedPrebuiltDirectory}`);
    return;
  }

  const jobs = parseJobs(argumentValue('--jobs') ?? process.env.AWAKEN_E2E_JOBS);
  const { serial, parallel } = partitionForConcurrency(selected, jobs);
  const totalScheduled = serial.length + parallel.length;
  const buffered = jobs > 1;
  const verbose = process.env.AWAKEN_E2E_VERBOSE === '1';
  console.log(`deterministic E2E shard ${shardLabel}: ${totalScheduled}/${commands.length} commands (jobs=${jobs})`);

  let firstError = null;
  const baseTmp = environment.TMPDIR || os.tmpdir();
  const workerCount = Math.min(jobs, Math.max(1, parallel.length));
  // Keep worker port blocks disjoint inside 24000..29999 (below Linux's
  // 32768..60999 ephemeral range and away from harness_process_lifecycle's
  // 20000 / 23117 fixtures), probing every port in each 100-port block so host
  // services listening inside the range (e.g. 28001) are never handed to a leaf.
  const workerPortBlocks = await allocateWorkerPortBlocks(Math.max(1, workerCount));
  const serialPortBase = workerPortBlocks[0];
  const executeEntry = async (entry, displayIndex, workerId, workerPortBase) => {
    const header = `[e2e ${displayIndex + 1}/${totalScheduled}] ${entry.command}`;
    if (!buffered) console.log(`\n${header}`);
    const started = performance.now();
    let leafTmp = null;
    let leafEnv = environment;
    if (buffered) {
      leafEnv = {
        ...environment,
        E2E_PORT: String(workerPortBase),
        E2E_WORKER_PORT: String(workerPortBase + 50),
        // Bound nested concurrency inside heavy orchestrators so total
        // simultaneous Rust/Postgres servers stay well below CPU-starvation
        // thresholds for timing-sensitive recovery assertions.
        AWAKEN_STAGE_E2E_JOBS: environment.AWAKEN_STAGE_E2E_JOBS ?? '2',
        AWAKEN_SDK_ANCHOR_JOBS: environment.AWAKEN_SDK_ANCHOR_JOBS ?? '2',
      };
      if (process.platform !== 'win32') {
        leafTmp = fs.mkdtempSync(path.join(baseTmp, `awaken-e2e-w${workerId}-`));
        leafEnv.TMPDIR = leafTmp;
      }
    }
    try {
      const result = await runLeafCommand(entry.command, leafEnv, buffered);
      const timing = {
        command: entry.command,
        owner: entry.owner,
        durationMs: Math.round(performance.now() - started),
        status: result.status,
        signal: result.signal,
      };
      report.commands.push(timing);
      writeTimings(timingFile, report);
      if (buffered) {
        process.stdout.write(formatBufferedLeafOutput(header, timing, result, { verbose }));
      }
      if (result.status !== 0) {
        throw new Error(`${entry.command} failed with status ${result.status ?? result.signal}`);
      }
    } finally {
      if (leafTmp) {
        fs.rmSync(leafTmp, { recursive: true, force: true });
      }
    }
  };

  for (let index = 0; index < serial.length; index += 1) {
    await executeEntry(serial[index], index, 'serial', serialPortBase);
  }

  let nextIndex = 0;
  const runWorker = async (workerId) => {
    const workerPortBase = workerPortBlocks[workerId];
    while (firstError === null) {
      const index = nextIndex;
      if (index >= parallel.length) return;
      nextIndex += 1;
      try {
        await executeEntry(parallel[index], serial.length + index, workerId, workerPortBase);
      } catch (error) {
        if (firstError === null) {
          firstError = error instanceof Error ? error : new Error(String(error));
        }
        return;
      }
    }
  };

  if (parallel.length > 0) {
    await Promise.all(Array.from({ length: workerCount }, (_unused, workerId) => runWorker(workerId)));
  }
  if (firstError) throw firstError;
  report.completedAt = new Date().toISOString();
  writeTimings(timingFile, report);
  console.log(`deterministic E2E timings: ${timingFile}`);
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    await runMain();
  } catch (error) {
    console.error(`deterministic E2E runner failed: ${error.stack ?? error}`);
    process.exitCode = 1;
  }
}
