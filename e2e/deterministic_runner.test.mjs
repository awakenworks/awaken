import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import {
  assertCanonicalPortOwnership,
  assignShard,
  defaultDeterministicJobs,
  expandSuites,
  fileDigest,
  formatBufferedLeafOutput,
  orderForConcurrency,
  parseJobs,
  parseShard,
  partitionForConcurrency,
  prebuiltDirectory,
  prebuildFingerprint,
  preparedEnvironment,
  timingWeights,
  validPrebuiltManifest,
  verifyInstalledDependencies,
  withoutAmbientProviderKeys,
} from './deterministic_runner.mjs';
import {
  AWAKEN_BIN_ENV,
  SCENARIO_HOST_BIN_ENV,
  WORKER_BIN_ENV,
  scenarioHandCompanionPath,
} from './cargo_binary.mjs';
import { snapshotExecutable } from './executable_snapshot.mjs';

const E2E_ROOT_FOR_TEST = path.dirname(fileURLToPath(import.meta.url));

// Child-environment decision table. C1 provider-independent exact API_KEY;
// C2 vendor/case-varied *_API_KEY; C3 similarly named files and ordinary
// variables; C4 an explicit fixture key is layered after filtering. Effects:
// E1 C1/C2 are absent, E2 C3 is retained, E3 C4 remains possible at the child
// edge. This helper owns only inherited-environment isolation; the production
// process remains the authority that rejects any final ambient key.
test('filters inherited provider keys without removing files or later fixtures', () => {
  const clean = withoutAmbientProviderKeys({
    API_KEY: 'generic',
    anthropic_api_key: 'vendor',
    DEEPSEEK_API_KEY_FILE: '/run/secret',
    AWAKEN_MCP_BEARER_TOKEN: 'token',
  });
  assert.deepEqual(clean, {
    DEEPSEEK_API_KEY_FILE: '/run/secret',
    AWAKEN_MCP_BEARER_TOKEN: 'token',
  });
  assert.equal({ ...clean, ANTHROPIC_API_KEY: 'fixture' }.ANTHROPIC_API_KEY, 'fixture');
});

// Executable snapshot cause/effect table: C1 source and destination may be on
// different filesystems; C2 source is not executable; C3 source may later be
// rebuilt. Effects: E1 snapshot succeeds without hard-link assumptions; E2 it
// is executable; E3 bytes are independent. Rule S1 C1+C2+C3 => E1+E2+E3.
// A content copy plus post-copy source mutation is the smallest deterministic
// oracle for all three effects and remains valid on single-filesystem CI hosts.
// POSIX mode bits are not a Windows executable-admission contract. Windows
// launchability is exercised by the real Cargo snapshot test, not a 0755 mask.
test('snapshots an independent executable without filesystem-link assumptions', () => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-executable-snapshot-'));
  try {
    const source = path.join(directory, 'source');
    const destination = path.join(directory, 'nested', 'snapshot');
    fs.writeFileSync(source, 'first');
    assert.equal(snapshotExecutable(source, destination), destination);
    assert.equal(fs.readFileSync(destination, 'utf8'), 'first');
    if (process.platform !== 'win32') {
      assert.equal(fs.statSync(destination).mode & 0o777, 0o755);
    }
    fs.writeFileSync(source, 'second');
    assert.equal(fs.readFileSync(destination, 'utf8'), 'first');
  } finally {
    fs.rmSync(directory, { recursive: true, force: true });
  }
});

// Cause/effect decision table:
// C1 nested suite, C2 npm pretest hook, C3 cycle; E1 ordered leaf commands,
// E2 pretest executes exactly once before test, E3 cycle fails closed.
// R1 C1+!C3 -> E1; R2 C1+C2+!C3 -> E2; R3 C3 -> E3.
test('expands the package-owned suite graph without a second scenario list', () => {
  const scripts = {
    pretest: 'node prepare.mjs',
    test: 'node base.mjs',
    protocols: 'node protocol.mjs',
    aggregate: 'npm run test && npm run protocols',
  };
  assert.deepEqual(
    expandSuites(scripts, ['aggregate']).map((entry) => entry.command),
    ['node prepare.mjs', 'node base.mjs', 'node protocol.mjs'],
  );
  assert.throws(
    () => expandSuites({ first: 'npm run second', second: 'npm run first' }, ['first']),
    /cyclic npm suite/,
  );
});

