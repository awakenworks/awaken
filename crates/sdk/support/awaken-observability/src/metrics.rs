// @formal surface exclude=observability_adapter
// @formal owner crates/sdk/support/awaken-observability/src/metrics.rs
// @formal reason: Projects already-observed structure-only facts into OpenTelemetry/Prometheus
// @formal reason: instruments; counters and exporter shutdown have no authority over product state.
//! OpenTelemetry-backed implementation of the runtime's [`MetricsRecorder`] port
//! (#2). The recorder feeds structure-only instruments on the global `Meter`; the
//! engine records at the same `chat`/tool chokepoints as the spans, so metrics and
//! traces share one instrumentation point. Export is an OTLP metric pipeline
//! installed by [`init_meters`], mirroring the tracer wiring in `otel.rs`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use awaken_runtime_contract::metrics::{InferenceMetric, MetricsRecorder};
use awaken_sync::LeafRwLock;
use opentelemetry::KeyValue;
use opentelemetry::global;
use opentelemetry::metrics::{Counter, Histogram, ObservableGauge, UpDownCounter};
use opentelemetry_sdk::metrics::SdkMeterProvider;

use crate::config::OtelConfig;
use crate::exemplars::{
    ExemplarOtlpMetricExporter, ExemplarStore, OPENMETRICS_CONTENT_TYPE, PROMETHEUS_CONTENT_TYPE,
};

static INIT_METERS_GUARD: awaken_sync::LeafLock<()> = awaken_sync::LeafLock::new(());
static METER_PROVIDER: OnceLock<SdkMeterProvider> = OnceLock::new();
/// The Prometheus registry the global meter provider collects into, so
/// [`render_prometheus`] can encode a scrape of the whole process's metrics.
static PROM_REGISTRY: OnceLock<prometheus::Registry> = OnceLock::new();
/// Bounded process-global exemplar reservoir linking metrics to active traces.
static EXEMPLAR_STORE: OnceLock<Arc<ExemplarStore>> = OnceLock::new();

fn exemplar_store() -> &'static Arc<ExemplarStore> {
    EXEMPLAR_STORE.get_or_init(|| Arc::new(ExemplarStore::new()))
}

struct HandLifecycleMetrics {
    count: Counter<u64>,
    duration: Histogram<f64>,
    live: UpDownCounter<i64>,
}

static HAND_LIFECYCLE_METRICS: OnceLock<HandLifecycleMetrics> = OnceLock::new();

struct WorkerAuthorityMetrics {
    heartbeat_count: Counter<u64>,
    heartbeat_duration: Histogram<f64>,
    scheduling_lag: Histogram<f64>,
    proof_remaining_ms: std::sync::Arc<AtomicU64>,
    _proof_remaining: ObservableGauge<u64>,
    authority_loss: Counter<u64>,
}

static WORKER_AUTHORITY_METRICS: OnceLock<WorkerAuthorityMetrics> = OnceLock::new();

/// Sub-second histogram boundaries (in seconds) for fast control-plane/runtime
/// latency observations (`heartbeat.duration`, `heartbeat.scheduling_lag`,
/// `dispatch.commit.duration`) so Prometheus P95/P99 stays accurate from 1ms
/// to 30s instead of collapsing into OTel's default 5s first bucket.
const SUBSECOND_DURATION_BUCKETS: [f64; 13] = [
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
];

/// Operation histogram boundaries (in seconds) for mixed fast/long runtime
/// operations (`hand.lifecycle.duration`, `tool.execution.duration`,
/// `dispatch.drive.duration`) spanning 5ms to 5min.
const LONG_OPERATION_DURATION_BUCKETS: [f64; 14] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 300.0,
];

struct WorkerAcpProbeMetrics {
    failures: Counter<u64>,
    _exhausted: ObservableGauge<f64>,
    _capabilities_published_gauge: ObservableGauge<u64>,
}

static WORKER_ACP_PROBE_METRICS: OnceLock<WorkerAcpProbeMetrics> = OnceLock::new();
static WORKER_ACP_EXHAUSTED_BY_CLI: OnceLock<LeafRwLock<BTreeMap<String, f64>>> = OnceLock::new();
static WORKER_ACP_CAPABILITIES_PUBLISHED: AtomicU64 = AtomicU64::new(0);

fn worker_acp_exhausted_map() -> &'static LeafRwLock<BTreeMap<String, f64>> {
    WORKER_ACP_EXHAUSTED_BY_CLI.get_or_init(|| LeafRwLock::new(BTreeMap::new()))
}

/// Bind ACP probe OTel instruments only after `init_meters` has installed the
/// process meter provider, so calls made before `init_meters` (or in unit tests
/// racing against initialization) never permanently lock `OnceLock` onto OTel's
/// no-op meter.
fn worker_acp_probe_metrics() -> Option<&'static WorkerAcpProbeMetrics> {
    METER_PROVIDER.get()?;
    Some(WORKER_ACP_PROBE_METRICS.get_or_init(|| {
        let meter = global::meter("awaken-observability");
        WorkerAcpProbeMetrics {
            failures: meter
                .u64_counter("awaken.worker.acp.probe.failures")
                .with_description("ACP capability probe failures by CLI target.")
                .build(),
            _exhausted: meter
                .f64_observable_gauge("awaken.worker.acp.probe.exhausted")
                .with_description(
                    "Whether an ACP capability probe target is in bounded exhaustion/cooldown (1.0) or active/healthy (0.0).",
                )
                .with_callback(|observer| {
                    let snapshot = worker_acp_exhausted_map().read().clone();
                    for (cli, value) in snapshot {
                        observer.observe(value, &[KeyValue::new("cli", cli)]);
                    }
                })
                .build(),
            _capabilities_published_gauge: meter
                .u64_observable_gauge("awaken.worker.acp.capabilities.published")
                .with_description(
                    "Number of verified ACP capabilities currently published by this Worker.",
                )
                .with_callback(|observer| {
                    observer.observe(
                        WORKER_ACP_CAPABILITIES_PUBLISHED.load(Ordering::Relaxed),
                        &[],
                    );
                })
                .build(),
        }
    }))
}

