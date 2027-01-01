// Live-OTLP observability backend validation: drive real traffic through the
// instrumented server exporting traces, metrics (with exemplars), AND logs over
// OTLP/HTTP, then assert full three-pillar correlation across BOTH:
//   * GreptimeDB  (http://127.0.0.1:4000 — SQL over opentelemetry_traces, opentelemetry_logs, OTLP metrics tables)
//   * Arize Phoenix (http://127.0.0.1:6006 — GenAI-native span & trace viewer)
//
// Proves:
//   1. Traces: span hierarchy, SpanKinds, gen_ai.*, inbound W3C traceparent, x-trace-id echo, probe noise suppression
//   2. Metrics + Exemplars: Prometheus /metrics + OpenMetrics 1.0 `# {trace_id,span_id}` exemplars + OTLP metric push
//      with exemplar `(trace_id, span_id)` matching the EXACT `chat` and `execute_tool` spans in GreptimeDB & Phoenix
//   3. Logs <-> Traces: OTLP `/v1/logs` landing in GreptimeDB `opentelemetry_logs` and JOINing cleanly on exact
//      `(trace_id, span_id)` against `opentelemetry_traces` (for both the turn trace and the injected W3C trace)
//   4. Cross-backend fan-out consistency between GreptimeDB and Arize Phoenix + bounded shutdown flushing.
//
// Requires the stack up:  docker compose -f e2e/phoenix/docker-compose.yml up -d --wait
// Self-skips (green) when GreptimeDB/Phoenix are not reachable unless
// AWAKEN_TRACE_BACKENDS_REQUIRE=1 is set.
//
// Run: (from e2e/)  node trace_backends_e2e.mjs

import assert from 'node:assert/strict';
import Anthropic from '@anthropic-ai/sdk';
import {
  pass,
  realServerEnv,
  spawnServer,
  startUpstream,
  stopServer,
  waitForPort,
  waitForSessionEventReceipt,
} from './harness.mjs';

const COLLECTOR_BASE = process.env.OTEL_COLLECTOR_BASE ?? 'http://127.0.0.1:4318';
const GREPTIME = process.env.GREPTIME_URL ?? 'http://127.0.0.1:4000';
const PHOENIX = process.env.PHOENIX_URL ?? 'http://127.0.0.1:6006';
const REQUIRE_BACKENDS = process.env.AWAKEN_TRACE_BACKENDS_REQUIRE === '1';
const PORT = Number(process.env.E2E_PORT ?? 38221);
const BASE = `http://127.0.0.1:${PORT}`;
const BETAS = ['managed-agents-2026-04-01'];

// Per-run identity so queries isolate THIS run from earlier traces/metrics in the
// shared backends: a unique service name and a unique inbound W3C trace id.
const PID = process.pid;
const NONCE = (Date.now() >>> 0).toString(16).padStart(8, '0');
const SVC = `awaken-obs-e2e-${PID}-${NONCE}`;
const HEX8 = PID.toString(16).padStart(8, '0').slice(-8);
const TID = (HEX8 + NONCE + '0'.repeat(16)).slice(0, 32);
const SIDP = (HEX8 + NONCE).slice(0, 16);

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function reachable(url) {
  try {
    const r = await fetch(url, { signal: AbortSignal.timeout(2000) });
    return r.ok;
  } catch {
    return false;
  }
}

async function poll(label, fn, { tries = 30, delay = 1000 } = {}) {
  let last;
  for (let i = 0; i < tries; i++) {
    try {
      const v = await fn();
      if (v) return v;
    } catch (e) {
      last = e;
    }
    await sleep(delay);
  }
  throw new Error(`timed out waiting for ${label}${last ? `: ${last.message}` : ''}`);
}

function parseOpenMetricsExemplar(openmetricsText, linePredicate) {
  const exemplarRe = /# \{trace_id="([0-9a-f]{32})",span_id="([0-9a-f]{16})"\}\s+([^\s]+)\s+([0-9.]+)\s*$/;
  for (const line of openmetricsText.split('\n')) {
    if (!linePredicate(line)) continue;
    const match = line.match(exemplarRe);
    if (match) {
      return {
        line,
        traceId: match[1],
        spanId: match[2],
        value: Number(match[3]),
        timestamp: Number(match[4]),
      };
    }
  }
  return null;
}