// Port-ownership cause/effect graph: C1 command uses the harness-assigned block;
// C2 command injects E2E_PORT; C3 command injects E2E_WORKER_PORT. E1 execute
// with one port owner; E2 fail before prebuild. Decision rules: R1 C1 -> E1;
// R2 C2|C3 -> E2. FMECA: a fixed 38xxx override can collide with a transient
// client socket and make a functional scenario nondeterministically fail; early
// rejection makes the duplicate configuration path detectable and recoverable.
test('rejects deterministic commands that duplicate harness port ownership', () => {
  assert.doesNotThrow(() => assertCanonicalPortOwnership([
    { command: 'node managed_e2e.mjs', owner: 'test' },
  ]));
  assert.throws(
    () => assertCanonicalPortOwnership([
      { command: 'cross-env E2E_PORT=38424 node managed_e2e.mjs', owner: 'test' },
    ]),
    /overrides harness-owned port allocation/u,
  );
  assert.throws(
    () => assertCanonicalPortOwnership([
      { command: 'E2E_WORKER_PORT=38474 node worker_e2e.mjs', owner: 'test' },
    ]),
    /overrides harness-owned port allocation/u,
  );
});

test('fails before prebuild when installed E2E SDKs drift from package-lock', () => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-e2e-deps-'));
  const installed = path.join(directory, 'node_modules', '@ai-sdk', 'react');
  fs.mkdirSync(installed, { recursive: true });
  const packageDocument = { dependencies: { '@ai-sdk/react': '^4.0.54' } };
  const lockDocument = {
    packages: { 'node_modules/@ai-sdk/react': { version: '4.0.54' } },
  };
  try {
    fs.writeFileSync(path.join(installed, 'package.json'), JSON.stringify({ version: '2.0.212' }));
    assert.throws(
      () => verifyInstalledDependencies(packageDocument, lockDocument, directory),
      /installed=2\.0\.212, locked=4\.0\.54.*npm --prefix e2e ci/,
    );
    fs.writeFileSync(path.join(installed, 'package.json'), JSON.stringify({ version: '4.0.54' }));
    assert.doesNotThrow(() => verifyInstalledDependencies(packageDocument, lockDocument, directory));
    const transitive = path.join(installed, 'node_modules', 'transitive-sdk');
    fs.mkdirSync(transitive, { recursive: true });
    lockDocument.packages['node_modules/@ai-sdk/react/node_modules/transitive-sdk'] = {
      version: '1.0.0',
    };
    fs.writeFileSync(path.join(transitive, 'package.json'), JSON.stringify({ version: '1.0.0' }));
    assert.doesNotThrow(() => verifyInstalledDependencies(packageDocument, lockDocument, directory));
    fs.writeFileSync(path.join(transitive, 'package.json'), JSON.stringify({ version: '2.0.0' }));
    assert.throws(
      () => verifyInstalledDependencies(packageDocument, lockDocument, directory),
      /transitive-sdk: installed=2\.0\.0, locked=1\.0\.0/,
    );
  } finally {
    fs.rmSync(directory, { recursive: true, force: true });
  }
});

// Cause/effect decision table:
// C1 valid one-based shard, C2 invalid bounds, C3 historical duration present;
// E1 every command belongs to exactly one shard, E2 invalid input is rejected,
// E3 the longest commands are balanced rather than colocated.
// R1 C1+!C3 -> E1; R2 C2 -> E2; R3 C1+C3 -> E1+E3.
test('partitions commands exactly once and balances historical durations', () => {
  assert.deepEqual(parseShard('2/3'), { index: 1, total: 3 });
  assert.throws(() => parseShard('0/3'), /invalid shard/);
  const commands = ['a', 'b', 'c', 'd'].map((command) => ({ command, owner: 'suite' }));
  const weights = timingWeights({
    commands: [
      { command: 'a', durationMs: 10 },
      { command: 'b', durationMs: 9 },
      { command: 'c', durationMs: 1 },
      { command: 'd', durationMs: 1 },
    ],
  });
  const first = assignShard(commands, { index: 0, total: 2 }, weights);
  const second = assignShard(commands, { index: 1, total: 2 }, weights);
  assert.deepEqual(new Set([...first, ...second].map((entry) => entry.command)), new Set(['a', 'b', 'c', 'd']));
  assert.equal(first.length + second.length, commands.length);
  assert.notEqual(first.some((entry) => entry.command === 'a'), first.some((entry) => entry.command === 'b'));
});