fn worker_authority_metrics() -> &'static WorkerAuthorityMetrics {
    WORKER_AUTHORITY_METRICS.get_or_init(|| {
        let meter = global::meter("awaken-observability");
        let proof_remaining_ms = std::sync::Arc::new(AtomicU64::new(0));
        let observed = proof_remaining_ms.clone();
        WorkerAuthorityMetrics {
            heartbeat_count: meter
                .u64_counter("awaken.worker.authority.heartbeat.count")
                .with_description("Worker registry heartbeat attempts by outcome.")
                .build(),
            heartbeat_duration: meter
                .f64_histogram("awaken.worker.authority.heartbeat.duration")
                .with_unit("s")
                .with_boundaries(SUBSECOND_DURATION_BUCKETS.to_vec())
                .with_description("Worker registry heartbeat request duration.")
                .build(),
            scheduling_lag: meter
                .f64_histogram("awaken.worker.authority.heartbeat.scheduling_lag")
                .with_unit("s")
                .with_boundaries(SUBSECOND_DURATION_BUCKETS.to_vec())
                .with_description("Delay beyond the scheduled Worker heartbeat attempt.")
                .build(),
            proof_remaining_ms: proof_remaining_ms.clone(),
            _proof_remaining: meter
                .u64_observable_gauge("awaken.worker.authority.proof_remaining")
                .with_unit("ms")
                .with_description("Conservative local Worker authority proof time remaining.")
                .with_callback(move |observer| {
                    observer.observe(observed.load(Ordering::Relaxed), &[]);
                })
                .build(),
            authority_loss: meter
                .u64_counter("awaken.worker.authority.loss.count")
                .with_description("Worker authority loss terminalizations by bounded cause.")
                .build(),
        }
    })
}

fn hand_lifecycle_metrics() -> &'static HandLifecycleMetrics {
    HAND_LIFECYCLE_METRICS.get_or_init(|| {
        let meter = global::meter("awaken-observability");
        HandLifecycleMetrics {
            count: meter
                .u64_counter("awaken.hand.lifecycle.count")
                .with_description("Worker-local Hand lifecycle operations by event and outcome.")
                .build(),
            duration: meter
                .f64_histogram("awaken.hand.lifecycle.duration")
                .with_unit("s")
                .with_boundaries(LONG_OPERATION_DURATION_BUCKETS.to_vec())
                .with_description("Worker-local Hand lifecycle operation duration.")
                .build(),
            live: meter
                .i64_up_down_counter("awaken.hand.live")
                .with_description("Hand processes currently known live in this Worker.")
                .build(),
        }
    })
}

/// Record one content-free Worker-local Hand lifecycle result.
pub fn record_hand_lifecycle(event: &'static str, outcome: &'static str, duration: Duration) {
    let labels = [
        KeyValue::new("event", event),
        KeyValue::new("outcome", outcome),
    ];
    let secs = duration.as_secs_f64();
    let metrics = hand_lifecycle_metrics();
    metrics.count.add(1, &labels);
    metrics.duration.record(secs, &labels);
    let exemplars = exemplar_store();
    exemplars.record_counter("awaken.hand.lifecycle.count", 1, &labels);
    exemplars.record_histogram(
        "awaken.hand.lifecycle.duration",
        secs,
        &LONG_OPERATION_DURATION_BUCKETS,
        &labels,
    );
}

/// Adjust the process-local count after a Hand launch or proven reap.
pub fn add_live_hand(delta: i64) {
    hand_lifecycle_metrics().live.add(delta, &[]);
}

/// Record one content-free Worker registry heartbeat observation. Labels are a
/// closed outcome class; Worker ids and Run ids are deliberately excluded.
pub fn record_worker_authority_heartbeat(
    outcome: &'static str,
    duration: Duration,
    scheduling_lag: Duration,
    proof_remaining: Duration,
) {
    let labels = [KeyValue::new("outcome", outcome)];
    let metrics = worker_authority_metrics();
    metrics.heartbeat_count.add(1, &labels);
    metrics
        .heartbeat_duration
        .record(duration.as_secs_f64(), &labels);
    metrics
        .scheduling_lag
        .record(scheduling_lag.as_secs_f64(), &labels);
    set_worker_authority_proof_remaining(proof_remaining);
}

/// Update the local authority proof gauge without manufacturing a heartbeat.
pub fn set_worker_authority_proof_remaining(proof_remaining: Duration) {
    worker_authority_metrics().proof_remaining_ms.store(
        proof_remaining.as_millis().min(u128::from(u64::MAX)) as u64,
        Ordering::Relaxed,
    );
}

/// Record a terminal authority cause without high-cardinality identity labels.
pub fn record_worker_authority_loss(cause: &'static str) {
    worker_authority_metrics()
        .authority_loss
        .add(1, &[KeyValue::new("cause", cause)]);
}

/// OpenTelemetry HTTP server semantic-convention histogram boundaries (in seconds).
const HTTP_SERVER_DURATION_BUCKETS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

struct HttpServerMetrics {
    request_duration: Histogram<f64>,
}

static HTTP_SERVER_METRICS: OnceLock<HttpServerMetrics> = OnceLock::new();

fn http_server_metrics() -> &'static HttpServerMetrics {
    HTTP_SERVER_METRICS.get_or_init(|| {
        let meter = global::meter("awaken-observability");
        HttpServerMetrics {
            request_duration: meter
                .f64_histogram("http.server.request.duration")
                .with_unit("s")
                .with_boundaries(HTTP_SERVER_DURATION_BUCKETS.to_vec())
                .with_description(
                    "HTTP server request duration by method, templatized route, and status class.",
                )
                .build(),
        }
    })
}

/// Record one low-cardinality HTTP server RED observation with a trace-linked exemplar.
pub(crate) fn record_http_request(method: &str, route: &str, status_code: u16, duration: Duration) {
    let status_class = match status_code {
        100..=199 => "1xx",
        200..=299 => "2xx",
        300..=399 => "3xx",
        400..=499 => "4xx",
        500..=599 => "5xx",
        _ => "other",
    };
    let labels = [
        KeyValue::new("http.request.method", method.to_owned()),
        KeyValue::new("http.route", route.to_owned()),
        KeyValue::new("http.response.status_class", status_class),
    ];
    let secs = duration.as_secs_f64();
    http_server_metrics().request_duration.record(secs, &labels);
    exemplar_store().record_histogram(
        "http.server.request.duration",
        secs,
        &HTTP_SERVER_DURATION_BUCKETS,
        &labels,
    );
}

/// Record one Worker ACP capability probe failure for a bounded catalog `cli`
/// identifier (e.g. `"claude"`, `"codex"`, `"agy"`).
pub fn record_worker_acp_probe_failure(cli: &str) {
    if let Some(metrics) = worker_acp_probe_metrics() {
        metrics
            .failures
            .add(1, &[KeyValue::new("cli", cli.to_owned())]);
    }
}

