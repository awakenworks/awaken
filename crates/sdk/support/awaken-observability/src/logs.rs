// @formal surface exclude=observability_adapter
// @formal owner crates/sdk/support/awaken-observability/src/logs.rs
// @formal reason: Projects already-emitted tracing events into OTLP logs with trace/span
// @formal reason: correlation; export failures never mutate or gate product state.
//! OTLP/HTTP log export and trace-context correlation for `tracing` events.
//!
//! When a base `OTEL_EXPORTER_OTLP_ENDPOINT` is configured (not a traces-only
//! override), [`build_log_layer`] installs a Tokio-backed `BatchLogProcessor`
//! exporting to `{endpoint}/v1/logs` and returns a `tracing_subscriber::Layer`
//! that attaches the active OpenTelemetry `trace_id`, `span_id`, and
//! `trace_flags` to every emitted log record.

use std::cell::Cell;
use std::sync::OnceLock;
use std::time::{Duration, UNIX_EPOCH};

use opentelemetry::KeyValue;
use opentelemetry::logs::{AnyValue, LogRecord as _, Logger as _, LoggerProvider as _, Severity};
use opentelemetry::trace::{SpanId, TraceContextExt as _, TraceFlags, TraceId};
use opentelemetry_sdk::logs::{SdkLogger, SdkLoggerProvider};
use tracing::field::{Field, Visit};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

use crate::config::{ObservabilityConfig, OtelConfig};

static LOGGER_PROVIDER: OnceLock<SdkLoggerProvider> = OnceLock::new();

thread_local! {
    static IN_LOG_BRIDGE: Cell<bool> = const { Cell::new(false) };
}

/// Targets excluded from OTLP log export to avoid recursive export loops.
fn is_suppressed_target(target: &str) -> bool {
    target.starts_with("opentelemetry")
        || target.starts_with("hyper")
        || target.starts_with("h2")
        || target.starts_with("reqwest")
        || target.starts_with("tonic")
        || target.starts_with("rustls")
}

/// Tracing layer bridging structured `tracing::Event`s into an OTel `SdkLogger`
/// with active trace/span correlation.
pub(crate) struct OtelLogBridgeLayer {
    logger: SdkLogger,
    clock: std::sync::Arc<dyn awaken_time::WallClock>,
}

impl OtelLogBridgeLayer {
    fn new(logger: SdkLogger, clock: std::sync::Arc<dyn awaken_time::WallClock>) -> Self {
        Self { logger, clock }
    }
}

struct EventFieldVisitor {
    message: Option<String>,
    explicit_trace_id: Option<TraceId>,
    explicit_span_id: Option<SpanId>,
    attributes: Vec<(String, AnyValue)>,
}

impl EventFieldVisitor {
    fn new() -> Self {
        Self {
            message: None,
            explicit_trace_id: None,
            explicit_span_id: None,
            attributes: Vec::new(),
        }
    }

    fn maybe_capture_correlation(&mut self, name: &str, value: &str) {
        if name == "trace_id"
            && value.len() == 32
            && let Ok(tid) = TraceId::from_hex(value)
            && tid != TraceId::INVALID
        {
            self.explicit_trace_id = Some(tid);
        } else if name == "span_id"
            && value.len() == 16
            && let Ok(sid) = SpanId::from_hex(value)
            && sid != SpanId::INVALID
        {
            self.explicit_span_id = Some(sid);
        }
    }
}

impl Visit for EventFieldVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        let name = field.name();
        if name == "message" {
            self.message = Some(value.to_owned());
        } else {
            self.maybe_capture_correlation(name, value);
            self.attributes
                .push((name.to_owned(), AnyValue::String(value.to_owned().into())));
        }
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.attributes
            .push((field.name().to_owned(), AnyValue::Boolean(value)));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.attributes
            .push((field.name().to_owned(), AnyValue::Int(value)));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if let Ok(signed) = i64::try_from(value) {
            self.attributes
                .push((field.name().to_owned(), AnyValue::Int(signed)));
        } else {
            self.attributes.push((
                field.name().to_owned(),
                AnyValue::String(value.to_string().into()),
            ));
        }
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.attributes
            .push((field.name().to_owned(), AnyValue::Double(value)));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let rendered = format!("{value:?}");
        let name = field.name();
        if name == "message" {
            self.message = Some(rendered);
        } else {
            self.attributes
                .push((name.to_owned(), AnyValue::String(rendered.into())));
        }
    }
}