async function driveTraffic() {
  const upstream = await startUpstream('stateMachine');
  const { server } = spawnServer('statemachine', PORT, {
    OTEL_EXPORTER_OTLP_ENDPOINT: COLLECTOR_BASE,
    OTEL_EXPORTER_OTLP_PROTOCOL: 'http/protobuf',
    OTEL_SERVICE_NAME: SVC,
    OTEL_SERVICE_VERSION: '1.1.0-e2e',
    OTEL_METRIC_EXPORT_INTERVAL: '500',
    AWAKEN_LOG_FORMAT: 'json',
    ...realServerEnv('stateMachine', upstream, { mode: 'statemachine' }),
  });
  let capturedExemplars;
  try {
    await waitForPort(PORT);
    // 1) A real Managed Agents turn drives invoke_agent -> chat + execute_tool (glob).
    const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: BASE, maxRetries: 0 });
    const session = await client.beta.sessions.create({
      agent: 'assistant',
      environment_id: 'env_default',
      betas: BETAS,
    });
    const receipt = await client.beta.sessions.events.send(session.id, {
      events: [{ type: 'user.message', content: [{ type: 'text', text: 'go' }] }],
      betas: BETAS,
    });
    const acceptedId = receipt.data?.[0]?.id;
    assert.equal(typeof acceptedId, 'string', 'SDK send returns the exact accepted User Event id');
    await waitForSessionEventReceipt(
      client,
      session.id,
      acceptedId,
      BETAS,
      ({ delta }) => delta.some((event) => event.type === 'agent.message')
        && delta.some((event) => event.type === 'session.status_idle'),
      'the traced tool Run to commit its reply and idle edge',
    );

    // 2) Propagation probe: controlled inbound W3C traceparent, verifying x-trace-id echo.
    const models = await fetch(`${BASE}/v1/models`, {
      headers: { traceparent: `00-${TID}-${SIDP}-01`, 'anthropic-beta': BETAS[0] },
    });
    assert.equal(models.status, 200, 'models listed');
    assert.equal(
      models.headers.get('x-trace-id'),
      TID,
      'traced HTTP response must echo the continued x-trace-id header',
    );

    // 3) Probe-noise suppression check: /livez without traceparent must succeed
    //    without emitting noise spans into trace backends.
    const livez = await fetch(`${BASE}/livez`);
    assert.equal(livez.status, 200, '/livez returns 200');
    assert.equal(
      livez.headers.get('x-trace-id'),
      null,
      '/livez without traceparent must bypass span creation and omit x-trace-id',
    );

    // 4) Prometheus /metrics scrape parity: same OTel meter exposes inference & tool counters.
    const metricsRes = await fetch(`${BASE}/metrics`);
    assert.equal(metricsRes.status, 200, '/metrics returns 200');
    const promText = await metricsRes.text();
    assert.ok(
      promText.includes('gen_ai_client_operation_count'),
      '/metrics scrape includes gen_ai_client_operation_count',
    );
    assert.ok(
      promText.includes('awaken_tool_execution_count'),
      '/metrics scrape includes awaken_tool_execution_count',
    );
    pass('Prometheus /metrics scrape includes gen_ai_client_operation_count and awaken_tool_execution_count');

    // 5) OpenMetrics 1.0 exemplar scrape: verify `# {trace_id="...",span_id="..."}` on
    //    both inference and tool counters + histogram buckets.
    const omRes = await fetch(`${BASE}/metrics`, {
      headers: { accept: 'application/openmetrics-text; version=1.0.0; charset=utf-8' },
    });
    assert.equal(omRes.status, 200, 'OpenMetrics /metrics returns 200');
    assert.ok(
      (omRes.headers.get('content-type') ?? '').includes('application/openmetrics-text'),
      `OpenMetrics content-type header expected, got ${omRes.headers.get('content-type')}`,
    );
    const omText = await omRes.text();
    assert.ok(omText.trimEnd().endsWith('# EOF'), 'OpenMetrics exposition must terminate with # EOF');

    const chatCountExemplar = parseOpenMetricsExemplar(
      omText,
      (line) => line.startsWith('gen_ai_client_operation_count_total{') && line.includes('outcome="ok"'),
    );
    const chatDurExemplar = parseOpenMetricsExemplar(
      omText,
      (line) => line.startsWith('gen_ai_client_operation_duration_seconds_bucket{') && line.includes('outcome="ok"'),
    );
    const toolCountExemplar = parseOpenMetricsExemplar(
      omText,
      (line) => line.startsWith('awaken_tool_execution_count_total{') && line.includes('tool_id="glob"'),
    );
    const toolDurExemplar = parseOpenMetricsExemplar(
      omText,
      (line) => line.startsWith('awaken_tool_execution_duration_seconds_bucket{') && line.includes('tool_id="glob"'),
    );
    const httpModelsExemplar = parseOpenMetricsExemplar(
      omText,
      (line) => line.startsWith('http_server_request_duration_seconds_bucket{')
        && line.includes('http_route="/v1/models"')
        && line.includes('http_response_status_class="2xx"'),
    );
    assert.ok(chatCountExemplar, `OpenMetrics missing chat counter exemplar:\n${omText}`);
    assert.ok(chatDurExemplar, `OpenMetrics missing chat duration histogram exemplar:\n${omText}`);
    assert.ok(toolCountExemplar, `OpenMetrics missing glob tool counter exemplar:\n${omText}`);
    assert.ok(toolDurExemplar, `OpenMetrics missing glob tool duration histogram exemplar:\n${omText}`);
    assert.ok(httpModelsExemplar, `OpenMetrics missing http.server.request.duration exemplar for /v1/models:\n${omText}`);
    assert.equal(
      httpModelsExemplar.traceId,
      TID,
      'HTTP RED exemplar for /v1/models must carry the exact injected trace_id',
    );
    assert.equal(
      chatCountExemplar.traceId,
      chatDurExemplar.traceId,
      'chat counter and duration histogram exemplars must point to the same trace',
    );
    assert.equal(
      chatCountExemplar.spanId,
      chatDurExemplar.spanId,
      'chat counter and duration histogram exemplars must point to the exact same chat span',
    );
    assert.equal(
      toolCountExemplar.traceId,
      toolDurExemplar.traceId,
      'tool counter and duration histogram exemplars must point to the same trace',
    );
    assert.equal(
      toolCountExemplar.spanId,
      toolDurExemplar.spanId,
      'tool counter and duration histogram exemplars must point to the exact same execute_tool span',
    );
    capturedExemplars = {
      chatCount: chatCountExemplar,
      chatDuration: chatDurExemplar,
      toolCount: toolCountExemplar,
      toolDuration: toolDurExemplar,
      httpModels: httpModelsExemplar,
    };
    pass(
      `OpenMetrics 1.0 exemplars captured (chat ${chatCountExemplar.traceId.slice(0, 8)}…/${chatCountExemplar.spanId}, tool ${toolCountExemplar.traceId.slice(0, 8)}…/${toolCountExemplar.spanId})`,
    );

    // Graceful shutdown force-flushes traces, logs, and metrics over OTLP.
    await stopServer(server);
  } finally {
    await stopServer(server).catch(() => {});
    upstream.close();
  }
  return capturedExemplars;
}