/// Update whether a Worker ACP capability probe target `cli` is currently in
/// bounded retry exhaustion / cooldown (`1.0`) or active/recovered (`0.0`).
pub fn set_worker_acp_probe_exhausted(cli: &str, exhausted: bool) {
    let value = if exhausted { 1.0 } else { 0.0 };
    worker_acp_exhausted_map()
        .write()
        .insert(cli.to_owned(), value);
    let _ = worker_acp_probe_metrics();
}

/// Update the number of verified ACP capabilities published in the Worker's
/// latest atomic observation batch.
pub fn set_worker_acp_capabilities_published(count: u64) {
    WORKER_ACP_CAPABILITIES_PUBLISHED.store(count, Ordering::Relaxed);
    let _ = worker_acp_probe_metrics();
}

/// OpenTelemetry GenAI semantic-convention histogram boundaries for
/// `gen_ai.client.operation.duration` (in seconds).
const GEN_AI_OPERATION_DURATION_BUCKETS: [f64; 14] = [
    0.01, 0.02, 0.04, 0.08, 0.16, 0.32, 0.64, 1.28, 2.56, 5.12, 10.24, 20.48, 40.96, 81.92,
];

/// OpenTelemetry GenAI semantic-convention histogram boundaries for
/// `gen_ai.client.token.usage` (in tokens).
const GEN_AI_TOKEN_USAGE_BUCKETS: [f64; 14] = [
    1.0, 4.0, 16.0, 64.0, 256.0, 1024.0, 4096.0, 16384.0, 65536.0, 262144.0, 1048576.0, 4194304.0,
    16777216.0, 67108864.0,
];

struct RecorderInstruments {
    op_count: Counter<u64>,
    op_duration: Histogram<f64>,
    token_usage: Histogram<u64>,
    input_tokens: Counter<u64>,
    output_tokens: Counter<u64>,
    circuit_transitions: Counter<u64>,
    tool_count: Counter<u64>,
    tool_duration: Histogram<f64>,
    dispatch_claimed: Counter<u64>,
    dispatch_settled: Counter<u64>,
    dispatch_drive: Histogram<f64>,
    dispatch_recovered: Counter<u64>,
    dispatch_commit: Counter<u64>,
    dispatch_commit_duration: Histogram<f64>,
    dispatch_fenced: Counter<u64>,
    dispatch_in_flight: UpDownCounter<i64>,
    dispatch_queue_depth_value: std::sync::Arc<AtomicU64>,
    _dispatch_queue_depth: ObservableGauge<u64>,
}

static RECORDER_INSTRUMENTS: OnceLock<RecorderInstruments> = OnceLock::new();

fn recorder_instruments() -> &'static RecorderInstruments {
    RECORDER_INSTRUMENTS.get_or_init(|| {
        let meter = global::meter("awaken-observability");
        let dispatch_queue_depth_value = std::sync::Arc::new(AtomicU64::new(0));
        let observed_queue_depth = dispatch_queue_depth_value.clone();
        let dispatch_queue_depth = meter
            .u64_observable_gauge("awaken.dispatch.queue.depth")
            .with_description("Dispatches currently claimable from the durable authority.")
            .with_callback(move |observer| {
                observer.observe(observed_queue_depth.load(Ordering::Relaxed), &[]);
            })
            .build();
        RecorderInstruments {
            op_count: meter
                .u64_counter("gen_ai.client.operation.count")
                .with_description("Completed model-inference calls, by model and outcome.")
                .build(),
            op_duration: meter
                .f64_histogram("gen_ai.client.operation.duration")
                .with_unit("s")
                .with_boundaries(GEN_AI_OPERATION_DURATION_BUCKETS.to_vec())
                .with_description("Wall-clock duration of a model-inference call.")
                .build(),
            token_usage: meter
                .u64_histogram("gen_ai.client.token.usage")
                .with_unit("{token}")
                .with_boundaries(GEN_AI_TOKEN_USAGE_BUCKETS.to_vec())
                .with_description(
                    "Number of input and output tokens used per model-inference call.",
                )
                .build(),
            input_tokens: meter
                .u64_counter("gen_ai.client.input.tokens")
                .with_description("Prompt tokens reported by the provider.")
                .build(),
            output_tokens: meter
                .u64_counter("gen_ai.client.output.tokens")
                .with_description("Completion tokens reported by the provider.")
                .build(),
            circuit_transitions: meter
                .u64_counter("awaken.model.circuit_breaker.transitions")
                .with_description("Per-model circuit-breaker state transitions.")
                .build(),
            tool_count: meter
                .u64_counter("awaken.tool.execution.count")
                .with_description("Completed tool executions, by tool id and outcome.")
                .build(),
            tool_duration: meter
                .f64_histogram("awaken.tool.execution.duration")
                .with_unit("s")
                .with_boundaries(LONG_OPERATION_DURATION_BUCKETS.to_vec())
                .with_description("Wall-clock duration of a tool execution.")
                .build(),
            dispatch_claimed: meter
                .u64_counter("awaken.dispatch.runs.claimed")
                .with_description("Durable dispatches claimed for execution by a worker.")
                .build(),
            dispatch_settled: meter
                .u64_counter("awaken.dispatch.runs.settled")
                .with_description("Durable dispatches settled by a worker, by outcome.")
                .build(),
            dispatch_drive: meter
                .f64_histogram("awaken.dispatch.drive.duration")
                .with_unit("s")
                .with_boundaries(LONG_OPERATION_DURATION_BUCKETS.to_vec())
                .with_description("Wall-clock time a worker spent driving one claimed dispatch.")
                .build(),
            dispatch_recovered: meter
                .u64_counter("awaken.dispatch.runs.recovered")
                .with_description("Expired dispatch leases reclaimed by replacement workers.")
                .build(),
            dispatch_commit: meter
                .u64_counter("awaken.dispatch.commits")
                .with_description("Dispatch settlement commits, by applied/fenced/error outcome.")
                .build(),
            dispatch_commit_duration: meter
                .f64_histogram("awaken.dispatch.commit.duration")
                .with_unit("s")
                .with_boundaries(SUBSECOND_DURATION_BUCKETS.to_vec())
                .with_description("Wall-clock duration of a dispatch settlement commit.")
                .build(),
            dispatch_fenced: meter
                .u64_counter("awaken.dispatch.commits.fenced")
                .with_description("Stale dispatch settlements rejected by claim epoch fencing.")
                .build(),
            dispatch_in_flight: meter
                .i64_up_down_counter("awaken.dispatch.runs.in_flight")
                .with_description("Claims currently being driven by this process.")
                .build(),
            dispatch_queue_depth_value,
            _dispatch_queue_depth: dispatch_queue_depth,
        }
    })
}

