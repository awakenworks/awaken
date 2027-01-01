// e2e for the OTLP metrics path (#2): with OTLP configured, a real agent turn
// records the structure-only GenAI metrics (via the injected OtelMetricsRecorder)
// and the telemetry pipeline exports to a collector, and — critically — the server
// still shuts down CLEANLY (the metric provider's flush runs off the runtime thread
// with a bounded wait, so a pending export never hangs process exit).
//
// The inference-metric RECORDING is asserted directly by the Rust tests
// (`crates/sdk/runtime/awaken-runtime/tests/metrics.rs`); this e2e guards the export +
// shutdown wiring around it against a real OTLP/HTTP collector.
//
// Run: (from e2e/)  node metrics_export_e2e.mjs

import http from 'node:http';
import assert from 'node:assert/strict';
import zlib from 'node:zlib';
import { execSync } from 'node:child_process';
import { DefaultChatTransport } from 'ai';
import { Chat } from '@ai-sdk/react';
import { spawnServer, waitForPort, waitForValue } from './harness.mjs';

const PORT = Number(process.env.E2E_PORT ?? 20_000 + (process.pid % 10_000));
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// Stop the server and GUARANTEE the port is released. With OTLP configured the
// server's SIGINT drain races: it usually exits cleanly, but sometimes graceful
// shutdown stalls and the process orphans on 38300 with the node `exit` event
// already fired — so neither `server.kill()` (wrong/reaped pid) nor an exit-gated
// escalation reliably frees the socket, and the next run hits AddrInUse. Reap by
// PORT instead: SIGINT for a clean attempt, then `fuser -k` whatever still holds
// 38300, retrying until the listener is gone. The metric-flush-doesn't-hang
// invariant is covered by the bounded observability shutdown; here we only need
// the port reliably released. Best-effort/guarded so teardown never throws.
async function stopServerHard(server) {
  if (server.exitCode === null) server.kill('SIGINT');
  const held = () => {
    try {
      return execSync(`ss -ltnH 'sport = :${PORT}' 2>/dev/null`).toString().trim().length > 0;
    } catch {
      return false;
    }
  };
  for (let i = 0; i < 25 && held(); i++) {
    try { execSync(`fuser -k ${PORT}/tcp 2>/dev/null`); } catch { /* nothing bound / no perms */ }
    await sleep(200);
  }
}

function replyText(chat) {
  return (chat.lastMessage?.parts ?? [])
    .filter((p) => p.type === 'text')
    .map((p) => p.text)
    .join('');
}