const fn map_severity(level: &tracing::Level) -> (Severity, &'static str) {
    match *level {
        tracing::Level::TRACE => (Severity::Trace, "TRACE"),
        tracing::Level::DEBUG => (Severity::Debug, "DEBUG"),
        tracing::Level::INFO => (Severity::Info, "INFO"),
        tracing::Level::WARN => (Severity::Warn, "WARN"),
        tracing::Level::ERROR => (Severity::Error, "ERROR"),
    }
}

impl<S> Layer<S> for OtelLogBridgeLayer
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        if is_suppressed_target(meta.target()) {
            return;
        }
        let already_inside = IN_LOG_BRIDGE.with(|flag| flag.replace(true));
        if already_inside {
            return;
        }
        struct ResetGuard;
        impl Drop for ResetGuard {
            fn drop(&mut self) {
                IN_LOG_BRIDGE.with(|flag| flag.set(false));
            }
        }
        let _guard = ResetGuard;

        let mut visitor = EventFieldVisitor::new();
        event.record(&mut visitor);

        let now_nanos = self.clock.now().as_unix_nanos_u64();
        let observed = UNIX_EPOCH + Duration::from_nanos(now_nanos);
        let (severity_number, severity_text) = map_severity(meta.level());

        let mut record = self.logger.create_log_record();
        record.set_timestamp(observed);
        record.set_observed_timestamp(observed);
        record.set_severity_number(severity_number);
        record.set_severity_text(severity_text);
        record.set_target(meta.target().to_owned());
        if let Some(body) = visitor.message {
            record.set_body(AnyValue::String(body.into()));
        } else {
            record.set_body(AnyValue::String(meta.name().to_owned().into()));
        }
        record.add_attribute("code.namespace", meta.target().to_owned());
        for (key, value) in visitor.attributes {
            record.add_attribute(key, value);
        }

        // Attach active OpenTelemetry trace/span context from the current tracing
        // span so GreptimeDB / OTel backends correlate logs directly to traces.
        let active_ctx = tracing::Span::current().context();
        let span_ref = active_ctx.span();
        let span_context = span_ref.span_context();
        if span_context.is_valid() {
            record.set_trace_context(
                span_context.trace_id(),
                span_context.span_id(),
                Some(span_context.trace_flags()),
            );
        } else if let (Some(tid), Some(sid)) = (visitor.explicit_trace_id, visitor.explicit_span_id)
        {
            record.set_trace_context(tid, sid, Some(TraceFlags::SAMPLED));
        }

        self.logger.emit(record);
    }
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type LogExporterBuildResult =
    Result<Option<(opentelemetry_otlp::LogExporter, Vec<String>)>, BoxError>;

fn build_otlp_log_exporter(config: &OtelConfig) -> LogExporterBuildResult {
    use opentelemetry_otlp::{LogExporter, WithExportConfig, WithHttpConfig};

    let Some(endpoint) = config.resolved_logs_http_endpoint() else {
        return Ok(None);
    };
    let mut warnings = Vec::new();
    if let Some(warning) = crate::otel::unsupported_protocol_warning("logs", &config.protocol) {
        warnings.push(warning);
    }
    let mut exporter_builder = LogExporter::builder()
        .with_http()
        .with_endpoint(endpoint)
        .with_timeout(config.timeout);
    if !config.headers.is_empty() {
        exporter_builder = exporter_builder.with_headers(config.headers_map());
    }
    Ok(Some((exporter_builder.build()?, warnings)))
}

/// Build the OTLP log bridge layer when a base `OTEL_EXPORTER_OTLP_ENDPOINT` is
/// configured. Returns `None` when no base endpoint is set or when using a
/// trace-file-only sink.
pub(crate) fn build_log_layer(
    observability: &ObservabilityConfig,
) -> (Option<OtelLogBridgeLayer>, Vec<String>) {
    use opentelemetry_sdk::Resource;
    use opentelemetry_sdk::logs::log_processor_with_async_runtime::BatchLogProcessor;
    use opentelemetry_sdk::runtime;

    if observability.trace_file.is_some() {
        return (None, Vec::new());
    }
    let config = &observability.otel;
    let (exporter, mut warnings) = match build_otlp_log_exporter(config) {
        Ok(Some(pair)) => pair,
        Ok(None) => return (None, Vec::new()),
        Err(error) => {
            return (
                None,
                vec![format!(
                    "OTLP logger init failed; continuing without log export: {error}"
                )],
            );
        }
    };

    let mut resource_attrs = vec![];
    if let Some(name) = &config.service_name {
        resource_attrs.push(KeyValue::new("service.name", name.clone()));
    }
    if let Some(version) = &config.service_version {
        resource_attrs.push(KeyValue::new("service.version", version.clone()));
    }

    let batch = BatchLogProcessor::builder(exporter, runtime::Tokio).build();
    let provider = SdkLoggerProvider::builder()
        .with_log_processor(batch)
        .with_resource(Resource::builder().with_attributes(resource_attrs).build())
        .build();
    let logger = provider.logger("awaken-observability");
    let _ = LOGGER_PROVIDER.set(provider);
    if !warnings.is_empty() {
        warnings.shrink_to_fit();
    }
    (
        Some(OtelLogBridgeLayer::new(logger, crate::telemetry_clock())),
        warnings,
    )
}