/// Records the runtime's structure-only metrics onto OpenTelemetry instruments
/// bound to the global `Meter`.
///
/// All instances share one process-wide instrument set so constructing a recorder
/// per session runtime never registers duplicate `awaken.dispatch.queue.depth`
/// observable-gauge callbacks or overwrites the live queue depth with zero.
pub struct OtelMetricsRecorder {
    _private: (),
}

impl OtelMetricsRecorder {
    /// Obtain a lightweight handle to the shared OpenTelemetry instruments on the
    /// global meter. Following the OTel GenAI semantic conventions for the inference
    /// metrics; tool metrics use an `awaken.tool.*` namespace.
    ///
    /// Instruments are initialized lazily on first recording so control-plane roles
    /// that never execute inference or tools do not eagerly register unused metric
    /// aggregators.
    #[must_use]
    pub fn new() -> Self {
        Self { _private: () }
    }
}

impl Default for OtelMetricsRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl MetricsRecorder for OtelMetricsRecorder {
    fn record_inference(&self, metric: InferenceMetric<'_>) {
        // Structure-only labels: operation, model id, and outcome/error class.
        // Never content or PII.
        let mut labels = vec![
            KeyValue::new("gen_ai.operation.name", "chat"),
            KeyValue::new("gen_ai.request.model", metric.model.to_owned()),
            KeyValue::new("outcome", metric.outcome.to_owned()),
        ];
        if metric.outcome != "ok" {
            labels.push(KeyValue::new("error.type", metric.outcome.to_owned()));
        }
        let instruments = recorder_instruments();
        let exemplars = exemplar_store();
        let duration_secs = metric.duration.as_secs_f64();
        instruments.op_count.add(1, &labels);
        exemplars.record_counter("gen_ai.client.operation.count", 1, &labels);
        instruments.op_duration.record(duration_secs, &labels);
        exemplars.record_histogram(
            "gen_ai.client.operation.duration",
            duration_secs,
            &GEN_AI_OPERATION_DURATION_BUCKETS,
            &labels,
        );
        if let Some(t) = metric.input_tokens {
            instruments.input_tokens.add(t, &labels);
            exemplars.record_counter("gen_ai.client.input.tokens", t, &labels);
            let token_labels = [
                KeyValue::new("gen_ai.operation.name", "chat"),
                KeyValue::new("gen_ai.request.model", metric.model.to_owned()),
                KeyValue::new("gen_ai.token.type", "input"),
            ];
            instruments.token_usage.record(t, &token_labels);
            exemplars.record_histogram(
                "gen_ai.client.token.usage",
                t as f64,
                &GEN_AI_TOKEN_USAGE_BUCKETS,
                &token_labels,
            );
        }
        if let Some(t) = metric.output_tokens {
            instruments.output_tokens.add(t, &labels);
            exemplars.record_counter("gen_ai.client.output.tokens", t, &labels);
            let token_labels = [
                KeyValue::new("gen_ai.operation.name", "chat"),
                KeyValue::new("gen_ai.request.model", metric.model.to_owned()),
                KeyValue::new("gen_ai.token.type", "output"),
            ];
            instruments.token_usage.record(t, &token_labels);
            exemplars.record_histogram(
                "gen_ai.client.token.usage",
                t as f64,
                &GEN_AI_TOKEN_USAGE_BUCKETS,
                &token_labels,
            );
        }
    }

    fn record_tool(&self, tool: &str, outcome: &str, duration: Duration) {
        let labels = [
            KeyValue::new("tool.id", tool.to_owned()),
            KeyValue::new("outcome", outcome.to_owned()),
        ];
        let secs = duration.as_secs_f64();
        let instruments = recorder_instruments();
        let exemplars = exemplar_store();
        instruments.tool_count.add(1, &labels);
        exemplars.record_counter("awaken.tool.execution.count", 1, &labels);
        instruments.tool_duration.record(secs, &labels);
        exemplars.record_histogram(
            "awaken.tool.execution.duration",
            secs,
            &LONG_OPERATION_DURATION_BUCKETS,
            &labels,
        );
    }

    fn record_dispatch_claimed(&self) {
        recorder_instruments().dispatch_claimed.add(1, &[]);
    }

    fn record_dispatch_settled(&self, outcome: &str) {
        // Structure-only label: the settle outcome class (`done`/`awaiting`).
        let labels = [KeyValue::new("outcome", outcome.to_owned())];
        recorder_instruments().dispatch_settled.add(1, &labels);
    }

    fn record_dispatch_drive(&self, duration: Duration) {
        let secs = duration.as_secs_f64();
        recorder_instruments().dispatch_drive.record(secs, &[]);
        exemplar_store().record_histogram(
            "awaken.dispatch.drive.duration",
            secs,
            &LONG_OPERATION_DURATION_BUCKETS,
            &[],
        );
    }

    fn record_dispatch_queue_depth(&self, depth: u64) {
        recorder_instruments()
            .dispatch_queue_depth_value
            .store(depth, Ordering::Relaxed);
    }

    fn record_dispatch_recovered(&self) {
        recorder_instruments().dispatch_recovered.add(1, &[]);
    }

    fn record_dispatch_commit(&self, outcome: &str, duration: Duration) {
        let labels = [KeyValue::new("outcome", outcome.to_owned())];
        let secs = duration.as_secs_f64();
        let instruments = recorder_instruments();
        let exemplars = exemplar_store();
        instruments.dispatch_commit.add(1, &labels);
        exemplars.record_counter("awaken.dispatch.commits", 1, &labels);
        instruments.dispatch_commit_duration.record(secs, &labels);
        exemplars.record_histogram(
            "awaken.dispatch.commit.duration",
            secs,
            &SUBSECOND_DURATION_BUCKETS,
            &labels,
        );
    }

    fn record_dispatch_fenced(&self) {
        recorder_instruments().dispatch_fenced.add(1, &[]);
    }

    fn record_dispatch_in_flight(&self, delta: i64) {
        recorder_instruments().dispatch_in_flight.add(delta, &[]);
    }

    fn record_circuit_transition(&self, model: &str, to_state: &str) {
        recorder_instruments().circuit_transitions.add(
            1,
            &[
                KeyValue::new("gen_ai.request.model", model.to_owned()),
                KeyValue::new("state", to_state.to_owned()),
            ],
        );
    }
}