// Cache-key decision table: C1 environment affects generated machine code,
// C2 environment only relocates Cargo state; E1 invalidate reusable binaries,
// E2 keep the cache portable between builder and shard jobs.
// R1 C1 -> E1; R2 C2 -> E2.
test('fingerprints build inputs but ignores Cargo storage locations', () => {
  const baseline = prebuildFingerprint({});
  assert.equal(prebuildFingerprint({ CARGO_TARGET_DIR: '/different/target' }), baseline);
  assert.notEqual(prebuildFingerprint({ RUSTFLAGS: '-C target-cpu=native' }), baseline);
  assert.notEqual(prebuildFingerprint({ CARGO_PROFILE_RELEASE_LTO: 'true' }), baseline);
});

// Leaf-Cargo cause/effect graph: C1 the caller omits CARGO_TARGET_DIR; C2 the
// caller explicitly supplies one; C3 a deterministic leaf invokes Cargo after
// prebuild. Effects: E1 C3 uses this checkout's target and cannot observe an
// artifact from another worktree; E2 an explicit isolated target is preserved.
// Constraint: preparedEnvironment is the single environment handoff for every
// deterministic command. Decision rules: R1 C1+C3=>E1; R2 C2+C3=>E2.
test('fences Cargo invoked by deterministic leaf scenarios to one checkout', () => {
  const suffix = process.platform === 'win32' ? '.exe' : '';
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-runner-cargo-target-'));
  const explicitTarget = path.join(directory, 'explicit-target');
  try {
    const binaries = {
      [AWAKEN_BIN_ENV]: path.join(directory, `awaken${suffix}`),
      [SCENARIO_HOST_BIN_ENV]: path.join(directory, `awaken-scenario-host${suffix}`),
      [WORKER_BIN_ENV]: path.join(directory, `awaken-worker${suffix}`),
    };
    for (const executable of Object.values(binaries)) fs.writeFileSync(executable, 'fixture');
    fs.writeFileSync(scenarioHandCompanionPath(binaries[SCENARIO_HOST_BIN_ENV]), 'fixture');

    assert.equal(
      preparedEnvironment(binaries).CARGO_TARGET_DIR,
      path.resolve(E2E_ROOT_FOR_TEST, '..', 'target'),
      'R1',
    );
    assert.equal(
      preparedEnvironment({ ...binaries, CARGO_TARGET_DIR: explicitTarget }).CARGO_TARGET_DIR,
      explicitTarget,
      'R2',
    );
  } finally {
    fs.rmSync(directory, { recursive: true, force: true });
  }
});

// Prebuilt-location cause/effect graph: C1 caller supplies a shared artifact
// directory; C2 no directory is supplied; C3 namespace E2Es expose only the
// repository target as generated writable state. Effects: E1 preserve C1
// exactly; E2 select the ignored target cache visible inside C3. Constraint K1:
// location never changes the source/build fingerprint or creates a second
// artifact owner. Decision rules: R1 C1->E1; R2 !C1&&C3->E2.
test('keeps the canonical prebuilt set visible to read-only namespace E2Es', () => {
  assert.equal(prebuiltDirectory('/shared/e2e'), '/shared/e2e', 'R1');
  assert.equal(prebuiltDirectory(undefined), 'target/e2e-prebuilt', 'R2');
});