/// Flush and shut down the OTLP log provider with a bounded 3s timeout.
pub(crate) fn shutdown_logs() {
    let Some(provider) = LOGGER_PROVIDER.get().cloned() else {
        return;
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = provider.force_flush();
        let _ = provider.shutdown();
        let _ = tx.send(());
    });
    let _ = rx.recv_timeout(Duration::from_secs(3));
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
    use opentelemetry_sdk::logs::log_processor_with_async_runtime::BatchLogProcessor;
    use opentelemetry_sdk::trace::SdkTracerProvider;
    use prost::Message as _;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use tracing_subscriber::layer::SubscriberExt as _;

    #[test]
    fn otlp_log_bridge_exports_trace_correlated_logs_and_skips_traces_only() {
        let traces_only = OtelConfig::builder()
            .traces_endpoint("http://127.0.0.1:4318/v1/traces")
            .build();
        assert!(
            build_otlp_log_exporter(&traces_only)
                .expect("traces-only config must not error")
                .is_none(),
            "traces_endpoint-only config must not create an OTLP log exporter"
        );

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock otlp log server");
        let addr = listener.local_addr().expect("mock server addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept otlp log request");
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

        let mut config = OtelConfig::builder()
            .endpoint(format!("http://{addr}/collector"))
            .service_name("awaken-log-test")
            .build();
        config.headers = vec![("x-tenant".into(), "obs-log-verify".into())];

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");

        let (expected_trace_id, expected_span_id) = rt.block_on(async {
            let (exporter, _) = build_otlp_log_exporter(&config)
                .expect("build log exporter")
                .expect("exporter present");
            let provider = SdkLoggerProvider::builder()
                .with_log_processor(
                    BatchLogProcessor::builder(exporter, opentelemetry_sdk::runtime::Tokio).build(),
                )
                .build();
            let logger = provider.logger("awaken-log-test");

            let tracer_provider = SdkTracerProvider::builder().build();
            let tracer = tracer_provider.tracer("awaken-log-test");
            let subscriber = tracing_subscriber::registry()
                .with(tracing_opentelemetry::layer().with_tracer(tracer))
                .with(OtelLogBridgeLayer::new(logger, crate::telemetry_clock()));

            let (tid, sid) = tracing::subscriber::with_default(subscriber, || {
                let span = tracing::info_span!("correlated.parent");
                let _enter = span.enter();
                let cx = span.context();
                let span_ref = cx.span();
                let sc = span_ref.span_context();
                let tid = sc.trace_id().to_bytes();
                let sid = sc.span_id().to_bytes();
                tracing::info!(route = "/v1/models", "correlated log event");
                (tid, sid)
            });

            let _ = provider.force_flush();
            let _ = provider.shutdown();
            (tid, sid)
        });

        let raw = server.join().expect("mock server thread");
        let header_end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("http headers")
            + 4;
        let head = String::from_utf8_lossy(&raw[..header_end]);
        assert!(
            head.starts_with("POST /collector/v1/logs HTTP/1.1"),
            "log exporter must target /v1/logs: {head}"
        );
        assert!(
            head.to_ascii_lowercase()
                .contains("x-tenant: obs-log-verify"),
            "configured headers must reach /v1/logs: {head}"
        );

        let decoded = ExportLogsServiceRequest::decode(&raw[header_end..])
            .expect("decode ExportLogsServiceRequest protobuf");
        let records: Vec<_> = decoded
            .resource_logs
            .iter()
            .flat_map(|rl| rl.scope_logs.iter())
            .flat_map(|sl| sl.log_records.iter())
            .collect();
        let matched = records.iter().find(|r| {
            r.body.as_ref().and_then(|b| b.value.as_ref())
                == Some(
                    &opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(
                        "correlated log event".into(),
                    ),
                )
        });
        let record = matched.expect("correlated log event must be exported over OTLP/HTTP");
        assert_eq!(
            record.trace_id.as_slice(),
            expected_trace_id.as_slice(),
            "OTLP log record must carry the active span's exact trace_id"
        );
        assert_eq!(
            record.span_id.as_slice(),
            expected_span_id.as_slice(),
            "OTLP log record must carry the active span's exact span_id"
        );
    }
}
