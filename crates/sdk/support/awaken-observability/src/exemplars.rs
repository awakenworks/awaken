// @formal surface exclude=observability_adapter
// @formal owner crates/sdk/support/awaken-observability/src/exemplars.rs
// @formal reason: Bounded in-memory exemplar reservoir bridging active tracing spans onto
// @formal reason: OpenMetrics `/metrics` scrapes and OTLP `/v1/metrics` protobuf exports.
//! Trace-linked metric exemplars for OpenMetrics `/metrics` and OTLP `/v1/metrics`.
//!
//! `opentelemetry_sdk 0.32` leaves `exemplars: vec![]` empty in its built-in
//! metric aggregators even though OTLP protobuf (`opentelemetry_proto`) and
//! OpenMetrics 1.0 both natively carry exemplars. This module captures bounded
//! per-series / per-bucket exemplars from the active `tracing` span at metric
//! recording time and attaches them on both export paths:
//!   1. OpenMetrics 1.0 `/metrics` scrape (`# {trace_id="...",span_id="..."} <val> <ts>`).
//!   2. OTLP/HTTP `/v1/metrics` protobuf (`NumberDataPoint.exemplars` & `HistogramDataPoint.exemplars`).

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use awaken_sync::LeafLock;
use opentelemetry::KeyValue;
use opentelemetry::trace::TraceContextExt as _;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value;
use opentelemetry_proto::tonic::metrics::v1::{
    Exemplar as ProtoExemplar, exemplar as proto_exemplar, metric as proto_metric,
};
use opentelemetry_sdk::error::{OTelSdkError, OTelSdkResult};
use opentelemetry_sdk::metrics::Temporality;
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use prost::Message as _;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

use crate::config::OtelConfig;

const MAX_EXEMPLAR_ENTRIES: usize = 2048;

/// OpenMetrics 1.0 exposition content type (required by Prometheus/Grafana
/// scrapers to parse `# {trace_id="...",span_id="..."}` exemplars).
pub(crate) const OPENMETRICS_CONTENT_TYPE: &str =
    "application/openmetrics-text; version=1.0.0; charset=utf-8";

/// Classic Prometheus text exposition content type.
pub(crate) const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ExemplarRecord {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub value: f64,
    pub int_value: Option<i64>,
    pub time_unix_nano: u64,
}

impl ExemplarRecord {
    fn trace_id_hex(&self) -> String {
        format!("{:032x}", u128::from_be_bytes(self.trace_id))
    }

    fn span_id_hex(&self) -> String {
        format!("{:016x}", u64::from_be_bytes(self.span_id))
    }