fn build_otlp_metric_exporter(
    config: &OtelConfig,
) -> Result<Option<ExemplarOtlpMetricExporter>, Box<dyn std::error::Error + Send + Sync>> {
    ExemplarOtlpMetricExporter::from_config(config, exemplar_store().clone())
}

/// Default upper bound on distinct label-set series retained per metric
/// instrument. Protects `/metrics` against accidental high-cardinality label
/// leaks and avoids OpenTelemetry SDK's 2,000-slot (~160 KiB/instrument)
/// default `ValueMap` pre-allocation.
pub(crate) const DEFAULT_METRIC_CARDINALITY_LIMIT: usize = 64;

/// Higher cardinality limit for `http.server.request.duration` so services with
/// 50–100 `(method, route, status_class)` combinations do not hit the default
/// 64-series overflow cap.
pub(crate) const HTTP_METRIC_CARDINALITY_LIMIT: usize = 256;

/// Install the process-global meter provider with BOTH a Prometheus *scrape* reader
/// (always) and an OTLP *push* reader (when an endpoint is configured). One provider,
/// one meter: every instrument — the business `gen_ai.*`/`awaken.*` metrics AND a
/// role's admin gauges — is both scrapeable at `/metrics` (via [`render_prometheus`])
/// and pushed over OTLP when a collector is set. Idempotent; call once at startup.
///
/// Unlike the old OTLP-only path, this ALWAYS installs a provider, so a
/// Prometheus-only deployment (no OTLP collector) still has working metrics.
pub fn init_meters(
    config: &OtelConfig,
) -> Result<SdkMeterProvider, Box<dyn std::error::Error + Send + Sync>> {
    use opentelemetry_sdk::Resource;
    use opentelemetry_sdk::metrics::periodic_reader_with_async_runtime::PeriodicReader;
    use opentelemetry_sdk::runtime;

    // Idempotent & race-free: serialize first install so concurrent callers
    // never overwrite `global::set_meter_provider` with a second provider whose
    // registry diverges from `PROM_REGISTRY`.
    if let Some(existing) = METER_PROVIDER.get() {
        return Ok(existing.clone());
    }
    let _guard = INIT_METERS_GUARD.lock();
    if let Some(existing) = METER_PROVIDER.get() {
        return Ok(existing.clone());
    }

    let mut resource_attrs = vec![];
    if let Some(name) = &config.service_name {
        resource_attrs.push(KeyValue::new("service.name", name.clone()));
    }
    if let Some(version) = &config.service_version {
        resource_attrs.push(KeyValue::new("service.version", version.clone()));
    }

    // The Prometheus scrape reader (always): the OSS OTel→Prometheus bridge collects
    // every instrument into this registry, which `/metrics` encodes on demand.
    let registry = prometheus::Registry::new();
    let prom_reader = opentelemetry_prometheus::exporter()
        .with_registry(registry.clone())
        .build()?;
    let bounded_cardinality_view = |instrument: &opentelemetry_sdk::metrics::Instrument| {
        let limit = if instrument.name() == "http.server.request.duration" {
            HTTP_METRIC_CARDINALITY_LIMIT
        } else {
            DEFAULT_METRIC_CARDINALITY_LIMIT
        };
        opentelemetry_sdk::metrics::Stream::builder()
            .with_cardinality_limit(limit)
            .build()
            .ok()
    };
    let mut builder = SdkMeterProvider::builder()
        .with_reader(prom_reader)
        .with_view(bounded_cardinality_view)
        .with_resource(Resource::builder().with_attributes(resource_attrs).build());

    // The OTLP push reader activates ONLY when a base `endpoint` is configured
    // (never sending metrics to a signal-specific `traces_endpoint`).
    if let Some(exporter) = build_otlp_metric_exporter(config)? {
        // The async-runtime reader drives the reqwest-based OTLP exporter on the
        // Tokio runtime; the plain std-thread reader cannot run the async export.
        let reader = PeriodicReader::builder(exporter, runtime::Tokio)
            .with_interval(config.metric_export_interval)
            .build();
        builder = builder.with_reader(reader);
    }

    let provider = builder.build();
    // Publish registry and global meter provider BEFORE setting METER_PROVIDER
    // so any thread observing METER_PROVIDER.get().is_some() is guaranteed by
    // OnceLock release/acquire ordering to see both installed.
    let _ = PROM_REGISTRY.set(registry);
    global::set_meter_provider(provider.clone());
    let _ = METER_PROVIDER.set(provider.clone());
    register_process_metrics();
    Ok(provider)
}

#[allow(dead_code)]
struct ProcessResourceGauges {
    _rss: ObservableGauge<u64>,
    _vmsize: ObservableGauge<u64>,
    _open_fds: ObservableGauge<u64>,
    _threads: ObservableGauge<u64>,
}

static PROCESS_METRICS: OnceLock<ProcessResourceGauges> = OnceLock::new();

fn read_proc_self_status_metrics() -> (u64, u64, u64) {
    let Ok(contents) = std::fs::read_to_string("/proc/self/status") else {
        return (0, 0, 0);
    };
    let mut rss_bytes = 0u64;
    let mut vm_bytes = 0u64;
    let mut threads = 0u64;
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            if let Some(kb) = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
            {
                rss_bytes = kb.saturating_mul(1024);
            }
        } else if let Some(rest) = line.strip_prefix("VmSize:") {
            if let Some(kb) = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
            {
                vm_bytes = kb.saturating_mul(1024);
            }
        } else if let Some(rest) = line.strip_prefix("Threads:")
            && let Some(n) = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
        {
            threads = n;
        }
    }
    (rss_bytes, vm_bytes, threads)
}

fn read_proc_open_fds() -> u64 {
    std::fs::read_dir("/proc/self/fd")
        .map(|rd| rd.count() as u64)
        .unwrap_or(0)
}