// Artifact consistency boundary: C1 all four immutable artifacts exist, C2 a
// current-schema manifest publishes only a subset, C3 source/build fingerprint
// matches, C4 binary digests match, C5 an older schema lacks a newly required
// artifact. Effects: E1 reuse one exact set without Cargo; E2 fail before a
// shard can combine a partially published current set; E3 invalidate stale or
// mismatched caches through the sole builder. Rules: R1 C1+C3+C4=>E1;
// R2 C2=>E2; R3 C1+(!C3|!C4)=>E3; R4 C5=>E3 (covered by the prebuild upgrade
// integration gate, because the unit suite must not compile workspace bins).
test('reuses only a complete explicit prebuilt artifact set', () => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-runner-test-'));
  const suffix = process.platform === 'win32' ? '.exe' : '';
  try {
    const awaken = path.join(directory, `awaken${suffix}`);
    const scenarioHost = path.join(directory, `awaken-scenario-host${suffix}`);
    const handCompanion = scenarioHandCompanionPath(scenarioHost);
    const worker = path.join(directory, `awaken-worker${suffix}`);
    fs.writeFileSync(path.join(directory, 'manifest.json'), JSON.stringify({ version: 3 }));
    fs.writeFileSync(awaken, 'awaken');
    assert.throws(() => preparedEnvironment({}, directory), /incomplete E2E prebuilt directory/);
    fs.writeFileSync(scenarioHost, 'scenario');
    assert.throws(() => preparedEnvironment({}, directory), /incomplete E2E prebuilt directory/);
    fs.writeFileSync(worker, 'worker');
    assert.throws(() => preparedEnvironment({}, directory), /incomplete E2E prebuilt directory/);
    fs.writeFileSync(handCompanion, 'hand');
    const fingerprint = prebuildFingerprint({});
    const dependencyLockDigest = fileDigest(path.join(E2E_ROOT_FOR_TEST, 'package-lock.json'));
    const manifest = {
      version: 3,
      fingerprint,
      dependencyLockDigest,
      binaries: {
        awaken: fileDigest(awaken),
        scenarioHost: fileDigest(scenarioHost),
        handCompanion: fileDigest(handCompanion),
        worker: fileDigest(worker),
      },
    };
    fs.writeFileSync(path.join(directory, 'manifest.json'), JSON.stringify(manifest));
    const environment = preparedEnvironment({}, directory);
    assert.equal(environment[AWAKEN_BIN_ENV], awaken);
    assert.equal(environment[SCENARIO_HOST_BIN_ENV], scenarioHost);
    assert.equal(environment[WORKER_BIN_ENV], worker);
    fs.writeFileSync(awaken, 'corrupt');
    assert.equal(
      validPrebuiltManifest(
        manifest,
        fingerprint,
        dependencyLockDigest,
        awaken,
        scenarioHost,
        handCompanion,
        worker,
      ),
      false,
    );
  } finally {
    fs.rmSync(directory, { recursive: true, force: true });
  }
});

test('bounds E2E worker concurrency and schedules heavy orchestrators first', () => {
  const defaultJobs = parseJobs(undefined);
  assert.ok(Number.isInteger(defaultJobs) && defaultJobs >= 2 && defaultJobs <= 6);
  const gib = 1024 * 1024 * 1024;
  assert.equal(defaultDeterministicJobs(32, 24 * gib), 6);
  assert.equal(defaultDeterministicJobs(32, 14 * gib), 4);
  assert.equal(defaultDeterministicJobs(32, 8 * gib), 2);
  assert.equal(defaultDeterministicJobs(8, 32 * gib), 2);
  assert.equal(parseJobs('1'), 1);
  assert.equal(parseJobs('6'), 6);
  assert.throws(() => parseJobs('0'), /invalid --jobs/);
  assert.throws(() => parseJobs('17'), /maximum is 16/);
  assert.throws(() => parseJobs('abc'), /invalid --jobs/);

  const entries = [
    { command: 'node a.mjs', owner: 'suite' },
    { command: 'npx tsx stage_change_coverage_e2e.ts', owner: 'suite' },
    { command: 'node b.mjs', owner: 'suite' },
    { command: 'node conformance/run_managed_sdk_anchor_behavior_owners.mjs', owner: 'suite' },
  ];
  assert.deepEqual(
    orderForConcurrency(entries, 1).map((entry) => entry.command),
    entries.map((entry) => entry.command),
  );
  assert.deepEqual(
    orderForConcurrency(entries, 4).map((entry) => entry.command),
    [
      'npx tsx stage_change_coverage_e2e.ts',
      'node conformance/run_managed_sdk_anchor_behavior_owners.mjs',
      'node a.mjs',
      'node b.mjs',
    ],
  );
});

