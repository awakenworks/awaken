# Observability stack (GreptimeDB + Arize Phoenix + OTel Collector)

Two ways to inspect and validate Awaken's OpenTelemetry traces and metrics:

## 1. Collector-free (automated, no Docker) — what CI asserts by default

`awaken-observability` writes every finished span to a file when `AWAKEN_TRACE_FILE`
is set. `trace_capture_e2e.mjs` and `durable_trace_propagation_e2e.mjs` drive real
scenarios through the instrumented server, read that file back, and assert the span
trees against the OTel GenAI conventions and W3C `traceparent` propagation:

```bash
cd e2e && node trace_capture_e2e.mjs && node durable_trace_propagation_e2e.mjs
```

No collector, no API key: the `echo` and `statemachine` scenarios drive full turns,
so the whole `ingress -> sessions.events.send -> invoke_agent -> chat / execute_tool`
chain and durable `wake.dispatch` relay are exercised deterministically.

## 2. Live OTLP (GreptimeDB + Arize Phoenix) — full Traces + Metrics end-to-end

Bring up the stack (one OTLP stream from Awaken fans out through the OTel Collector
to **both** Arize Phoenix and GreptimeDB):

```bash
docker compose -f e2e/phoenix/docker-compose.yml up -d --wait
```

Run the server pointed at the collector base endpoint so **both** `/v1/traces` and
`/v1/metrics` are exported:

```bash
OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318 \
OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf \
OTEL_SERVICE_NAME=awaken-server-local \
OTEL_METRIC_EXPORT_INTERVAL=5000 \
AWAKEN_MODEL_MODE=echo AWAKEN_HTTP_ADDR=127.0.0.1:38080 \
  cargo run -p awaken-scenario-host

# Open:
#   Arize Phoenix UI       http://localhost:6006          (GenAI-native: invoke_agent / chat / execute_tool)
#   GreptimeDB Dashboard   http://localhost:4000/dashboard (SQL over opentelemetry_traces + OTLP metrics tables)
```

### Automated end-to-end backend assertion

With the stack up, `trace_backends_e2e.mjs` drives real OTLP traffic (a tool-calling
agent turn, an inbound W3C `traceparent` propagation probe, a `/livez` probe-noise
check, and a `/metrics` Prometheus scrape check) and asserts:

- **GreptimeDB (`http://localhost:4000/v1/sql`)**:
  - `opentelemetry_traces` contains `http.request` (`SPAN_KIND_SERVER`), `invoke_agent`
    (`SPAN_KIND_INTERNAL`), `chat` (`SPAN_KIND_CLIENT`), and `execute_tool glob`
    (`SPAN_KIND_INTERNAL`) with intact parent-child ancestry and `gen_ai.*` attributes;
  - inbound W3C `traceparent` (`TID` / `SIDP`) continued under the exact parent span id;
  - uninstrumented `/livez` probe requests produced zero noise spans;
  - OTLP-pushed GenAI and tool metrics landed in GreptimeDB metric tables with non-zero counts.
- **Arize Phoenix (`http://localhost:6006/graphql`)**:
  - the same GenAI `chat` + `execute_tool glob` spans with `gen_ai.*` attributes;
  - the same injected `TID` trace (proving collector fan-out consistency).

It self-skips (green) when GreptimeDB/Phoenix are not reachable:

```bash
docker compose -f e2e/phoenix/docker-compose.yml up -d --wait
cd e2e && npm run test:trace
```

Tear down:

```bash
docker compose -f e2e/phoenix/docker-compose.yml down
```

### Recognized environment

| Variable | Effect |
| --- | --- |
| `AWAKEN_TRACE_FILE=<path>` | Collector-free JSON-lines span sink (takes priority over OTLP traces). |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | Base OTLP/HTTP endpoint (exports both `/v1/traces` and `/v1/metrics`). |
| `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` | Signal-specific OTLP/HTTP traces URL (verbatim; does not activate OTLP metrics). |
| `OTEL_EXPORTER_OTLP_PROTOCOL` / `OTEL_EXPORTER_OTLP_TRACES_PROTOCOL` | `http/protobuf` (the compiled exporter). |
| `OTEL_EXPORTER_OTLP_HEADERS` | Comma-separated `key=value` headers sent with OTLP exports. |
| `OTEL_METRIC_EXPORT_INTERVAL` | Periodic OTLP metric push interval in ms (default `60000`). |
| `OTEL_SERVICE_NAME` / `OTEL_SERVICE_VERSION` | Resource attributes on exported spans and metrics. |
| `AWAKEN_LOG_FORMAT=json` | Structured JSON log lines instead of text. |
| `RUST_LOG` | Log/span filter (default `info`). |