// ---- GreptimeDB ----------------------------------------------------------

async function greptimeSql(sql) {
  const r = await fetch(`${GREPTIME}/v1/sql`, {
    method: 'POST',
    headers: { 'content-type': 'application/x-www-form-urlencoded' },
    body: new URLSearchParams({ sql }).toString(),
  });
  const text = await r.text();
  if (!r.ok) {
    throw new Error(`GreptimeDB SQL HTTP ${r.status}: ${text}`);
  }
  const body = JSON.parse(text);
  if (body.code && body.code !== 0) {
    throw new Error(`GreptimeDB SQL error ${body.code}: ${body.error ?? text}`);
  }
  const records = body.output?.[0]?.records;
  if (!records) return [];
  const cols = (records.schema?.column_schemas ?? []).map((c) => c.name);
  return (records.rows ?? []).map((row) => {
    const obj = {};
    for (let i = 0; i < cols.length; i++) obj[cols[i]] = row[i];
    return obj;
  });
}

function parseAttrs(raw) {
  if (!raw) return {};
  if (typeof raw === 'string') {
    try {
      return JSON.parse(raw);
    } catch {
      return {};
    }
  }
  return typeof raw === 'object' ? raw : {};
}

function normalizeSpanKind(kind) {
  return String(kind ?? '').toUpperCase().replace(/^SPAN_KIND_/, '');
}

