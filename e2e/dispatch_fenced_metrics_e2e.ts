// A live stale-attempt race through the durable API. Attempt A remains inside a
// real provider call while its lease is expired and recovered. B receives a
// higher claim epoch but cannot replay A's unknown model effect; A's late
// commit is fenced. A returned A slot may close, while B's failed entry keeps
// its own slot occupied. The process OTLP pipeline exports both counters.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import { DatabaseSync } from 'node:sqlite';
import { Chat } from '@ai-sdk/react';
import { DefaultChatTransport } from 'ai';
// @ts-ignore -- shared JavaScript harness intentionally serves TS scenarios.
import { realServerEnv, spawnServer, startUpstream, stopServer, waitForPort } from './harness.mjs';

const PORT = Number(process.env.E2E_PORT ?? 38321);
const STORE = `/tmp/awaken-dispatch-fenced-${process.pid}`;
const THREAD = `dispatch-fenced-${process.pid}`;

async function waitUntil(label: string, predicate: () => boolean | Promise<boolean>, timeout = 20_000) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    if (await predicate()) return;
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  throw new Error(`timed out waiting for ${label}`);
}

async function main() {
  fs.rmSync(STORE, { recursive: true, force: true });
  fs.mkdirSync(STORE, { recursive: true });
  const metricPayloads: Buffer[] = [];
  const collector = http.createServer((request, response) => {
    const chunks: Buffer[] = [];
    request.on('data', (chunk) => chunks.push(chunk));
    request.on('end', () => {
      const body = Buffer.concat(chunks);
      if (request.url === '/v1/metrics') {
        metricPayloads.push(body);
      }
      response.writeHead(200, { 'content-type': 'application/x-protobuf' });
      response.end();
    });
  });
  await new Promise<void>((resolve) => collector.listen(0, '127.0.0.1', resolve));
  const collectorPort = (collector.address() as { port: number }).port;
  const upstream = await startUpstream('echo', { firstDelayMs: 4_000 });
  const { server, baseUrl } = spawnServer('real', PORT, {
    ...realServerEnv('echo', upstream),
    SESSION_DEPLOYMENT_INGRESS: 'durable',
    SESSION_DEPLOYMENT_STORAGE_DIR: STORE,
    OTEL_EXPORTER_OTLP_ENDPOINT: `http://127.0.0.1:${collectorPort}`,
    OTEL_EXPORTER_OTLP_PROTOCOL: 'http/protobuf',
    OTEL_METRIC_EXPORT_INTERVAL: '200',
  });

  try {
    await waitForPort(PORT, 180_000, server);
    const chat = new Chat({
      id: THREAD,
      transport: new DefaultChatTransport({ api: `${baseUrl}/v1/ai-sdk/threads/${THREAD}/runs` }),
    });
    const run = chat.sendMessage({ text: 'commit exactly once after recovery' });
    await waitUntil('attempt A to enter provider inference', () => upstream.received >= 1);

    const database = `${STORE}/dispatch.db`;
    // Fencing cause graph and decision table:
    // C1 attempt A is running; C2 its lease expires; C3 a replacement claims the
    // next epoch; C4 attempt A returns late. C1+C2+C3+C4 => the old settlement is
    // rejected and both awaken.dispatch.runs.recovered and
    // awaken.dispatch.commits.fenced are exported by this same process.
    //
    // | Rule | C1 | C2 | C3 | C4 | Expected |
    // |---|---|---|---|---|---|
    // | F1 | T | F | F | T | ordinary attempt A commit |
    // | F2 | T | T | T | F | B owns a higher epoch but cannot replay A |
    // | F3 | T | T | T | T | A fenced; B cannot replay; both metrics emitted |
    //
    // Node's in-process SQLite keeps lease-boundary control portable and avoids
    // making an external sqlite3 executable part of the E2E environment contract.
    const connection = new DatabaseSync(database);
    let firstEpoch: number;
    let runId: string;
    try {
      connection.exec('PRAGMA busy_timeout = 10000');
      const first = connection.prepare(
        "SELECT run_id, lease_epoch, active_attempt_epoch FROM runtime_dispatch WHERE status = 'running'",
      ).get() as { run_id: string; lease_epoch: number; active_attempt_epoch: number | null };
      assert.equal(first.active_attempt_epoch, first.lease_epoch,
        'F1 current physical attempt entered before lease expiry');
      firstEpoch = first.lease_epoch;
      runId = first.run_id;
      connection.exec("UPDATE runtime_dispatch SET lease_until = 0 WHERE status = 'running'");
    } finally {
      connection.close();
    }
    const recovery = await fetch(`${baseUrl}/v1/durable/threads/${THREAD}/reconcile`, { method: 'POST' });
    const recoveryBody = await recovery.text();
    assert.equal(recovery.status, 200, recoveryBody);
    const recovered = JSON.parse(recoveryBody) as { recovered?: string[] };
    const recoveredByRequest = recovered.recovered ?? [];
    assert.ok(
      recoveredByRequest.length <= 1,
      `one expired dispatch cannot produce multiple reconcile winners: ${recoveryBody}`,
    );

    // The process-level pool and operator reconcile may race for the same
    // expired lease. The durable row, not response cardinality, proves B's
    // higher epoch and retained execution exclusion. A's slot may close on its
    // actual return, so B may own the occupied slot after its refused entry.
    await waitUntil('replacement claim with an occupied physical attempt', () => {
      const observation = new DatabaseSync(database, { readOnly: true });
      try {
        const row = observation.prepare(
          'SELECT lease_epoch, active_attempt_epoch FROM runtime_dispatch WHERE run_id = ?',
        ).get(runId) as { lease_epoch: number; active_attempt_epoch: number | null } | undefined;
        return row !== undefined && row.lease_epoch > firstEpoch
          && row.active_attempt_epoch !== null;
      } finally {
        observation.close();
      }
    });
    await run;
    await waitUntil(
      'stale attempt fenced metric export',
      () => metricPayloads.some((body) => body.includes(Buffer.from('awaken.dispatch.commits.fenced'))),
      20_000,
    );
    await waitUntil(
      'expired-lease recovery metric export',
      () => metricPayloads.some((body) => body.includes(Buffer.from('awaken.dispatch.runs.recovered'))),
      20_000,
    );
    assert.equal(
      upstream.received,
      1,
      'F2/F3 the replacement never replays the unknown model operation',
    );
    console.log('DISPATCH FENCED METRICS TS API E2E PASS: expired claim and stale commit exported recovered/fenced counters without model replay.');
  } finally {
    await stopServer(server);
    upstream.close();
    await new Promise<void>((resolve) => collector.close(() => resolve()));
    fs.rmSync(STORE, { recursive: true, force: true });
  }
}

main().catch((error) => {
  console.error('E2E FAIL:', error);
  process.exitCode = 1;
});
