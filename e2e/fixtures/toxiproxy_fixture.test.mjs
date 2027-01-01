import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import test from 'node:test';
import { createAwakenServerClient } from '../../packages/server/dist/index.js';
import { startToxiproxy } from './toxiproxy_fixture.mjs';

test('toxiproxy fixture injects real latency, TCP reset_peer, timeout, and SSE packet slicing', async () => {
  // Cause/effect table:
  // T1 clean proxy => exact HTTP & SSE payload preserved;
  // T2 latency toxic (150ms) => request succeeds with measurable latency >= 120ms;
  // T3 reset_peer toxic => client receives real TCP reset error (fails closed);
  // T4 timeout toxic => bounded AbortSignal.timeout fires without hanging;
  // T5 slicer toxic (7-byte TCP segments) => fragmented SSE frames reassemble intact;
  // T6 resetAll => baseline fast path restored.
  const upstream = createServer((req, res) => {
    if (req.url === '/sse') {
      res.writeHead(200, {
        'content-type': 'text/event-stream',
        'cache-control': 'no-cache',
      });
      res.write('event: token\ndata: {"seq":1,"text":"hello-world"}\n\n');
      res.write('event: done\ndata: {"seq":2,"ok":true}\n\n');
      res.end();
      return;
    }
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ ok: true, path: req.url }));
  });
  await new Promise((resolve) => upstream.listen(0, '127.0.0.1', resolve));
  const upstreamPort = upstream.address().port;

  let toxi;
  try {
    toxi = await startToxiproxy();
    const proxy = await toxi.createProxy({
      name: 'awaken_http_fault_test',
      upstream: `127.0.0.1:${upstreamPort}`,
    });
    const proxyBase = `http://127.0.0.1:${proxy.port}`;

    // T1: clean pass-through
    const clean = await fetch(`${proxyBase}/health`, { signal: AbortSignal.timeout(2000) });
    assert.equal(clean.status, 200);
    assert.deepEqual(await clean.json(), { ok: true, path: '/health' }, 'T1 clean pass-through');

    // T2: latency toxic (150ms downstream)
    await toxi.addToxic(proxy.name, {
      name: 'inject_latency',
      type: 'latency',
      stream: 'downstream',
      attributes: { latency: 150, jitter: 0 },
    });
    const t0 = Date.now();
    const delayed = await fetch(`${proxyBase}/latency`, { signal: AbortSignal.timeout(2000) });
    const elapsedMs = Date.now() - t0;
    assert.equal(delayed.status, 200);
    assert.ok(elapsedMs >= 120, `T2 expected >=120ms latency, got ${elapsedMs}ms`);
    await toxi.removeToxic(proxy.name, 'inject_latency');

    // T3: reset_peer (real TCP RST)
    await toxi.addToxic(proxy.name, {
      name: 'inject_rst',
      type: 'reset_peer',
      stream: 'downstream',
      attributes: { timeout: 0 },
    });
    await assert.rejects(
      fetch(`${proxyBase}/rst`, { signal: AbortSignal.timeout(2000) }),
      /fetch failed|ECONNRESET|socket|other side closed/u,
      'T3 reset_peer must surface TCP reset error'
    );
    await toxi.removeToxic(proxy.name, 'inject_rst');

    // T4: black-hole timeout (bounded AbortSignal fails closed)
    await toxi.addToxic(proxy.name, {
      name: 'inject_blackhole',
      type: 'timeout',
      stream: 'downstream',
      attributes: { timeout: 0 },
    });
    await assert.rejects(
      fetch(`${proxyBase}/hung`, { signal: AbortSignal.timeout(200) }),
      (err) => err?.name === 'TimeoutError' || err?.name === 'AbortError',
      'T4 black-hole must trip bounded client timeout without hanging'
    );
    await toxi.removeToxic(proxy.name, 'inject_blackhole');

    // T5: TCP packet slicer (7-byte chunks) over SSE stream
    await toxi.addToxic(proxy.name, {
      name: 'inject_slicer',
      type: 'slicer',
      stream: 'downstream',
      attributes: { average_size: 7, size_variation: 3, delay: 1000 },
    });
    const sseRes = await fetch(`${proxyBase}/sse`, { signal: AbortSignal.timeout(3000) });
    assert.equal(sseRes.status, 200);
    const sseBody = await sseRes.text();
    assert.ok(sseBody.includes('event: token'), 'T5 fragmented SSE token event preserved');
    assert.ok(sseBody.includes('"ok":true'), 'T5 fragmented SSE done event preserved');

    // T6: resetAll restores clean baseline
    await toxi.resetAll();
    const afterReset = await fetch(`${proxyBase}/recovered`, { signal: AbortSignal.timeout(2000) });
    assert.equal(afterReset.status, 200);
    assert.deepEqual(await afterReset.json(), { ok: true, path: '/recovered' }, 'T6 recovered');
  } finally {
    if (toxi) await toxi.stop();
    await new Promise((resolve) => upstream.close(resolve));
  }
});

test('@awaken/server client fails closed on real Toxiproxy reset_peer and black-hole timeout, then recovers', async () => {
  const upstream = createServer((req, res) => {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ session_id: 'sesn_toxi_1', sandbox_state: 'suspended' }));
  });
  await new Promise((resolve) => upstream.listen(0, '127.0.0.1', resolve));
  const upstreamPort = upstream.address().port;

  let toxi;
  try {
    toxi = await startToxiproxy();
    const proxy = await toxi.createProxy({
      name: 'awaken_server_sdk_fault_test',
      upstream: `127.0.0.1:${upstreamPort}`,
    });
    const client = createAwakenServerClient({
      baseUrl: `http://127.0.0.1:${proxy.port}`,
      apiKey: 'fixture-toxiproxy-key', // awaken-allow(secret): synthetic unit-test fixture
      timeoutMs: 250,
    });

    // Baseline call succeeds through Toxiproxy.
    const ok = await client.suspendSandbox('sesn_toxi_1');
    assert.equal(ok.sandboxState, 'suspended');

    // TCP reset_peer fails closed.
    await toxi.addToxic(proxy.name, {
      name: 'sdk_rst',
      type: 'reset_peer',
      stream: 'downstream',
      attributes: { timeout: 0 },
    });
    await assert.rejects(
      client.suspendSandbox('sesn_toxi_1'),
      /fetch failed|ECONNRESET|socket|other side closed/u,
      'SDK must surface TCP RST rather than hanging'
    );
    await toxi.removeToxic(proxy.name, 'sdk_rst');

    // Black-hole timeout trips @awaken/server bounded timeoutMs (250ms).
    await toxi.addToxic(proxy.name, {
      name: 'sdk_blackhole',
      type: 'timeout',
      stream: 'downstream',
      attributes: { timeout: 0 },
    });
    const t0 = Date.now();
    await assert.rejects(
      client.suspendSandbox('sesn_toxi_1'),
      (err) => err?.name === 'TimeoutError' || err?.name === 'AbortError',
      'SDK bounded timeoutMs must fire on black-hole link'
    );
    assert.ok(Date.now() - t0 < 2000, 'bounded timeout did not stall');

    // Resetting toxics restores normal SDK operation immediately.
    await toxi.resetAll();
    const recovered = await client.suspendSandbox('sesn_toxi_1');
    assert.equal(recovered.sandboxState, 'suspended');
  } finally {
    if (toxi) await toxi.stop();
    await new Promise((resolve) => upstream.close(resolve));
  }
});