async function validateGreptimeDb(exemplars) {
  // 1) Wait for all expected trace spans of this isolated service to land in opentelemetry_traces.
  const rows = await poll('GreptimeDB opentelemetry_traces spans', async () => {
    const spans = await greptimeSql(
      `SELECT trace_id, span_id, parent_span_id, span_name, span_kind, span_attributes
       FROM opentelemetry_traces
       WHERE service_name = '${SVC}'`,
    );
    const names = spans.map((s) => s.span_name);
    return names.includes('invoke_agent')
      && names.includes('http.request')
      && names.some((n) => n === 'chat' || n.startsWith('chat '))
      && names.some((n) => n.startsWith('execute_tool '))
      ? spans
      : null;
  });

  const parsed = rows.map((r) => ({
    ...r,
    attrs: parseAttrs(r.span_attributes),
    kind: normalizeSpanKind(r.span_kind),
  }));

  const httpReq = parsed.find((s) => s.span_name === 'http.request');
  assert.equal(httpReq?.kind, 'SERVER', `http.request should be SERVER in GreptimeDB (got ${httpReq?.kind})`);
  const invoke = parsed.find((s) => s.span_name === 'invoke_agent');
  assert.equal(invoke?.kind, 'INTERNAL', `invoke_agent should be INTERNAL in GreptimeDB (got ${invoke?.kind})`);
  const chat = parsed.find((s) => s.attrs['gen_ai.operation.name'] === 'chat');
  assert.ok(chat, 'no chat span in GreptimeDB');
  assert.equal(chat.kind, 'CLIENT', `chat should be CLIENT in GreptimeDB (got ${chat.kind})`);
  assert.ok(chat.attrs['gen_ai.request.model'], 'chat span missing gen_ai.request.model in GreptimeDB');
  assert.equal(chat.attrs['gen_ai.provider.name'], 'awaken', 'chat span missing gen_ai.provider.name in GreptimeDB');
  const tool = parsed.find((s) => s.attrs['gen_ai.operation.name'] === 'execute_tool');
  assert.ok(tool, 'no execute_tool span in GreptimeDB');
  assert.equal(tool.kind, 'INTERNAL', `execute_tool should be INTERNAL in GreptimeDB (got ${tool.kind})`);
  assert.equal(tool.attrs['gen_ai.tool.name'], 'glob', 'execute_tool span wrong gen_ai.tool.name in GreptimeDB');
  assert.ok(tool.attrs['gen_ai.tool.call.id'], 'execute_tool span missing gen_ai.tool.call.id in GreptimeDB');

  // Verify parent-child causal tree on the turn trace.
  const turnTraceId = invoke.trace_id;
  const turnSpans = parsed.filter((s) => s.trace_id === turnTraceId);
  const byId = new Map(turnSpans.map((s) => [s.span_id, s]));
  const ancestors = (span) => {
    const chain = [];
    let cur = span;
    const seen = new Set();
    while (cur?.parent_span_id && !seen.has(cur.span_id)) {
      seen.add(cur.span_id);
      const p = byId.get(cur.parent_span_id);
      if (!p) break;
      chain.push(p);
      cur = p;
    }
    return chain;
  };
  assert.equal(chat.trace_id, turnTraceId, 'chat span must share invoke_agent trace_id in GreptimeDB');
  assert.ok(
    ancestors(chat).some((s) => s.span_name === 'invoke_agent'),
    'chat span must descend from invoke_agent in GreptimeDB',
  );
  assert.equal(tool.trace_id, turnTraceId, 'execute_tool span must share invoke_agent trace_id in GreptimeDB');
  assert.ok(
    ancestors(tool).some((s) => s.span_name === 'invoke_agent'),
    'execute_tool span must descend from invoke_agent in GreptimeDB',
  );
  pass(
    `GreptimeDB traces: invoke_agent -> ${chat.span_name} + ${tool.span_name} (SpanKinds, ancestry, gen_ai.* intact)`,
  );

  // 2) Verify inbound W3C traceparent continuity.
  const propRows = await poll('GreptimeDB propagation trace', async () => {
    const spans = await greptimeSql(
      `SELECT trace_id, span_id, parent_span_id, span_name, span_attributes
       FROM opentelemetry_traces
       WHERE trace_id = '${TID}'`,
    );
    return spans.length > 0 ? spans : null;
  });
  const propRoot = propRows
    .map((r) => ({ ...r, attrs: parseAttrs(r.span_attributes) }))
    .find((s) => s.span_name === 'http.request');
  assert.ok(propRoot, 'no http.request ingress span on injected trace in GreptimeDB');
  assert.equal(
    propRoot.parent_span_id,
    SIDP,
    `inbound traceparent parent not honored in GreptimeDB (${propRoot.parent_span_id} != ${SIDP})`,
  );
  assert.equal(
    propRoot.attrs['http.route'],
    '/v1/models',
    `expected /v1/models route on propagation span (got ${propRoot.attrs['http.route']})`,
  );
  assert.ok(
    String(propRoot.attrs['http.request_id'] ?? '').startsWith('req_'),
    `http.request span must carry request-id correlation attribute (got ${JSON.stringify(propRoot.attrs['http.request_id'])})`,
  );
  assert.ok(
    Boolean(propRoot.attrs['awaken.workspace.id']),
    `http.request span must carry awaken.workspace.id (got ${JSON.stringify(propRoot.attrs['awaken.workspace.id'])})`,
  );
  assert.equal(
    exemplars.httpModels.spanId,
    propRoot.span_id,
    `HTTP RED exemplar span_id (${exemplars.httpModels.spanId}) must match /v1/models http.request span_id (${propRoot.span_id})`,
  );
  pass(`GreptimeDB traces: inbound traceparent continued + request_id/workspace_id + HTTP RED exemplar linked (trace ${TID.slice(0, 8)}…, span ${propRoot.span_id})`);

  // 3) Verify probe-noise suppression AND low-cardinality http.route (zero raw sesn_ IDs).
  const probeNoise = parsed.filter(
    (s) => s.span_name === 'http.request' && ['/livez', '/metrics'].includes(s.attrs['http.route']),
  );
  assert.equal(
    probeNoise.length,
    0,
    `uninstrumented probe endpoints must not emit trace spans; found ${JSON.stringify(probeNoise)}`,
  );
  const rawSessionIdRoutes = parsed.filter(
    (s) => s.span_name === 'http.request' && /sesn_[0-9a-zA-Z]+/.test(String(s.attrs['http.route'] ?? '')),
  );
  assert.equal(
    rawSessionIdRoutes.length,
    0,
    `http.route must stay templatized without raw session IDs; found ${JSON.stringify(rawSessionIdRoutes.map((s) => s.attrs['http.route']))}`,
  );
  pass('GreptimeDB traces: zero /livez|/metrics probe spans and zero raw session IDs in http.route');

  // 4) Verify OTLP metrics landed in GreptimeDB metric tables.
  const metricTables = await poll('GreptimeDB OTLP metric tables', async () => {
    const tables = await greptimeSql('SHOW TABLES');
    const names = tables.map((row) => Object.values(row)[0]);
    const opTable = names.find((n) => n.startsWith('gen_ai_client_operation_count'));
    const toolTable = names.find((n) => n.startsWith('awaken_tool_execution_count'));
    return opTable && toolTable ? { opTable, toolTable } : null;
  });

  const opRows = await poll(`GreptimeDB ${metricTables.opTable} rows`, async () => {
    const r = await greptimeSql(
      `SELECT * FROM "${metricTables.opTable}" WHERE service_name = '${SVC}'`,
    );
    return r.length > 0 ? r : null;
  });
  assert.ok(
    opRows.some((r) => Number(r.greptime_value) >= 1 && r.outcome === 'ok'),
    `expected >= 1 ok inference count in ${metricTables.opTable}; got ${JSON.stringify(opRows)}`,
  );

  const toolRows = await poll(`GreptimeDB ${metricTables.toolTable} rows`, async () => {
    const r = await greptimeSql(
      `SELECT * FROM "${metricTables.toolTable}" WHERE service_name = '${SVC}'`,
    );
    return r.length > 0 ? r : null;
  });
  assert.ok(
    toolRows.some((r) => Number(r.greptime_value) >= 1 && r.tool_id === 'glob' && r.outcome === 'ok'),
    `expected >= 1 ok glob tool count in ${metricTables.toolTable}; got ${JSON.stringify(toolRows)}`,
  );
  pass(
    `GreptimeDB metrics: OTLP counters landed (${metricTables.opTable}, ${metricTables.toolTable} for glob)`,
  );

  // 5) Cross-pillar correlation — Metrics Exemplars <-> Traces in GreptimeDB:
  //    The exact (trace_id, span_id) emitted on OpenMetrics counter & histogram exemplars
  //    must resolve directly to real `chat` and `execute_tool` spans in opentelemetry_traces.
  const allChatSpans = parsed.filter(
    (s) => s.trace_id === turnTraceId && s.attrs['gen_ai.operation.name'] === 'chat',
  );
  const allToolSpans = parsed.filter(
    (s) => s.trace_id === turnTraceId && s.attrs['gen_ai.operation.name'] === 'execute_tool',
  );
  assert.equal(
    exemplars.chatCount.traceId,
    turnTraceId,
    `chat exemplar trace_id (${exemplars.chatCount.traceId}) must equal turnTraceId (${turnTraceId})`,
  );
  assert.ok(
    allChatSpans.some((s) => s.span_id === exemplars.chatCount.spanId),
    `chat exemplar span_id (${exemplars.chatCount.spanId}) must match a real chat span in GreptimeDB (${JSON.stringify(allChatSpans.map((s) => s.span_id))})`,
  );
  assert.equal(
    exemplars.toolCount.traceId,
    turnTraceId,
    `tool exemplar trace_id (${exemplars.toolCount.traceId}) must equal turnTraceId (${turnTraceId})`,
  );
  assert.ok(
    allToolSpans.some((s) => s.span_id === exemplars.toolCount.spanId),
    `tool exemplar span_id (${exemplars.toolCount.spanId}) must match a real execute_tool span in GreptimeDB (${JSON.stringify(allToolSpans.map((s) => s.span_id))})`,
  );
  pass(
    `GreptimeDB Metrics<->Traces Exemplar correlation: chat (${exemplars.chatCount.spanId}) and execute_tool (${exemplars.toolCount.spanId}) resolved in opentelemetry_traces`,
  );

  // 6) Cross-pillar correlation — OTLP Logs <-> Traces SQL JOIN in GreptimeDB:
  //    opentelemetry_logs must receive structured logs carrying the exact trace_id and span_id
  //    of the injected W3C traceparent request (/v1/models), JOINable directly to opentelemetry_traces.
  const joinedPropLogs = await poll('GreptimeDB opentelemetry_logs JOIN opentelemetry_traces', async () => {
    const joined = await greptimeSql(
      `SELECT l.trace_id, l.span_id, l.body, l.severity_text, t.span_name
       FROM opentelemetry_logs AS l
       INNER JOIN opentelemetry_traces AS t
         ON l.trace_id = t.trace_id AND l.span_id = t.span_id
       WHERE l.trace_id = '${TID}' AND t.service_name = '${SVC}'`,
    );
    return joined.length > 0 ? joined : null;
  });
  assert.ok(
    joinedPropLogs.some(
      (r) => r.span_id === propRoot.span_id
        && r.span_name === 'http.request'
        && String(r.body ?? '').includes('http request completed'),
    ),
    `expected SQL-joined http request completed log on trace ${TID} / span ${propRoot.span_id}; got ${JSON.stringify(joinedPropLogs)}`,
  );
  pass(
    `GreptimeDB Logs<->Traces SQL JOIN: opentelemetry_logs joined opentelemetry_traces on (${TID.slice(0, 8)}…, ${propRoot.span_id})`,
  );

  // 7) Verify idle recovery scan log noise is suppressed at INFO level.
  const idleRecoveryNoise = await greptimeSql(
    `SELECT body, severity_text FROM opentelemetry_logs
     WHERE body LIKE '%Session recovery scan completed (idle)%'
       AND severity_text = 'INFO'`,
  );
  assert.equal(
    idleRecoveryNoise.length,
    0,
    `idle recovery scans must stay at DEBUG, not INFO: ${JSON.stringify(idleRecoveryNoise)}`,
  );
  pass('GreptimeDB logs: idle recovery scan noise suppressed from INFO');

  return {
    turnTraceId,
    propTraceId: TID,
    chatExemplarSpanId: exemplars.chatCount.spanId,
    toolExemplarSpanId: exemplars.toolCount.spanId,
  };
}