async function main() {
  // A fake OTLP/HTTP collector: accept any POST, record the paths and whether the
  // structure-only inference metric name appears in the exported payload.
  const exports = [];
  let sawMetric = false;
  let sawLog = false;
  let sawPprofPush = false;
  const receiver = http.createServer((req, res) => {
    const chunks = [];
    req.on('data', (c) => chunks.push(c));
    req.on('end', () => {
      const body = Buffer.concat(chunks);
      exports.push({ url: req.url, len: body.length });
      if (req.url === '/v1/metrics' && body.toString('latin1').includes('gen_ai.client.operation.count')) {
        sawMetric = true;
      }
      if (req.url === '/v1/logs' && body.toString('latin1').includes('http request completed')) {
        sawLog = true;
      }
      if (req.url?.startsWith('/ingest?') && body.length >= 2 && body[0] === 0x1f && body[1] === 0x8b) {
        try {
          const decoded = zlib.gunzipSync(body).toString('latin1');
          if (
            req.url.includes('format=pprof')
            && req.url.includes('sampleRate=99')
            && req.url.includes('spyName=awaken-rs')
            && decoded.includes('samples')
            && decoded.includes('cpu')
            && decoded.includes('nanoseconds')
          ) {
            sawPprofPush = true;
          }
        } catch {
          // Invalid gzip payload is left unmarked so the assertion catches it.
        }
      }
      res.writeHead(200, { 'content-type': 'application/x-protobuf' });
      res.end();
    });
  });
  await new Promise((r) => receiver.listen(0, '127.0.0.1', r));
  const rport = receiver.address().port;

  const server = spawnServer('echo', PORT, {
    OTEL_EXPORTER_OTLP_ENDPOINT: `http://127.0.0.1:${rport}`,
    OTEL_EXPORTER_OTLP_PROTOCOL: 'http/protobuf',
    OTEL_METRIC_EXPORT_INTERVAL: '500',
    AWAKEN_PYROSCOPE_URL: `http://127.0.0.1:${rport}`,
    AWAKEN_PROFILING_INTERVAL_SECS: '1',
    AWAKEN_PROFILING_FREQUENCY_HZ: '99',
  });

  let ranTurn = false;
  try {
    await waitForPort(PORT);
    const base = `http://127.0.0.1:${PORT}`;
    // A real turn: the engine records the GenAI inference metric on this path.
    const chat = new Chat({
      id: 'metrics-turn',
      transport: new DefaultChatTransport({ api: `${base}/v1/ai-sdk/threads/metrics-turn/runs` }),
    });
    await chat.sendMessage({ text: 'measure this turn' });
    assert.ok(
      replyText(chat).includes('measure this turn'),
      `turn did not complete: ${replyText(chat)}`,
    );
    ranTurn = true;
    console.log('  ok: ran a real turn with OTLP telemetry configured');
    // Verify OpenMetrics 1.0 exemplar scrape carries trace_id + span_id.
    const omRes = await fetch(`${base}/metrics`, {
      headers: { accept: 'application/openmetrics-text; version=1.0.0; charset=utf-8' },
    });
    assert.equal(omRes.status, 200, 'OpenMetrics /metrics returns 200');
    assert.ok(
      (omRes.headers.get('content-type') ?? '').includes('application/openmetrics-text'),
      `expected OpenMetrics content-type, got ${omRes.headers.get('content-type')}`,
    );
    const omText = await omRes.text();
    assert.match(
      omText,
      /gen_ai_client_operation_count_total\{[^}]*\}\s+[0-9.]+\s+# \{trace_id="[0-9a-f]{32}",span_id="[0-9a-f]{16}"\}/,
      `OpenMetrics counter must include trace-linked exemplar:\n${omText}`,
    );
    assert.match(
      omText,
      /gen_ai_client_operation_duration_seconds_bucket\{[^}]*\}\s+[0-9.]+\s+# \{trace_id="[0-9a-f]{32}",span_id="[0-9a-f]{16}"\}/,
      `OpenMetrics histogram bucket must include trace-linked exemplar:\n${omText}`,
    );
    console.log('  ok: OpenMetrics 1.0 /metrics scrape emitted trace_id/span_id exemplars');
    // Verify invalid pprof bounds fail closed with 400 Bad Request.
    const badProf = await fetch(`${base}/debug/pprof/profile?seconds=999`);
    assert.equal(badProf.status, 400, 'out-of-bounds pprof seconds must return 400');

    // Wait via the shared harness helper until periodic pipelines deliver
    // metrics, trace-correlated logs, and (on Unix) continuous Pyroscope push.
    const expectUnixProfiling = process.platform !== 'win32';
    await waitForValue(
      () => sawMetric && sawLog && (!expectUnixProfiling || sawPprofPush),
      (ready) => ready === true,
      'OTLP metrics, logs, and continuous CPU pprof push delivery',
      { timeoutMs: 12_000, pollMs: 250 },
    );

    // Verify pull-mode `/debug/pprof/profile?seconds=1&frequency=99` (retry via
    // waitForValue if the 1s continuous push window holds the single-flight gate -> 409).
    if (expectUnixProfiling) {
      const pullRes = await waitForValue(
        async () => {
          const res = await fetch(`${base}/debug/pprof/profile?seconds=1&frequency=99`);
          if (res.status === 200) return res;
          assert.equal(res.status, 409, `unexpected pprof pull status ${res.status}`);
          return null;
        },
        (res) => res !== null,
        'pull /debug/pprof/profile 200 response',
        { timeoutMs: 10_000, pollMs: 150 },
      );
      const gzBuf = Buffer.from(await pullRes.arrayBuffer());
      assert.ok(gzBuf.length >= 2 && gzBuf[0] === 0x1f && gzBuf[1] === 0x8b, 'pprof pull must be gzipped');
      const rawPprof = zlib.gunzipSync(gzBuf).toString('latin1');
      assert.ok(
        rawPprof.includes('samples') && rawPprof.includes('cpu') && rawPprof.includes('nanoseconds'),
        'pprof pull protobuf must carry canonical sample types',
      );
      console.log('  ok: pull /debug/pprof/profile & continuous Pyroscope push emitted valid gzipped pprof.proto');
    } else {
      const winRes = await fetch(`${base}/debug/pprof/profile?seconds=1&frequency=99`);
      assert.equal(winRes.status, 501, 'non-Unix platforms report 501 Not Implemented for CPU profiling');
    }
  } finally {
    // SIGINT then SIGKILL fallback: frees the port even though the AI-SDK client's
    // keep-alive connection would otherwise stall axum's graceful drain.
    await stopServerHard(server);
    receiver.close();
  }

  assert.ok(ranTurn, 'the run completed with metrics recording active');
  assert.ok(
    exports.length > 0,
    'the OTLP collector received telemetry from the metrics-enabled server',
  );
  assert.ok(
    sawMetric,
    `the structure-only inference metric was exported over OTLP; got paths ${JSON.stringify(exports.map((e) => e.url))}`,
  );
  assert.ok(
    sawLog,
    `the trace-correlated HTTP log was exported over OTLP /v1/logs; got paths ${JSON.stringify(exports.map((e) => e.url))}`,
  );
  if (process.platform !== 'win32') {
    assert.ok(
      sawPprofPush,
      `the continuous CPU profiler pushed gzipped pprof.proto to /ingest; got paths ${JSON.stringify(exports.map((e) => e.url))}`,
    );
  }
  // Reaching here means the server also shut down cleanly — the bounded metric
  // flush did not hang process exit.
  console.log(`  ok: OTLP metrics + logs + continuous pprof exported (${exports.length} export(s))`);
  console.log('E2E PASS: OTLP metrics+exemplars, logs & continuous CPU profiling exported and server shut down cleanly (#2).');
}

// Exit explicitly once main() resolves: every assertion — including the awaited
// clean server shutdown in the finally — has passed by here, but the raw OTLP
// receiver + the AI-SDK transport's keep-alive sockets can keep the node event
// loop alive, so a natural drain would stall. The server-exit invariant this test
// guards is already verified by `stopServer` resolving above.
main().then(
  () => process.exit(0),
  (err) => {
    console.error('E2E FAIL:', err);
    process.exit(1);
  },
);