test('isolates harness lifecycle and multi-server endurance E2Es in a serial pass when parallel', () => {
  const entries = [
    { command: 'node harness_process_lifecycle_e2e.mjs', owner: 'test > pretest' },
    { command: 'node a.mjs', owner: 'test' },
    { command: 'npx tsx stage_change_coverage_e2e.ts', owner: 'test:runtime-stages' },
    { command: 'node v1_release_candidate_coverage_e2e.mjs', owner: 'test:coverage-gaps' },
    { command: 'node local_storage_data_ops_e2e.mjs', owner: 'test:coverage-gaps' },
    { command: 'SESSION_ENVIRONMENT_TIER=${AWAKEN_E2E_CONTAINER_ENGINE:-docker} tsx hand_brain_remote_worker_e2e.ts', owner: 'test:runtime-stages > test:hand-brain-container' },
    { command: 'node b.mjs', owner: 'test' },
  ];

  const single = partitionForConcurrency(entries, 1);
  assert.deepEqual(single.serial, []);
  assert.deepEqual(
    single.parallel.map((entry) => entry.command),
    entries.map((entry) => entry.command),
  );

  const parallel = partitionForConcurrency(entries, 4);
  assert.deepEqual(
    parallel.serial.map((entry) => entry.command),
    [
      'node harness_process_lifecycle_e2e.mjs',
      'node v1_release_candidate_coverage_e2e.mjs',
      'node local_storage_data_ops_e2e.mjs',
      'SESSION_ENVIRONMENT_TIER=${AWAKEN_E2E_CONTAINER_ENGINE:-docker} tsx hand_brain_remote_worker_e2e.ts',
    ],
  );
  assert.deepEqual(
    parallel.parallel.map((entry) => entry.command),
    [
      'npx tsx stage_change_coverage_e2e.ts',
      'node a.mjs',
      'node b.mjs',
    ],
  );
});

test('quiets passing buffered leaf output by default while keeping full diagnostics on failure or verbose opt-in', () => {
  const header = '[e2e 3/20] node recovery_e2e.mjs';
  const timing = { durationMs: 4250 };
  const verboseLogs = 'INFO recovery line 1\nINFO recovery line 2\n';

  const quietPass = formatBufferedLeafOutput(
    header,
    timing,
    { status: 0, signal: null, output: verboseLogs },
    { verbose: false },
  );
  assert.equal(quietPass, '[e2e 3/20] node recovery_e2e.mjs (4.3s) PASS\n');
  assert.doesNotMatch(quietPass, /INFO recovery line/);

  const verbosePass = formatBufferedLeafOutput(
    header,
    timing,
    { status: 0, signal: null, output: verboseLogs },
    { verbose: true },
  );
  assert.match(verbosePass, /\[e2e 3\/20\] node recovery_e2e\.mjs \(4\.3s\) PASS/);
  assert.match(verbosePass, /INFO recovery line 1/);

  const failedExit = formatBufferedLeafOutput(
    header,
    timing,
    { status: 1, signal: null, output: `${verboseLogs}AssertionError: mismatch\n` },
    { verbose: false },
  );
  assert.match(failedExit, /FAIL \(status=1\)/);
  assert.match(failedExit, /AssertionError: mismatch/);

  const failedSignal = formatBufferedLeafOutput(
    header,
    timing,
    { status: null, signal: 'SIGKILL', output: 'OOM killed\n' },
    { verbose: false },
  );
  assert.match(failedSignal, /FAIL \(status=SIGKILL\)/);
  assert.match(failedSignal, /OOM killed/);
});