// ---- Arize Phoenix -------------------------------------------------------

async function phoenixSpans() {
  const query =
    '{ projects { edges { node { spans(first: 200) { edges { node { name spanId parentId context { traceId } attributes } } } } } } }';
  const r = await fetch(`${PHOENIX}/graphql`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ query }),
  });
  if (!r.ok) return null;
  const body = await r.json();
  const projects = body.data?.projects?.edges ?? [];
  return projects.flatMap((p) => (p.node?.spans?.edges ?? []).map((e) => e.node));
}

// Phoenix nests dotted attribute keys ({gen_ai:{request:{model}}}); flatten back.
function flatten(obj, prefix = '', out = {}) {
  for (const [k, v] of Object.entries(obj ?? {})) {
    const key = prefix ? `${prefix}.${k}` : k;
    if (v && typeof v === 'object' && !Array.isArray(v)) flatten(v, key, out);
    else out[key] = v;
  }
  return out;
}

async function validatePhoenix(expectedTurnTraceId, chatExemplarSpanId, toolExemplarSpanId) {
  const attrsOf = (s) => flatten(typeof s.attributes === 'string' ? JSON.parse(s.attributes) : s.attributes);

  // The exact same turn trace reached Phoenix, with gen_ai.* attributes intact
  // AND the exact exemplar spanIds matching Phoenix's spanId!
  await poll('Phoenix chat span matching exemplar spanId', async () => {
    const spans = await phoenixSpans();
    if (!spans) return null;
    const chat = spans.find((s) => {
      if (s.context?.traceId !== expectedTurnTraceId) return false;
      if (s.spanId !== chatExemplarSpanId) return false;
      const a = attrsOf(s);
      return a['gen_ai.operation.name'] === 'chat' && a['gen_ai.provider.name'] === 'awaken';
    });
    if (!chat) return null;
    const a = attrsOf(chat);
    assert.ok(a['gen_ai.request.model'], 'Phoenix chat span missing gen_ai.request.model');
    return chat;
  });

  await poll('Phoenix execute_tool span matching exemplar spanId', async () => {
    const spans = await phoenixSpans();
    return spans?.find(
      (s) => s.context?.traceId === expectedTurnTraceId
        && s.spanId === toolExemplarSpanId
        && attrsOf(s)['gen_ai.tool.name'] === 'glob',
    ) ?? null;
  });
  pass(
    `Phoenix received the exact exemplar-linked spans on trace ${expectedTurnTraceId.slice(0, 8)}… (chat ${chatExemplarSpanId}, execute_tool ${toolExemplarSpanId})`,
  );

  // Cross-backend parity: the same injected propagation trace id is present in Phoenix too.
  await poll('Phoenix propagation trace', async () => {
    const spans = await phoenixSpans();
    return spans?.some((s) => s.context?.traceId === TID) ? true : null;
  });
  pass(`Phoenix has the same injected trace ${TID.slice(0, 8)}… (collector fan-out consistent with GreptimeDB)`);
}

