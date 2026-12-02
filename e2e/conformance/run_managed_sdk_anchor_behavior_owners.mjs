// Replay the single Managed behavior-owner graph through every exact supported
// TypeScript SDK anchor. The child runner derives each historical operation
// subset from that package's generated source; this orchestrator owns versions
// and process isolation only, never a second operation or scenario list.

import { spawn } from 'node:child_process';
import { resolve } from 'node:path';
import {
  installedPackage,
  readSdkMatrix,
  validateSdkMatrix,
} from '../../packages/managed-sdk-oracle/src/conformance/clients.mjs';

const runner = resolve(import.meta.dirname, 'run_managed_sdk_behavior_owners.mjs');
const matrix = validateSdkMatrix(readSdkMatrix());
const {
  ANTHROPIC_SDK_CONFORMANCE_CANDIDATE: _candidateModule,
  ANTHROPIC_SDK_CONFORMANCE_CANDIDATE_VERSION: _candidateVersion,
  ...baseEnvironment
} = process.env;

// Version-matrix causal graph: every anchor selects one exact official SDK,
// then delegates to the single operation/owner graph. Running all anchors even
// after one fails makes the gate report the complete compatibility frontier in
// one invocation; it does not introduce another operation or behavior list.
const anchorFailures = [];
const rawAnchorJobs = process.env.AWAKEN_SDK_ANCHOR_JOBS?.trim();
const anchorJobs = rawAnchorJobs
  ? Math.max(1, Math.min(matrix.length, Number.parseInt(rawAnchorJobs, 10) || 1))
  : Math.min(3, matrix.length);
const buffered = anchorJobs > 1;
const rawBasePort = Number.parseInt(baseEnvironment.E2E_PORT ?? '', 10);
const anchorBasePort = Number.isInteger(rawBasePort) && rawBasePort >= 20_000
  && rawBasePort + matrix.length * 100 <= 30_000
  ? rawBasePort
  : 25_000;
let nextAnchor = 0;

const runAnchorWorker = async () => {
  while (true) {
    const index = nextAnchor;
    if (index >= matrix.length) return;
    nextAnchor += 1;
    const anchor = matrix[index];
    const sdk = installedPackage(anchor.module);
    const header = `[managed-sdk anchor ${index + 1}/${matrix.length}] ${anchor.role} ${sdk.version}`;
    if (!buffered) console.log(header);
    const anchorPort = anchorBasePort + index * 100;
    try {
      const output = await new Promise((resolveAnchor, rejectAnchor) => {
        const child = spawn(process.execPath, [runner], {
          env: {
            ...baseEnvironment,
            ...(buffered
              ? {
                  E2E_PORT: String(anchorPort),
                  E2E_WORKER_PORT: String(anchorPort + 50),
                }
              : {}),
            ANTHROPIC_SDK_RUNTIME_PACKAGE_ROOT: sdk.root,
            AWAKEN_MANAGED_SDK_EXPECTED_VERSION: sdk.version,
            AWAKEN_MANAGED_SDK_HISTORICAL_SUBSET:
              anchor.role === 'current_oracle' ? '0' : '1',
          },
          stdio: buffered ? ['ignore', 'pipe', 'pipe'] : 'inherit',
        });
        let captured = '';
        if (buffered) {
          child.stdout?.on('data', (chunk) => { captured += chunk.toString('utf8'); });
          child.stderr?.on('data', (chunk) => { captured += chunk.toString('utf8'); });
        }
        child.once('error', rejectAnchor);
        child.once('close', (status, signal) => {
          if (buffered) process.stdout.write(`\n${header}\n${captured}`);
          if (signal) rejectAnchor(new Error(`${anchor.id}: behavior owners terminated by ${signal}`));
          else if (status !== 0) {
            rejectAnchor(new Error(`${anchor.id}: behavior owners exited with status ${status}`));
          } else resolveAnchor(captured);
        });
      });
      void output;
    } catch (error) {
      anchorFailures.push(error);
    }
  }
};

await Promise.all(Array.from({ length: anchorJobs }, () => runAnchorWorker()));

if (anchorFailures.length > 0) {
  throw new AggregateError(
    anchorFailures,
    `${anchorFailures.length} Managed SDK anchor behavior matrix entry/entries failed`,
  );
}

console.log(`Managed SDK anchor behavior matrix PASS: ${matrix.length} exact versions.`);