/// Register zero-dependency process profiling gauges (RSS, VmSize, open FDs,
/// OS threads) on the global meter so every `/metrics` scrape carries live
/// memory/FD telemetry without external sidecars.
fn register_process_metrics() {
    let _ = PROCESS_METRICS.get_or_init(|| {
        let meter = global::meter("awaken-process");
        ProcessResourceGauges {
            _rss: meter
                .u64_observable_gauge("process_resident_memory_bytes")
                .with_description("Resident memory size in bytes (/proc/self/status VmRSS).")
                .with_callback(|observer| {
                    let (rss, _, _) = read_proc_self_status_metrics();
                    if rss > 0 {
                        observer.observe(rss, &[]);
                    }
                })
                .build(),
            _vmsize: meter
                .u64_observable_gauge("process_virtual_memory_bytes")
                .with_description("Virtual memory size in bytes (/proc/self/status VmSize).")
                .with_callback(|observer| {
                    let (_, vm, _) = read_proc_self_status_metrics();
                    if vm > 0 {
                        observer.observe(vm, &[]);
                    }
                })
                .build(),
            _open_fds: meter
                .u64_observable_gauge("process_open_fds")
                .with_description("Number of open file descriptors (/proc/self/fd).")
                .with_callback(|observer| {
                    let fds = read_proc_open_fds();
                    if fds > 0 {
                        observer.observe(fds, &[]);
                    }
                })
                .build(),
            _threads: meter
                .u64_observable_gauge("process_threads")
                .with_description(
                    "Number of OS threads in this process (/proc/self/status Threads).",
                )
                .with_callback(|observer| {
                    let (_, _, threads) = read_proc_self_status_metrics();
                    if threads > 0 {
                        observer.observe(threads, &[]);
                    }
                })
                .build(),
        }
    });
}

/// Render the whole process's metrics in Prometheus text exposition format — a scrape
/// of the global registry installed by [`init_meters`]. Any observable-gauge callback
/// fires here (at scrape time). Empty when no provider was installed. This is what a
/// role's admin `/metrics` endpoint returns.
#[must_use]
pub fn render_prometheus() -> String {
    let Some(registry) = PROM_REGISTRY.get() else {
        return String::new();
    };
    let metric_families = registry.gather();
    let mut buf = String::new();
    if prometheus::TextEncoder::new()
        .encode_utf8(&metric_families, &mut buf)
        .is_err()
    {
        return String::new();
    }
    buf
}

/// Render the whole process's metrics in OpenMetrics 1.0 text exposition format,
/// including `# {trace_id="...",span_id="..."} <value> <timestamp>` exemplars
/// captured from active `tracing` spans.
#[must_use]
pub fn render_openmetrics() -> String {
    exemplar_store().render_openmetrics(&render_prometheus())
}

/// Content-negotiated `/metrics` renderer: returns OpenMetrics 1.0 with
/// trace-linked exemplars when `Accept` requests `application/openmetrics-text`,
/// and classic Prometheus 0.0.4 text exposition otherwise.
#[must_use]
pub fn render_metrics_for_accept(accept: Option<&str>) -> (&'static str, String) {
    if accept.is_some_and(|value| {
        value
            .to_ascii_lowercase()
            .contains("application/openmetrics-text")
    }) {
        (OPENMETRICS_CONTENT_TYPE, render_openmetrics())
    } else {
        (PROMETHEUS_CONTENT_TYPE, render_prometheus())
    }
}

/// Flush and shut down the meter provider, if one was installed, so buffered
/// metrics are delivered before the process exits. The flush + shutdown run on a
/// detached OS thread with a bounded wait: a stalled OTLP export (or a periodic
/// reader whose export task contends with the shutting-down runtime) must never
/// hang process exit. The thread frees the runtime's workers to drive the async
/// export, so a reachable collector still receives the final batch.
pub(crate) fn shutdown_meter() {
    let Some(provider) = METER_PROVIDER.get().cloned() else {
        return;
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = provider.force_flush();
        let _ = provider.shutdown();
        let _ = tx.send(());
    });
    let _ = rx.recv_timeout(std::time::Duration::from_secs(3));
}

#[cfg(test)]
mod meter_tests {
    use super::*;
    use opentelemetry::global;