    fn to_proto(&self) -> ProtoExemplar {
        let value = match self.int_value {
            Some(v) => Some(proto_exemplar::Value::AsInt(v)),
            None => Some(proto_exemplar::Value::AsDouble(self.value)),
        };
        ProtoExemplar {
            filtered_attributes: Vec::new(),
            time_unix_nano: self.time_unix_nano,
            span_id: self.span_id.to_vec(),
            trace_id: self.trace_id.to_vec(),
            value,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct SeriesKey {
    /// Sanitized Prometheus-style metric stem (dots replaced by underscores).
    stem: String,
    /// Sorted `(sanitized_key, string_value)` pairs.
    labels: Vec<(String, String)>,
    /// Histogram bucket upper bound (`None` for counters, `Some("+Inf")` or
    /// canonical float string for histogram buckets).
    bucket_le: Option<String>,
}

struct StoreState {
    entries: BTreeMap<SeriesKey, ExemplarRecord>,
    order: VecDeque<SeriesKey>,
}

/// Bounded in-memory store holding the latest sampled exemplar per metric
/// series (for counters) or per `(series, bucket_le)` (for histograms).
pub(crate) struct ExemplarStore {
    inner: LeafLock<StoreState>,
    clock: Arc<dyn awaken_time::WallClock>,
}

impl ExemplarStore {
    pub(crate) fn with_clock(clock: Arc<dyn awaken_time::WallClock>) -> Self {
        Self {
            inner: LeafLock::new(StoreState {
                entries: BTreeMap::new(),
                order: VecDeque::new(),
            }),
            clock,
        }
    }

    pub(crate) fn new() -> Self {
        Self::with_clock(crate::telemetry_clock())
    }

    fn insert(&self, key: SeriesKey, record: ExemplarRecord) {
        let mut state = self.inner.lock();
        if !state.entries.contains_key(&key) {
            while state.entries.len() >= MAX_EXEMPLAR_ENTRIES {
                if let Some(oldest) = state.order.pop_front() {
                    state.entries.remove(&oldest);
                } else {
                    break;
                }
            }
            state.order.push_back(key.clone());
        }
        state.entries.insert(key, record);
    }

    /// Capture an exemplar for a counter increment if the current `tracing` span
    /// carries a valid sampled OpenTelemetry trace context.
    pub(crate) fn record_counter(&self, otel_name: &str, value: u64, labels: &[KeyValue]) {
        let Some((trace_id, span_id)) = current_sampled_span_context() else {
            return;
        };
        let key = SeriesKey {
            stem: sanitize_identifier(otel_name),
            labels: canonical_labels_from_kv(labels),
            bucket_le: None,
        };
        let record = ExemplarRecord {
            trace_id,
            span_id,
            value: value as f64,
            int_value: i64::try_from(value).ok(),
            time_unix_nano: self.clock.now().as_unix_nanos_u64(),
        };
        self.insert(key, record);
    }

    /// Capture an exemplar for a histogram observation into its aligned bucket
    /// (`le` = smallest bound >= `value`, or `+Inf`).
    pub(crate) fn record_histogram(
        &self,
        otel_name: &str,
        value: f64,
        bounds: &[f64],
        labels: &[KeyValue],
    ) {
        let Some((trace_id, span_id)) = current_sampled_span_context() else {
            return;
        };
        let bucket = bounds
            .iter()
            .copied()
            .find(|bound| value <= *bound)
            .map(format_le_bound)
            .unwrap_or_else(|| "+Inf".to_owned());
        let key = SeriesKey {
            stem: sanitize_identifier(otel_name),
            labels: canonical_labels_from_kv(labels),
            bucket_le: Some(bucket),
        };
        let record = ExemplarRecord {
            trace_id,
            span_id,
            value,
            int_value: None,
            time_unix_nano: self.clock.now().as_unix_nanos_u64(),
        };
        self.insert(key, record);
    }

    fn snapshot(&self) -> Vec<(SeriesKey, ExemplarRecord)> {
        let state = self.inner.lock();
        state
            .entries
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Enrich an OTLP `ExportMetricsServiceRequest` in-place by attaching
    /// captured exemplars onto matching `Sum` and `Histogram` data points.
    pub(crate) fn enrich_otlp_request(&self, request: &mut ExportMetricsServiceRequest) {
        let entries = self.snapshot();
        if entries.is_empty() {
            return;
        }
        for rm in &mut request.resource_metrics {
            for sm in &mut rm.scope_metrics {
                for metric in &mut sm.metrics {
                    let stem = sanitize_identifier(&metric.name);
                    let Some(data) = metric.data.as_mut() else {
                        continue;
                    };
                    match data {
                        proto_metric::Data::Sum(sum) => {
                            for dp in &mut sum.data_points {
                                let labels = canonical_labels_from_proto(&dp.attributes);
                                if let Some((_, rec)) = entries.iter().find(|(k, _)| {
                                    k.bucket_le.is_none() && k.stem == stem && k.labels == labels
                                }) {
                                    dp.exemplars.push(rec.to_proto());
                                }
                            }
                        }
                        proto_metric::Data::Histogram(hist) => {
                            for dp in &mut hist.data_points {
                                let labels = canonical_labels_from_proto(&dp.attributes);
                                for (_, rec) in entries.iter().filter(|(k, _)| {
                                    k.bucket_le.is_some() && k.stem == stem && k.labels == labels
                                }) {
                                    dp.exemplars.push(rec.to_proto());
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    /// Render Prometheus text exposition into OpenMetrics 1.0 text with
    /// `# {trace_id="...",span_id="..."} <value> <timestamp>` exemplars.
    pub(crate) fn render_openmetrics(&self, prom_text: &str) -> String {
        let entries = self.snapshot();
        let mut out = String::with_capacity(prom_text.len() + entries.len() * 96 + 8);
        for line in prom_text.lines() {
            if line.is_empty() || line.starts_with('#') {
                out.push_str(line);
                out.push('\n');
                continue;
            }
            out.push_str(line);
            if let Some(exemplar) = match_prometheus_line(line, &entries) {
                let ts_secs = (exemplar.time_unix_nano as f64) / 1_000_000_000.0;
                let _ = write!(
                    out,
                    " # {{trace_id=\"{}\",span_id=\"{}\"}} {} {:.3}",
                    exemplar.trace_id_hex(),
                    exemplar.span_id_hex(),
                    exemplar.value,
                    ts_secs
                );
            }
            out.push('\n');
        }
        out.push_str("# EOF\n");
        out
    }
}

fn current_sampled_span_context() -> Option<([u8; 16], [u8; 8])> {
    let cx = tracing::Span::current().context();
    let span = cx.span();
    let sc = span.span_context();
    if !sc.is_valid() || !sc.is_sampled() {
        return None;
    }
    Some((sc.trace_id().to_bytes(), sc.span_id().to_bytes()))
}

fn sanitize_identifier(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn format_le_bound(bound: f64) -> String {
    if bound.is_infinite() {
        "+Inf".to_owned()
    } else if bound == 0.0 {
        "0".to_owned()
    } else {
        format!("{bound}")
    }
}

fn canonical_labels_from_kv(labels: &[KeyValue]) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = labels
        .iter()
        .map(|kv| (sanitize_identifier(kv.key.as_str()), kv.value.to_string()))
        .collect();
    pairs.sort();
    pairs
}

fn canonical_labels_from_proto(
    attrs: &[opentelemetry_proto::tonic::common::v1::KeyValue],
) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = attrs
        .iter()
        .filter_map(|kv| {
            let v = kv.value.as_ref()?.value.as_ref()?;
            let rendered = match v {
                any_value::Value::StringValue(s) => s.clone(),
                any_value::Value::BoolValue(b) => b.to_string(),
                any_value::Value::IntValue(i) => i.to_string(),
                any_value::Value::DoubleValue(d) => d.to_string(),
                _ => return None,
            };
            Some((sanitize_identifier(&kv.key), rendered))
        })
        .collect();
    pairs.sort();
    pairs
}

/// Match a Prometheus text sample line (`name{k="v",...} value`) to a recorded
/// exemplar. Handles Prometheus unit/total suffixes (`_total`, `_seconds_bucket`,
/// `_bucket`) and ignores Prometheus-only `otel_scope_*` labels.
fn match_prometheus_line<'a>(
    line: &str,
    entries: &'a [(SeriesKey, ExemplarRecord)],
) -> Option<&'a ExemplarRecord> {
    let (metric_part, _rest) = line.split_once(' ')?;
    let (raw_name, raw_labels) = match metric_part.split_once('{') {
        Some((name, rest)) => (name, rest.strip_suffix('}')?),
        None => (metric_part, ""),
    };

    let mut labels = Vec::new();
    let mut le_value: Option<String> = None;
    if !raw_labels.is_empty() {
        for (k, v) in parse_prometheus_labels(raw_labels) {
            if k == "le" {
                le_value = Some(v);
            } else if k == "otel_scope_name"
                || k == "otel_scope_version"
                || k == "otel_scope_schema_url"
            {
                continue;
            } else {
                labels.push((k, v));
            }
        }
    }
    labels.sort();

    if let Some(le) = le_value {
        let base_stem = strip_histogram_bucket_suffix(raw_name)?;
        entries
            .iter()
            .find(|(k, _)| {
                k.bucket_le.as_deref() == Some(le.as_str())
                    && (k.stem == base_stem
                        || raw_name.starts_with(&format!("{}_", k.stem))
                        || k.stem == raw_name.trim_end_matches("_bucket"))
                    && k.labels == labels
            })
            .map(|(_, rec)| rec)
    } else if raw_name.ends_with("_total") {
        let base_stem = raw_name.trim_end_matches("_total");
        entries
            .iter()
            .find(|(k, _)| {
                k.bucket_le.is_none()
                    && (k.stem == base_stem || k.stem == raw_name)
                    && k.labels == labels
            })
            .map(|(_, rec)| rec)
    } else {
        None
    }
}

fn strip_histogram_bucket_suffix(raw_name: &str) -> Option<&str> {
    let without_bucket = raw_name.strip_suffix("_bucket")?;
    Some(
        without_bucket
            .strip_suffix("_seconds")
            .or_else(|| without_bucket.strip_suffix("_milliseconds"))
            .unwrap_or(without_bucket),
    )
}

fn parse_prometheus_labels(raw: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut chars = raw.chars().peekable();
    while chars.peek().is_some() {
        while matches!(chars.peek(), Some(',' | ' ')) {
            chars.next();
        }
        let mut key = String::new();
        while let Some(&c) = chars.peek() {
            if c == '=' {
                chars.next();
                break;
            }
            key.push(c);
            chars.next();
        }
        if key.is_empty() {
            break;
        }
        if chars.peek() == Some(&'"') {
            chars.next();
        }
        let mut val = String::new();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(escaped) = chars.next() {
                    match escaped {
                        'n' => val.push('\n'),
                        '"' => val.push('"'),
                        '\\' => val.push('\\'),
                        other => {
                            val.push('\\');
                            val.push(other);
                        }
                    }
                }
            } else if c == '"' {
                break;
            } else {
                val.push(c);
            }
        }
        pairs.push((key, val));
    }
    pairs
}

/// OTLP/HTTP protobuf `PushMetricExporter` that converts `ResourceMetrics` via
/// `opentelemetry_proto` and injects captured trace-linked [`Exemplar`]s before
/// POSTing to `{endpoint}/v1/metrics`.
pub(crate) struct ExemplarOtlpMetricExporter {
    endpoint: String,
    headers: Vec<(String, String)>,
    client: awaken_outbound_http::ExternalHttpClient,
    exemplars: Arc<ExemplarStore>,
}

impl std::fmt::Debug for ExemplarOtlpMetricExporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExemplarOtlpMetricExporter")
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

impl ExemplarOtlpMetricExporter {
    pub(crate) fn from_config(
        config: &OtelConfig,
        exemplars: Arc<ExemplarStore>,
    ) -> Result<Option<Self>, Box<dyn std::error::Error + Send + Sync>> {
        let Some(endpoint) = config.resolved_metrics_http_endpoint() else {
            return Ok(None);
        };
        if let Some(warning) =
            crate::otel::unsupported_protocol_warning("metrics", &config.protocol)
        {
            tracing::warn!("{warning}");
        }
        let client =
            awaken_outbound_http::ExternalHttpClient::for_target(&endpoint, config.timeout)?;
        Ok(Some(Self {
            endpoint,
            headers: config.headers.clone(),
            client,
            exemplars,
        }))
    }
}

impl PushMetricExporter for ExemplarOtlpMetricExporter {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        let mut request = ExportMetricsServiceRequest::from(metrics);
        self.exemplars.enrich_otlp_request(&mut request);
        let body = request.encode_to_vec();

        let reply = self
            .client
            .post_bytes(
                &self.endpoint,
                "application/x-protobuf",
                &self.headers,
                body,
            )
            .await
            .map_err(|err| OTelSdkError::InternalFailure(err.to_string()))?;
        if !reply.is_success() {
            return Err(OTelSdkError::InternalFailure(format!(
                "OTLP metrics export failed with HTTP {}",
                reply.status()
            )));
        }
        Ok(())
    }

    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    fn shutdown(&self) -> OTelSdkResult {
        Ok(())
    }

    fn shutdown_with_timeout(&self, _timeout: Duration) -> OTelSdkResult {
        Ok(())
    }

    fn temporality(&self) -> Temporality {
        Temporality::Cumulative
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::metrics::SdkMeterProvider;
    use opentelemetry_sdk::metrics::periodic_reader_with_async_runtime::PeriodicReader;
    use opentelemetry_sdk::trace::SdkTracerProvider;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use tracing_subscriber::layer::SubscriberExt as _;

    #[test]
    fn exemplar_store_enriches_both_openmetrics_and_otlp_protobuf_with_exact_trace_and_span_ids() {
        let store = Arc::new(ExemplarStore::new());
        let tracer_provider = SdkTracerProvider::builder().build();
        let tracer = tracer_provider.tracer("awaken-exemplar-test");
        let subscriber =
            tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(tracer));

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock otlp metric server");
        let addr = listener.local_addr().expect("mock addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept otlp metric request");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut header_end = None;
            let mut content_length = 0usize;
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        raw.extend_from_slice(&buf[..n]);
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let head = String::from_utf8_lossy(&raw[..pos]);
                            for line in head.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_length = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_length
                        {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/x-protobuf\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            raw
        });

        let config = OtelConfig::builder()
            .endpoint(format!("http://{addr}/otlp"))
            .service_name("awaken-exemplar-test")
            .build();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");

        let (expected_tid, expected_sid, prom_text) = rt.block_on(async {
            let exporter = ExemplarOtlpMetricExporter::from_config(&config, store.clone())
                .expect("build exporter")
                .expect("exporter present");
            let prom_registry = prometheus::Registry::new();
            let prom_reader = opentelemetry_prometheus::exporter()
                .with_registry(prom_registry.clone())
                .build()
                .expect("prom reader");
            let provider = SdkMeterProvider::builder()
                .with_reader(prom_reader)
                .with_reader(
                    PeriodicReader::builder(exporter, opentelemetry_sdk::runtime::Tokio)
                        .with_interval(Duration::from_secs(60))
                        .build(),
                )
                .build();
            let meter = opentelemetry::metrics::MeterProvider::meter(&provider, "exemplar-test");
            let counter = meter.u64_counter("gen_ai.client.operation.count").build();
            let hist = meter
                .f64_histogram("gen_ai.client.operation.duration")
                .with_unit("s")
                .with_boundaries(vec![0.01, 0.1, 1.0])
                .build();

            let (tid, sid) = tracing::subscriber::with_default(subscriber, || {
                let span = tracing::info_span!("chat");
                let _enter = span.enter();
                let cx = span.context();
                let span_ref = cx.span();
                let sc = span_ref.span_context();
                let labels = [
                    KeyValue::new("gen_ai.operation.name", "chat"),
                    KeyValue::new("gen_ai.request.model", "test-model"),
                    KeyValue::new("outcome", "ok"),
                ];
                counter.add(1, &labels);
                store.record_counter("gen_ai.client.operation.count", 1, &labels);
                hist.record(0.042, &labels);
                store.record_histogram(
                    "gen_ai.client.operation.duration",
                    0.042,
                    &[0.01, 0.1, 1.0],
                    &labels,
                );
                (sc.trace_id().to_bytes(), sc.span_id().to_bytes())
            });

            let families = prom_registry.gather();
            let mut prom_text = String::new();
            prometheus::TextEncoder::new()
                .encode_utf8(&families, &mut prom_text)
                .expect("encode prom");

            provider.force_flush().expect("flush metrics");
            let _ = provider.shutdown();
            (tid, sid, prom_text)
        });

        let expected_tid_hex = format!("{:032x}", u128::from_be_bytes(expected_tid));
        let expected_sid_hex = format!("{:016x}", u64::from_be_bytes(expected_sid));

        // 1) OpenMetrics 1.0 scrape must attach `# {trace_id="...",span_id="..."}` to both
        //    counter `_total` and histogram `_bucket{...,le="0.1"}` lines and end with `# EOF`.
        let openmetrics = store.render_openmetrics(&prom_text);
        let expected_tag =
            format!("# {{trace_id=\"{expected_tid_hex}\",span_id=\"{expected_sid_hex}\"}}");
        assert!(
            openmetrics.lines().any(|l| {
                l.starts_with("gen_ai_client_operation_count_total{") && l.contains(&expected_tag)
            }),
            "OpenMetrics counter missing exemplar {expected_tag}:\n{openmetrics}"
        );
        assert!(
            openmetrics.lines().any(|l| {
                l.starts_with("gen_ai_client_operation_duration_seconds_bucket{")
                    && l.contains("le=\"0.1\"")
                    && l.contains(&expected_tag)
            }),
            "OpenMetrics histogram bucket missing exemplar {expected_tag}:\n{openmetrics}"
        );
        assert!(openmetrics.ends_with("# EOF\n"));

        // 2) OTLP/HTTP protobuf request must carry exact `trace_id` and `span_id` exemplars
        //    on both the Sum and Histogram data points.
        let raw = server.join().expect("mock server thread");
        let header_end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("http headers")
            + 4;
        let decoded = ExportMetricsServiceRequest::decode(&raw[header_end..])
            .expect("decode ExportMetricsServiceRequest protobuf");

        let mut saw_counter_exemplar = false;
        let mut saw_hist_exemplar = false;
        for rm in &decoded.resource_metrics {
            for sm in &rm.scope_metrics {
                for metric in &sm.metrics {
                    match metric.data.as_ref() {
                        Some(proto_metric::Data::Sum(sum))
                            if metric.name == "gen_ai.client.operation.count" =>
                        {
                            for dp in &sum.data_points {
                                for ex in &dp.exemplars {
                                    if ex.trace_id == expected_tid && ex.span_id == expected_sid {
                                        saw_counter_exemplar = true;
                                    }
                                }
                            }
                        }
                        Some(proto_metric::Data::Histogram(hist))
                            if metric.name == "gen_ai.client.operation.duration" =>
                        {
                            for dp in &hist.data_points {
                                for ex in &dp.exemplars {
                                    if ex.trace_id == expected_tid && ex.span_id == expected_sid {
                                        saw_hist_exemplar = true;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        assert!(saw_counter_exemplar, "OTLP Sum missing exact exemplar");
        assert!(saw_hist_exemplar, "OTLP Histogram missing exact exemplar");
    }
}