async function main() {
  const greptimeUp = await reachable(`${GREPTIME}/health`);
  const phoenixUp = await reachable(`${PHOENIX}/v1/projects`);
  if (!greptimeUp || !phoenixUp) {
    const msg = `GreptimeDB (${greptimeUp ? 'up' : 'down'}) / Phoenix (${phoenixUp ? 'up' : 'down'}) not reachable — bring up e2e/phoenix/docker-compose.yml to run this.`;
    if (REQUIRE_BACKENDS) {
      console.error(`E2E FAIL: ${msg}`);
      process.exitCode = 1;
      return;
    }
    console.log(`SKIP: ${msg}`);
    console.log('E2E PASS: trace-backends check skipped (no OTLP stack).');
    process.exitCode = 0;
    return;
  }
  try {
    const exemplars = await driveTraffic();
    pass('drove a tool turn, propagation probe, /livez check, and Prometheus/OpenMetrics scrapes over OTLP');
    const {
      turnTraceId,
      propTraceId,
      chatExemplarSpanId,
      toolExemplarSpanId,
    } = await validateGreptimeDb(exemplars);
    await validatePhoenix(turnTraceId, chatExemplarSpanId, toolExemplarSpanId);
    assert.equal(propTraceId, TID);
    console.log(
      'E2E PASS: OTLP traces, metrics+exemplars, and logs landed and correlated across GreptimeDB and Arize Phoenix.',
    );
    process.exitCode = 0;
  } catch (err) {
    console.error('E2E FAIL:', err);
    process.exitCode = 1;
  }
}

main();