    // Installing a Prometheus-only provider (no OTLP endpoint) makes both an
    // observable gauge on the global meter AND the `OtelMetricsRecorder`'s business
    // instruments renderable as Prometheus text at scrape time.
    //
    // NOTE: this is deliberately ONE test, not two. `init_meters`/`render_prometheus`
    // are process-global (`OnceLock` provider + `OnceLock` registry) and `global::meter`
    // caches per-name; two meter tests running concurrently can race the global
    // install (the `set_meter_provider` "last wins" can diverge from the `PROM_REGISTRY`
    // "first wins"), scraping the wrong registry. Keeping a single meter test makes the
    // assertion deterministic without any src change or a `serial_test` dev-dep.
    #[test]
    fn init_meters_installs_a_prometheus_scrape_of_the_global_meter() {
        // No endpoint → Prometheus reader only (no OTLP push). Idempotent install.
        init_meters(&OtelConfig::default()).expect("install the global meter provider");

        let _gauge = global::meter("awaken-observability-test")
            .u64_observable_gauge("awaken_meter_test_gauge")
            .with_description("A test gauge.")
            .with_callback(|obs| obs.observe(7, &[]))
            .build();

        let scrape = render_prometheus();
        assert!(
            scrape
                .lines()
                .any(|l| l.starts_with("awaken_meter_test_gauge") && l.trim_end().ends_with(" 7")),
            "the global meter's gauge is scrapeable: {scrape}"
        );

        // --- OtelMetricsRecorder real emission ---
        // The recorder binds its instruments to the same global meter; recording
        // through the real `MetricsRecorder` port must surface those instruments in
        // the scrape — the same oracle the admin `/metrics` endpoint returns.
        use awaken_runtime_contract::metrics::{InferenceMetric, MetricsRecorder};
        use std::time::Duration;

        // --- TDD Red→Green Check (Bug 4): Lazy registration + Bounded Cardinality ---
        // Constructing OtelMetricsRecorder::new() must NOT eagerly register unused
        // worker/inference/tool instruments before a metric is actually recorded.
        let recorder = OtelMetricsRecorder::new();
        assert!(
            RECORDER_INSTRUMENTS.get().is_none(),
            "OtelMetricsRecorder::new() must register instruments lazily, not eagerly across roles"
        );

        // Injecting 256 dynamic label values must be capped by SdkMeterProvider's
        // bounded cardinality View (preventing ValueMap 2000-slot over-allocation
        // and accidental high-cardinality label leaks).
        let guarded_counter = global::meter("awaken-cardinality-test")
            .u64_counter("awaken.cardinality.guard.check")
            .build();
        for idx in 0..256u32 {
            guarded_counter.add(1, &[KeyValue::new("dynamic_id", format!("id-{idx}"))]);
        }
        let cardinality_scrape = render_prometheus();
        let emitted_series = cardinality_scrape
            .lines()
            .filter(|line| line.starts_with("awaken_cardinality_guard_check_total{"))
            .count();
        assert!(
            emitted_series <= 65,
            "SdkMeterProvider must enforce bounded cardinality (<= 65 series incl. overflow), got {emitted_series}"
        );

        recorder.record_inference(InferenceMetric {
            model: "oracle-model",
            outcome: "ok",
            duration: Duration::from_millis(12),
            input_tokens: Some(41),
            output_tokens: Some(7),
        });
        recorder.record_tool("oracle-tool", "ok", Duration::from_millis(3));
        recorder.record_dispatch_claimed();
        recorder.record_dispatch_queue_depth(3);
        recorder.record_dispatch_recovered();
        recorder.record_dispatch_settled("done");
        recorder.record_dispatch_commit("applied", Duration::from_millis(2));
        recorder.record_dispatch_fenced();
        recorder.record_dispatch_in_flight(1);
        recorder.record_dispatch_drive(Duration::from_millis(9));
        recorder.record_circuit_transition("oracle-model", "open");
        // Hand telemetry rule H1: a lifecycle result records one content-free
        // event/outcome counter + duration; a proven launch/reap adjusts the live
        // process gauge through the same global meter.
        record_hand_lifecycle("reacquire", "ok", Duration::from_millis(4));
        add_live_hand(1);
        // Worker-authority telemetry decision rule W1: one bounded outcome emits
        // count/duration/lag/proof instruments; terminal cause emits one separate
        // counter. Identity and content must never become labels.
        record_worker_authority_heartbeat(
            "applied_after_retry",
            Duration::from_millis(5),
            Duration::from_millis(2),
            Duration::from_millis(20_000),
        );
        record_worker_authority_loss("registry_rejected");
        record_worker_acp_probe_failure("agy");
        set_worker_acp_probe_exhausted("agy", true);
        set_worker_acp_probe_exhausted("claude", false);
        set_worker_acp_capabilities_published(2);

        let scrape = render_prometheus();

        // Every instrument the recorder feeds must show up in the scrape. Assert on
        // the sanitized metric-name stems (opentelemetry-prometheus maps `.`→`_` and
        // may add `_total`/unit suffixes), so the check is robust to suffix details.
        for stem in [
            "gen_ai_client_operation_count",
            "gen_ai_client_operation_duration",
            "gen_ai_client_token_usage",
            "gen_ai_client_input_tokens",
            "gen_ai_client_output_tokens",
            "awaken_model_circuit_breaker_transitions",
            "awaken_tool_execution_count",
            "awaken_tool_execution_duration",
            "awaken_dispatch_runs_claimed",
            "awaken_dispatch_runs_settled",
            "awaken_dispatch_queue_depth",
            "awaken_dispatch_runs_recovered",
            "awaken_dispatch_commits",
            "awaken_dispatch_commit_duration",
            "awaken_dispatch_commits_fenced",
            "awaken_dispatch_runs_in_flight",
            "awaken_dispatch_drive_duration",
            "awaken_hand_lifecycle_count",
            "awaken_hand_lifecycle_duration",
            "awaken_hand_live",
            "awaken_worker_authority_heartbeat_count",
            "awaken_worker_authority_heartbeat_duration",
            "awaken_worker_authority_heartbeat_scheduling_lag",
            "awaken_worker_authority_proof_remaining",
            "awaken_worker_authority_loss_count",
            "awaken_worker_acp_probe_failures_total",
            "awaken_worker_acp_probe_exhausted",
            "awaken_worker_acp_capabilities_published",
        ] {
            assert!(
                scrape.contains(stem),
                "instrument `{stem}` must appear in the scrape:\n{scrape}"
            );
        }

        // Exact canonical Prometheus metric names & label wiring for Worker ACP probes
        // (coordinated with PrometheusRules).
        assert!(
            scrape.lines().any(|line| {
                line.starts_with("awaken_worker_acp_probe_failures_total{")
                    && line.contains(r#"cli="agy""#)
                    && line.trim_end().ends_with(" 1")
            }),
            "exact counter awaken_worker_acp_probe_failures_total{{cli=\"agy\"}} == 1 missing:\n{scrape}"
        );
        assert!(
            scrape.lines().any(|line| {
                line.starts_with("awaken_worker_acp_probe_exhausted{")
                    && line.contains(r#"cli="agy""#)
                    && line.trim_end().ends_with(" 1")
            }),
            "exact gauge awaken_worker_acp_probe_exhausted{{cli=\"agy\"}} == 1 missing:\n{scrape}"
        );
        assert!(
            scrape.lines().any(|line| {
                line.starts_with("awaken_worker_acp_probe_exhausted{")
                    && line.contains(r#"cli="claude""#)
                    && line.trim_end().ends_with(" 0")
            }),
            "exact gauge awaken_worker_acp_probe_exhausted{{cli=\"claude\"}} == 0 missing:\n{scrape}"
        );
        assert!(
            scrape.lines().any(|line| {
                line.starts_with("awaken_worker_acp_capabilities_published")
                    && !line.starts_with('#')
                    && line.trim_end().ends_with(" 2")
            }),
            "exact gauge awaken_worker_acp_capabilities_published == 2 missing:\n{scrape}"
        );

        // Structure-only labels are carried through (model id + outcome), never content.
        assert!(
            scrape.contains("oracle-model")
                && scrape.contains("oracle-tool")
                && scrape.contains("reacquire"),
            "the structure-only labels are present in the scrape:\n{scrape}"
        );

        // Constructing additional recorders (as per-session runtime creation does)
        // must reuse the shared process-wide observable gauge rather than
        // registering duplicate callbacks that clobber the live queue depth with 0.
        recorder.record_dispatch_queue_depth(42);
        let second = OtelMetricsRecorder::new();
        let third = OtelMetricsRecorder::default();
        let _ = (&second, &third);
        let scrape_after = render_prometheus();
        let depth_lines: Vec<&str> = scrape_after
            .lines()
            .filter(|line| line.starts_with("awaken_dispatch_queue_depth"))
            .collect();
        assert_eq!(
            depth_lines.len(),
            1,
            "exactly one dispatch queue depth series must be exported: {depth_lines:?}"
        );
        assert!(
            depth_lines[0].trim_end().ends_with(" 42"),
            "additional OtelMetricsRecorder instances must not overwrite live queue depth with 0: {depth_lines:?}"
        );

        // Verify all 6 seconds-unit histograms emit explicit sub-second buckets
        // (e.g. le="0.005"/le="0.05"/le="0.1") instead of OTel's default 5s..10000s
        // buckets that blind Prometheus quantiles below 5 seconds.
        record_worker_authority_heartbeat(
            "applied",
            Duration::from_millis(81),
            Duration::from_millis(2),
            Duration::from_secs(20),
        );
        record_hand_lifecycle("launch", "ok", Duration::from_millis(120));
        recorder.record_tool("shell", "ok", Duration::from_millis(45));
        recorder.record_dispatch_drive(Duration::from_millis(320));
        recorder.record_dispatch_commit("applied", Duration::from_millis(18));

        let scrape_hist = render_prometheus();
        for metric_prefix in [
            "awaken_worker_authority_heartbeat_duration_seconds_bucket",
            "awaken_worker_authority_heartbeat_scheduling_lag_seconds_bucket",
            "awaken_hand_lifecycle_duration_seconds_bucket",
            "awaken_tool_execution_duration_seconds_bucket",
            "awaken_dispatch_drive_duration_seconds_bucket",
            "awaken_dispatch_commit_duration_seconds_bucket",
        ] {
            let has_subsecond = scrape_hist
                .lines()
                .any(|l| l.starts_with(metric_prefix) && l.contains("le=\"0.05\""));
            let has_ms_default_leak = scrape_hist
                .lines()
                .any(|l| l.starts_with(metric_prefix) && l.contains("le=\"75\""));
            assert!(
                has_subsecond,
                "histogram {metric_prefix} must expose sub-second bucket le=\"0.05\""
            );
            assert!(
                !has_ms_default_leak,
                "histogram {metric_prefix} must not fall back to OTel default le=\"75\" bucket"
            );
        }

        // Generic sweep across EVERY emitted `*_duration_seconds_bucket` and
        // `*_lag_seconds_bucket` series so no future seconds-unit histogram can
        // silently fall back to OTel's default 5s..10000s buckets.
        let mut duration_families: std::collections::BTreeSet<&str> =
            std::collections::BTreeSet::new();
        for line in scrape_hist.lines() {
            if let Some((metric_name, _)) = line.split_once('{')
                && (metric_name.ends_with("_duration_seconds_bucket")
                    || metric_name.ends_with("_lag_seconds_bucket"))
            {
                duration_families.insert(metric_name);
            }
        }
        assert!(
            duration_families.len() >= 6,
            "expected at least 6 seconds-unit histogram families in sweep, got {duration_families:?}"
        );
        for family in duration_families {
            let has_subsecond = scrape_hist.lines().any(|l| {
                l.starts_with(family)
                    && (l.contains("le=\"0.05\"")
                        || l.contains("le=\"0.04\"")
                        || l.contains("le=\"0.01\""))
            });
            let leaks_ms_default = scrape_hist
                .lines()
                .any(|l| l.starts_with(family) && l.contains("le=\"75\""));
            assert!(
                has_subsecond && !leaks_ms_default,
                "seconds-unit histogram family {family} failed sub-second bucket resolution sweep"
            );
        }

        // HTTP duration histogram receives the higher 256-series cardinality cap
        // so 80+ distinct routes do not overflow the 64-series default limit.
        for idx in 0..80u32 {
            record_http_request(
                "GET",
                &format!("/v1/cap-test-{idx}"),
                200,
                Duration::from_millis(12),
            );
        }
        let http_scrape = render_prometheus();
        let http_series = http_scrape
            .lines()
            .filter(|line| line.starts_with("http_server_request_duration_seconds_count{"))
            .count();
        assert!(
            http_series >= 80,
            "http.server.request.duration must retain >= 80 distinct routes under HTTP_METRIC_CARDINALITY_LIMIT=256, got {http_series}"
        );

        // On Linux, process profiling gauges (RSS, open FDs, threads) must render.
        #[cfg(target_os = "linux")]
        for proc_metric in [
            "process_resident_memory_bytes",
            "process_open_fds",
            "process_threads",
        ] {
            assert!(
                http_scrape.contains(proc_metric),
                "process metric `{proc_metric}` must appear in `/metrics`:\n{http_scrape}"
            );
        }
    }

    #[test]
    fn otlp_metric_exporter_posts_to_v1_metrics_with_headers_and_skips_traces_only() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;
        use std::time::Duration;

        use opentelemetry::metrics::MeterProvider as _;
        use opentelemetry_sdk::metrics::periodic_reader_with_async_runtime::PeriodicReader;
        use opentelemetry_sdk::runtime;

        // A traces-only config must NEVER construct an OTLP metric exporter.
        let traces_only = OtelConfig::builder()
            .traces_endpoint("http://127.0.0.1:4318/v1/traces")
            .build();
        assert!(
            build_otlp_metric_exporter(&traces_only)
                .expect("traces-only config is valid")
                .is_none(),
            "metrics exporter must not send metrics to traces_endpoint"
        );

        // A base endpoint must append /v1/metrics and forward configured headers.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback collector");
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::sync_channel::<String>(1);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept otlp metric request");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        raw.extend_from_slice(&buf[..n]);
                        if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = tx.send(String::from_utf8_lossy(&raw).into_owned());
        });

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build tokio runtime");
        let mut config = OtelConfig::builder()
            .endpoint(format!("http://{addr}"))
            .service_name("awaken-otlp-metric-test")
            .build();
        config.headers = vec![("x-awaken-metric-key".to_owned(), "metric-789".to_owned())];
        config.timeout = Duration::from_secs(2);

        let provider = rt.block_on(async {
            let exporter = build_otlp_metric_exporter(&config)
                .expect("build otlp metric exporter")
                .expect("base endpoint yields metric exporter");
            let reader = PeriodicReader::builder(exporter, runtime::Tokio)
                .with_interval(Duration::from_secs(60))
                .build();
            SdkMeterProvider::builder().with_reader(reader).build()
        });
        let counter = provider
            .meter("awaken-otlp-metric-test")
            .u64_counter("awaken.metric.wire.check")
            .build();
        counter.add(1, &[]);
        let _ = provider.force_flush();
        let _ = provider.shutdown();
        drop(rt);

        let request = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("collector received metric POST");
        server.join().unwrap();

        let first_line = request.lines().next().unwrap_or_default();
        assert!(
            first_line.starts_with("POST /v1/metrics "),
            "base endpoint must append /v1/metrics: {first_line:?}"
        );
        let lower = request.to_ascii_lowercase();
        assert!(
            lower.contains("x-awaken-metric-key: metric-789"),
            "configured OTLP headers must be sent on metric exports: {request:?}"
        );
    }
}
