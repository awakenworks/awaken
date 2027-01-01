// @formal surface exclude=observability_adapter
// @formal owner crates/sdk/support/awaken-observability/src/otel.rs
// @formal reason: Configures external trace exporters and a JSON-lines diagnostic sink; failures
// @formal reason: intentionally affect telemetry only and never authorize or mutate a product aggregate.
//! Exporter wiring from typed deployment configuration, with shutdown flushing.
//!
//! Two collector sinks are supported, in priority order:
//!   1. `trace_file` — bounded, asynchronous JSON-line diagnostics. This
//!      is the collector-free sink the e2e trace validator reads back, so span
//!      trees can be asserted without a running OTLP collector.
//!   2. configured OTLP endpoint — standard OTLP/HTTP
//!      export over a Tokio batch span processor (Phoenix / Jaeger / collector).
//!
//! When neither is configured the layer still attaches an export-free
//! `SdkTracerProvider` (zero network/disk I/O, zero background threads) so
//! inbound W3C `traceparent` headers continue across plane boundaries, logs
//! carry non-empty `trace_id`, and outbound clients re-inject `traceparent`.

use std::sync::OnceLock;

use opentelemetry::KeyValue;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::trace::{SdkTracer, SdkTracerProvider};
use tracing_subscriber::registry::LookupSpan;

use crate::config::{ObservabilityConfig, OtelConfig, OtelProtocol, TraceSampler};

/// Kept for the process lifetime so the batch span processor keeps exporting;
/// also the handle [`shutdown`] uses to flush buffered spans on exit.
static PROVIDER: OnceLock<SdkTracerProvider> = OnceLock::new();

/// Build the OpenTelemetry layer plus any startup warnings to emit once the
/// global tracing subscriber is installed. Generic over the subscriber `S` so
/// the concrete layered type is inferred at the call site.
///
/// Always installs a layer: when neither `trace_file` nor an OTLP endpoint is
/// configured (or OTLP init fails), falls back to an export-free local
/// `SdkTracerProvider` so `trace_id` and W3C `traceparent` propagation remain
/// intact across service hops without background export threads or I/O.
pub(crate) fn build_layer<S>(
    observability: &ObservabilityConfig,
) -> (
    Option<tracing_opentelemetry::OpenTelemetryLayer<S, SdkTracer>>,
    Vec<String>,
)
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    // Install the W3C propagator regardless of sink so inbound/outbound context is
    // carried across plane boundaries (ingress → runtime → provider → tool).
    opentelemetry::global::set_text_map_propagator(
        opentelemetry_sdk::propagation::TraceContextPropagator::new(),
    );

    if let Some(path) = &observability.trace_file {
        let exporter = file_exporter::JsonFileSpanExporter::new(path.as_os_str().to_owned());
        let provider = file_exporter::provider(exporter);
        let tracer = provider.tracer("awaken-observability");
        opentelemetry::global::set_tracer_provider(provider.clone());
        let _ = PROVIDER.set(provider);
        return (
            Some(tracing_opentelemetry::layer().with_tracer(tracer)),
            Vec::new(),
        );
    }

    let config = &observability.otel;
    if !config.is_configured() {
        let (provider, tracer) = build_propagation_only_tracer(config);
        opentelemetry::global::set_tracer_provider(provider.clone());
        let _ = PROVIDER.set(provider);
        return (
            Some(tracing_opentelemetry::layer().with_tracer(tracer)),
            Vec::new(),
        );
    }
    let (result, mut warnings) = init_otlp_tracer_inner(config);
    let (provider, tracer) = match result {
        Ok(pair) => pair,
        Err(error) => {
            warnings.push(format!(
                "OTLP tracer init failed; continuing without trace export: {error}"
            ));
            build_propagation_only_tracer(config)
        }
    };
    opentelemetry::global::set_tracer_provider(provider.clone());
    let _ = PROVIDER.set(provider);
    (
        Some(tracing_opentelemetry::layer().with_tracer(tracer)),
        warnings,
    )
}

/// Export-free tracer provider for sinkless deployments: preserves W3C
/// `traceparent` inheritance, log `trace_id` correlation, and outbound
/// propagation with zero exporter I/O or background threads.
fn build_propagation_only_tracer(config: &OtelConfig) -> (SdkTracerProvider, SdkTracer) {
    use opentelemetry_sdk::Resource;

    let mut resource_attrs = vec![];
    if let Some(name) = &config.service_name {
        resource_attrs.push(KeyValue::new("service.name", name.clone()));
    }
    if let Some(version) = &config.service_version {
        resource_attrs.push(KeyValue::new("service.version", version.clone()));
    }
    let provider = SdkTracerProvider::builder()
        .with_sampler(sdk_sampler_for(config.traces_sampler))
        .with_resource(Resource::builder().with_attributes(resource_attrs).build())
        .build();
    let tracer = provider.tracer("awaken-observability");
    (provider, tracer)
}

/// Initialise an OTLP/HTTP tracer from the given configuration. Returns the
/// provider (kept alive by the caller) and a tracer for the subscriber layer.
pub fn init_otlp_tracer(
    config: &OtelConfig,
) -> Result<(SdkTracerProvider, SdkTracer), Box<dyn std::error::Error + Send + Sync>> {
    let (result, warnings) = init_otlp_tracer_inner(config);
    for warning in warnings {
        tracing::warn!("{warning}");
    }
    result
}

pub(crate) fn unsupported_protocol_warning(
    signal: &str,
    protocol: &OtelProtocol,
) -> Option<String> {
    match protocol {
        OtelProtocol::HttpProtobuf => None,
        OtelProtocol::Grpc => Some(format!(
            "OTLP {signal} protocol 'grpc' requested but only http/protobuf is compiled in; \
             exporting {signal} over HTTP/protobuf"
        )),
        OtelProtocol::HttpJson => Some(format!(
            "OTLP {signal} protocol 'http/json' requested but only http/protobuf is compiled in; \
             exporting {signal} over HTTP/protobuf"
        )),
    }
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type OtlpTracerResult = Result<(SdkTracerProvider, SdkTracer), BoxError>;

pub(crate) fn sdk_sampler_for(sampler: TraceSampler) -> opentelemetry_sdk::trace::Sampler {
    use opentelemetry_sdk::trace::Sampler;
    match sampler {
        TraceSampler::AlwaysOn => Sampler::AlwaysOn,
        TraceSampler::AlwaysOff => Sampler::AlwaysOff,
        TraceSampler::TraceIdRatioPpm(ppm) => Sampler::TraceIdRatioBased(
            f64::from(ppm.min(TraceSampler::MAX_PPM)) / f64::from(TraceSampler::MAX_PPM),
        ),
        TraceSampler::ParentBasedAlwaysOn => Sampler::ParentBased(Box::new(Sampler::AlwaysOn)),
        TraceSampler::ParentBasedAlwaysOff => Sampler::ParentBased(Box::new(Sampler::AlwaysOff)),
        TraceSampler::ParentBasedTraceIdRatioPpm(ppm) => {
            Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(
                f64::from(ppm.min(TraceSampler::MAX_PPM)) / f64::from(TraceSampler::MAX_PPM),
            )))
        }
    }
}

fn init_otlp_tracer_inner(config: &OtelConfig) -> (OtlpTracerResult, Vec<String>) {
    use opentelemetry_otlp::{SpanExporter, WithExportConfig, WithHttpConfig};
    use opentelemetry_sdk::Resource;
    use opentelemetry_sdk::runtime;
    use opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor;

    let mut warnings = Vec::new();
    // Only HTTP/protobuf is compiled in (the `http-proto` exporter feature); surface
    // any downgrade so `grpc` or `http/json` misconfigurations are observable.
    if let Some(warning) =
        unsupported_protocol_warning("traces", config.effective_traces_protocol())
    {
        warnings.push(warning);
    }

    let endpoint = match config.resolved_traces_http_endpoint() {
        Some(endpoint) => endpoint,
        None => return (Err("No OTLP endpoint configured".into()), warnings),
    };

    let mut exporter_builder = SpanExporter::builder()
        .with_http()
        .with_endpoint(endpoint)
        .with_timeout(config.timeout);
    if !config.headers.is_empty() {
        exporter_builder = exporter_builder.with_headers(config.headers_map());
    }
    let exporter = match exporter_builder.build() {
        Ok(exporter) => exporter,
        Err(error) => return (Err(Box::new(error)), warnings),
    };

    let mut resource_attrs = vec![];
    if let Some(name) = &config.service_name {
        resource_attrs.push(KeyValue::new("service.name", name.clone()));
    }
    if let Some(version) = &config.service_version {
        resource_attrs.push(KeyValue::new("service.version", version.clone()));
    }

    let batch = BatchSpanProcessor::builder(exporter, runtime::Tokio).build();
    let provider = SdkTracerProvider::builder()
        .with_sampler(sdk_sampler_for(config.traces_sampler))
        .with_span_processor(batch)
        .with_resource(Resource::builder().with_attributes(resource_attrs).build())
        .build();

    let tracer = provider.tracer("awaken-observability");
    (Ok((provider, tracer)), warnings)
}

/// Flush and shut down the exporter, if one was installed, so buffered spans are
/// delivered before the process exits. Like the meter's [`shutdown_meter`], the
/// flush + shutdown run on a detached OS thread with a bounded wait: a stalled OTLP
/// export (e.g. a collector that vanished at teardown) must never hang process
/// exit. Freeing the calling thread also lets the runtime's workers drive the async
/// batch export, so a reachable collector still receives the final spans.
///
/// [`shutdown_meter`]: crate::metrics::shutdown_meter
pub(crate) fn shutdown() {
    let Some(provider) = PROVIDER.get().cloned() else {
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

/// A collector-free `SpanExporter` that appends each finished span to a file as one
/// JSON line (`{name, trace_id, span_id, parent_span_id, attributes}`).
mod file_exporter {
    use std::ffi::OsString;
    use std::fs::OpenOptions;
    use std::io::Write;

    use awaken_sync::LeafLock;

    use opentelemetry::trace::SpanId;
    use opentelemetry_sdk::error::{OTelSdkError, OTelSdkResult};
    use opentelemetry_sdk::trace::{SpanData, SpanExporter};

    const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

    pub(super) fn provider(exporter: impl SpanExporter + 'static) -> super::SdkTracerProvider {
        use opentelemetry_sdk::trace::{BatchConfigBuilder, BatchSpanProcessor};
        let config = BatchConfigBuilder::default()
            .with_max_queue_size(512)
            .with_max_export_batch_size(128)
            .build();
        super::SdkTracerProvider::builder()
            .with_span_processor(
                BatchSpanProcessor::builder(exporter)
                    .with_batch_config(config)
                    .build(),
            )
            .build()
    }

    #[derive(Debug)]
    pub(crate) struct JsonFileSpanExporter {
        path: OsString,
        max_bytes: u64,
        // Serialize concurrent batch writes so JSON lines never interleave.
        lock: LeafLock<()>,
    }

    impl JsonFileSpanExporter {
        pub(crate) fn new(path: OsString) -> Self {
            Self {
                path,
                max_bytes: MAX_FILE_BYTES,
                lock: LeafLock::new(()),
            }
        }

        fn write_batch(&self, batch: &[SpanData]) -> std::io::Result<()> {
            self.write_lines(batch.iter().map(|span| {
                let attrs: serde_json::Map<String, serde_json::Value> = span
                    .attributes
                    .iter()
                    .map(|kv| (kv.key.to_string(), serde_json::Value::String(kv.value.to_string())))
                    .collect();
                let parent = span.parent_span_id;
                let line = serde_json::json!({
                    "name": span.name.as_ref(),
                    "trace_id": format!("{:032x}", u128::from_be_bytes(span.span_context.trace_id().to_bytes())),
                    "span_id": format!("{:016x}", u64::from_be_bytes(span.span_context.span_id().to_bytes())),
                    "parent_span_id": if parent == SpanId::INVALID {
                        serde_json::Value::Null
                    } else {
                        serde_json::Value::String(format!("{:016x}", u64::from_be_bytes(parent.to_bytes())))
                    },
                    "attributes": attrs,
                });
                let mut bytes = serde_json::to_vec(&line)?;
                bytes.push(b'\n');
                Ok(bytes)
            }))
        }

        fn write_lines(
            &self,
            lines: impl IntoIterator<Item = std::io::Result<Vec<u8>>>,
        ) -> std::io::Result<()> {
            let _guard = self.lock.lock();
            let mut rollover = self.path.clone();
            rollover.push(".1");
            // An older append-only sink may already exceed the new retention
            // budget. Retain no oversized diagnostic file across this upgrade.
            match std::fs::metadata(&rollover) {
                Ok(metadata) if metadata.len() > self.max_bytes => std::fs::remove_file(&rollover)?,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            let mut size = file.metadata()?.len();
            if size > self.max_bytes {
                // Windows append-only access cannot truncate. Keep append
                // semantics for the writer and use a short-lived write handle
                // for legacy cleanup under the same exporter mutex.
                OpenOptions::new()
                    .write(true)
                    .open(&self.path)?
                    .set_len(0)?;
                size = 0;
            }
            for line in lines {
                let line = line?;
                let length = u64::try_from(line.len()).map_err(std::io::Error::other)?;
                if length > self.max_bytes {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "trace record exceeds file retention budget",
                    ));
                }
                if size > self.max_bytes - length {
                    file.flush()?;
                    drop(file);
                    match std::fs::remove_file(&rollover) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                    }
                    std::fs::rename(&self.path, &rollover)?;
                    file = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&self.path)?;
                    size = 0;
                }
                file.write_all(&line)?;
                size += length;
            }
            file.flush()
        }
    }

    impl SpanExporter for JsonFileSpanExporter {
        fn export(
            &self,
            batch: Vec<SpanData>,
        ) -> impl std::future::Future<Output = OTelSdkResult> + Send {
            let result = self
                .write_batch(&batch)
                .map_err(|e| OTelSdkError::InternalFailure(e.to_string()));
            async move { result }
        }
    }

    #[cfg(test)]
    mod retention_tests {
        use super::*;

        fn fixture() -> (std::path::PathBuf, JsonFileSpanExporter) {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "awaken-trace-retention-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            let mut exporter = JsonFileSpanExporter::new(path.join("trace.jsonl").into_os_string());
            exporter.max_bytes = 8;
            (path, exporter)
        }

        #[test]
        fn capacity_decision_table_keeps_two_bounded_whole_line_files() {
            // Causes: current size S, record size R including newline, cap B.
            // R<=B and S+R<=B -> append; R<=B and S+R>B -> replace one rollover;
            // S>B -> discard legacy excess; R>B -> error with no record write.
            // Boundary rows use exactly B, B+1 and multiple rotations. Each
            // retained line must remain valid JSON, never a truncated record.
            let (dir, exporter) = fixture();
            let write = |value: &str| exporter.write_lines([Ok(value.as_bytes().to_vec())]);
            write("0\n").unwrap();
            write("1\n2\n3\n").unwrap();
            assert_eq!(
                std::fs::read_to_string(&exporter.path).unwrap(),
                "0\n1\n2\n3\n",
                "exact cap appends"
            );
            write("4\n").unwrap();
            assert_eq!(
                std::fs::read_to_string(dir.join("trace.jsonl.1")).unwrap(),
                "0\n1\n2\n3\n"
            );
            write("5\n6\n7\n").unwrap();
            write("8\n").unwrap();
            assert_eq!(
                std::fs::read_to_string(dir.join("trace.jsonl.1")).unwrap(),
                "4\n5\n6\n7\n",
                "one prior file replaces older rollover"
            );
            let before = std::fs::read(&exporter.path).unwrap();
            assert_eq!(
                write("12345678\n").unwrap_err().kind(),
                std::io::ErrorKind::InvalidData
            );
            assert_eq!(std::fs::read(&exporter.path).unwrap(), before);
            for path in [&exporter.path, &dir.join("trace.jsonl.1").into_os_string()] {
                let contents = std::fs::read_to_string(path).unwrap();
                assert!(contents.len() <= 8);
                for line in contents.lines() {
                    serde_json::from_str::<serde_json::Value>(line).unwrap();
                }
            }
            std::fs::write(&exporter.path, "0123456789").unwrap();
            std::fs::write(dir.join("trace.jsonl.1"), "0123456789").unwrap();
            write("9\n").unwrap();
            assert_eq!(std::fs::read_to_string(&exporter.path).unwrap(), "9\n");
            assert!(
                !dir.join("trace.jsonl.1").exists(),
                "legacy excess cannot remain in rollover"
            );
            std::fs::remove_dir_all(dir).unwrap();
        }

        #[test]
        fn legacy_cleanup_preserves_bounded_rollover_and_rotates_exact_capacity() {
            // C1 current file exceeds B / equals B; C2 rollover absent / within
            // B / exceeds B. Six rows cross C1/C2. Legacy current resets before
            // append and retains only a bounded prior file; exact capacity
            // rotates its complete lines into that same prior slot. A new
            // record always appends as one complete JSON line on both OSes.
            for current in ["0\n1\n2\n3\n4\n", "0\n1\n2\n3\n"] {
                for prior in [None, Some("7\n"), Some("0\n1\n2\n3\n4\n")] {
                    let (dir, exporter) = fixture();
                    let rollover = dir.join("trace.jsonl.1");
                    std::fs::write(&exporter.path, current).unwrap();
                    if let Some(prior) = prior {
                        std::fs::write(&rollover, prior).unwrap();
                    }
                    exporter.write_lines([Ok(b"9\n".to_vec())]).unwrap();
                    assert_eq!(std::fs::read_to_string(&exporter.path).unwrap(), "9\n");
                    let expected = if current.len() == 8 {
                        Some(current)
                    } else {
                        prior.filter(|value| value.len() <= 8)
                    };
                    assert_eq!(std::fs::read_to_string(&rollover).ok().as_deref(), expected);
                    std::fs::remove_dir_all(dir).unwrap();
                }
            }
        }

        #[test]
        fn missing_parent_returns_export_failure_without_creating_storage() {
            // Missing parent -> I/O error; diagnostics never provision another
            // directory or invent successful persistence after this failure.
            let (dir, mut exporter) = fixture();
            exporter.path = dir.join("absent/trace.jsonl").into_os_string();
            assert_eq!(
                exporter
                    .write_lines([Ok(b"0\n".to_vec())])
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::NotFound
            );
            assert!(!dir.join("absent").exists());
            std::fs::remove_dir_all(dir).unwrap();
        }

        #[test]
        fn concurrent_rotation_retains_complete_lines_within_the_same_budget() {
            // Concurrent writers + repeated rollover -> the existing exporter
            // mutex serializes rename/write. The retained tail may drop older
            // records, but neither file can grow or contain a partial JSON line.
            let (dir, exporter) = fixture();
            let exporter = std::sync::Arc::new(exporter);
            let writers = (0..4)
                .map(|value| {
                    let exporter = exporter.clone();
                    std::thread::spawn(move || {
                        for _ in 0..50 {
                            exporter
                                .write_lines([Ok(format!("{value}\n").into_bytes())])
                                .unwrap();
                        }
                    })
                })
                .collect::<Vec<_>>();
            for writer in writers {
                writer.join().unwrap();
            }
            for path in [dir.join("trace.jsonl"), dir.join("trace.jsonl.1")] {
                let bytes = std::fs::read(&path).unwrap();
                assert!(bytes.len() <= 8);
                assert_eq!(bytes.last(), Some(&b'\n'));
                for line in String::from_utf8(bytes).unwrap().lines() {
                    let value: u8 = serde_json::from_str(line).unwrap();
                    assert!(value < 4);
                }
            }
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}

#[cfg(test)]
mod file_sink_tests {
    use super::file_exporter::JsonFileSpanExporter;
    use opentelemetry::trace::TracerProvider as _;
    use tracing_subscriber::Registry;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn blocked_export_does_not_block_the_business_span_end() {
        use opentelemetry::trace::{Span as _, Tracer as _};
        use opentelemetry_sdk::trace::{SpanData, SpanExporter};
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        use std::time::Duration;

        // Causes: production SDK processor selected + first export blocked.
        // Effect: a second request's span can end before the export is released.
        // Channels establish that exact ordering; bounded receives prevent a
        // regressed synchronous exporter from hanging the suite. Release/join
        // happen before the assertion, including the negative control path.
        #[derive(Debug)]
        struct GatedExporter {
            first: AtomicBool,
            started: mpsc::SyncSender<()>,
            release: Mutex<mpsc::Receiver<()>>,
        }
        impl SpanExporter for GatedExporter {
            fn export(
                &self,
                _: Vec<SpanData>,
            ) -> impl std::future::Future<Output = opentelemetry_sdk::error::OTelSdkResult> + Send
            {
                if self.first.swap(false, Ordering::SeqCst) {
                    self.started.send(()).unwrap();
                    self.release.lock().unwrap().recv().unwrap();
                }
                async { Ok(()) }
            }
        }
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let provider = super::file_exporter::provider(GatedExporter {
            first: AtomicBool::new(true),
            started: started_tx,
            release: Mutex::new(release_rx),
        });
        let first = std::thread::spawn({
            let provider = provider.clone();
            move || {
                provider.tracer("file-sink-test").start("first").end();
                provider.force_flush().unwrap();
            }
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let (finished_tx, finished_rx) = mpsc::sync_channel(1);
        let second = std::thread::spawn({
            let tracer = provider.tracer("file-sink-test");
            move || {
                tracer.start("second").end();
                finished_tx.send(()).unwrap();
            }
        });
        let finished_before_release = finished_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        release_tx.send(()).unwrap();
        first.join().unwrap();
        second.join().unwrap();
        provider.shutdown().unwrap();
        assert!(
            finished_before_release,
            "a diagnostic file stall cannot delay a business span end"
        );
    }

    /// The configured trace-file sink is the collector-free contract the e2e trace
    /// validator reads back: each finished span appended as ONE JSON line with a
    /// fixed shape. This drives a real span through the exporter (exactly as
    /// `build_layer` wires it, minus the env/global install) and asserts the emitted
    /// line's fields round-trip through the production batch processor and explicit flush.
    #[test]
    fn exported_span_round_trips_as_one_json_line() {
        // Unique temp path (no `tempfile` dev-dep); cleaned up at the end.
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "awaken-obs-trace-{}-{}.jsonl",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        let provider = super::file_exporter::provider(JsonFileSpanExporter::new(
            path.clone().into_os_string(),
        ));
        let tracer = provider.tracer("awaken-observability-file-sink-test");
        let subscriber =
            Registry::default().with(tracing_opentelemetry::layer().with_tracer(tracer));

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("file.sink.span", sink.attr = "banana");
            span.in_scope(|| {});
        });
        provider
            .force_flush()
            .expect("flush the span to the file sink");

        let contents = std::fs::read_to_string(&path).expect("the sink file was written");
        let _ = std::fs::remove_file(&path);

        // Exactly one non-empty JSON line for the one finished span.
        let lines: Vec<&str> = contents.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines.len(), 1, "one span → one line: {contents:?}");

        let value: serde_json::Value =
            serde_json::from_str(lines[0]).expect("the line is valid JSON");
        let obj = value.as_object().expect("the line is a JSON object");

        // Field shape the validator keys on.
        assert_eq!(
            obj.get("name").and_then(|v| v.as_str()),
            Some("file.sink.span"),
            "name round-trips: {value}"
        );
        let trace_id = obj
            .get("trace_id")
            .and_then(|v| v.as_str())
            .expect("trace_id");
        assert_eq!(trace_id.len(), 32, "trace_id is 32 hex: {value}");
        assert!(
            trace_id.chars().all(|c| c.is_ascii_hexdigit()) && trace_id != "0".repeat(32),
            "trace_id is a valid non-zero hex id: {value}"
        );
        let span_id = obj
            .get("span_id")
            .and_then(|v| v.as_str())
            .expect("span_id");
        assert_eq!(span_id.len(), 16, "span_id is 16 hex: {value}");
        assert!(
            span_id.chars().all(|c| c.is_ascii_hexdigit()) && span_id != "0".repeat(16),
            "span_id is a valid non-zero hex id: {value}"
        );
        // A root span has an explicit null parent (not a missing key).
        assert!(
            obj.contains_key("parent_span_id") && obj["parent_span_id"].is_null(),
            "a root span carries an explicit null parent_span_id: {value}"
        );
        // Attributes round-trip as a string map.
        let attrs = obj
            .get("attributes")
            .and_then(|v| v.as_object())
            .expect("attributes is a JSON object");
        assert_eq!(
            attrs.get("sink.attr").and_then(|v| v.as_str()),
            Some("banana"),
            "the span attribute round-trips through the file line: {value}"
        );
    }

    #[test]
    fn unsupported_protocol_warns_for_grpc_and_http_json_only() {
        use crate::config::OtelProtocol;
        assert!(
            super::unsupported_protocol_warning("traces", &OtelProtocol::HttpProtobuf).is_none()
        );
        let grpc = super::unsupported_protocol_warning("traces", &OtelProtocol::Grpc)
            .expect("grpc downgrade warning");
        assert!(grpc.contains("grpc"), "{grpc}");
        let json = super::unsupported_protocol_warning("metrics", &OtelProtocol::HttpJson)
            .expect("http/json downgrade warning");
        assert!(json.contains("http/json"), "{json}");
    }

    #[test]
    fn otlp_http_tracer_posts_to_v1_traces_with_configured_headers() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;
        use std::time::Duration;

        use opentelemetry::trace::Span as _;
        use opentelemetry::trace::Tracer as _;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback collector");
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::sync_channel::<String>(1);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept otlp trace request");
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
        let mut config = crate::config::OtelConfig::builder()
            .endpoint(format!("http://{addr}"))
            .service_name("awaken-otlp-test")
            .build();
        config.headers = vec![("x-awaken-auth".to_owned(), "token-123".to_owned())];
        config.timeout = Duration::from_secs(2);

        let (provider, tracer) =
            rt.block_on(async { super::init_otlp_tracer(&config).expect("init otlp tracer") });
        tracer.start("otlp.wire.check").end();
        let _ = provider.force_flush();
        let _ = provider.shutdown();
        drop(rt);

        let request = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("collector received trace POST");
        server.join().unwrap();

        let first_line = request.lines().next().unwrap_or_default();
        assert!(
            first_line.starts_with("POST /v1/traces "),
            "base endpoint must append /v1/traces: {first_line:?}"
        );
        let lower = request.to_ascii_lowercase();
        assert!(
            lower.contains("x-awaken-auth: token-123"),
            "configured OTLP headers must be sent on the wire: {request:?}"
        );
    }

    #[test]
    fn head_based_ratio_sampler_cuts_high_qps_span_volume_and_always_off_drops_all() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use opentelemetry::trace::{Span as _, Tracer as _, TracerProvider as _};
        use opentelemetry_sdk::error::OTelSdkResult;
        use opentelemetry_sdk::trace::{SdkTracerProvider, SpanData, SpanExporter};

        #[derive(Clone, Debug, Default)]
        struct CountingSpanExporter(Arc<AtomicUsize>);

        impl SpanExporter for CountingSpanExporter {
            fn export(
                &self,
                batch: Vec<SpanData>,
            ) -> impl std::future::Future<Output = OTelSdkResult> + Send {
                self.0.fetch_add(batch.len(), Ordering::SeqCst);
                std::future::ready(Ok(()))
            }
        }

        let run_burst = |sampler: crate::config::TraceSampler| -> usize {
            let exporter = CountingSpanExporter::default();
            let provider = SdkTracerProvider::builder()
                .with_sampler(super::sdk_sampler_for(sampler))
                .with_simple_exporter(exporter.clone())
                .build();
            let tracer = provider.tracer("sampler-burst-test");
            for i in 0..400_u32 {
                let mut span = tracer.start(format!("req.{i}"));
                span.end();
            }
            let _ = provider.force_flush();
            let count = exporter.0.load(Ordering::SeqCst);
            let _ = provider.shutdown();
            count
        };

        assert_eq!(run_burst(crate::config::TraceSampler::AlwaysOn), 400);
        assert_eq!(run_burst(crate::config::TraceSampler::AlwaysOff), 0);
        assert_eq!(
            run_burst(crate::config::TraceSampler::ParentBasedAlwaysOff),
            0
        );
        let sampled_5pct = run_burst(crate::config::TraceSampler::parent_based_ratio(0.05));
        assert!(
            sampled_5pct > 0 && sampled_5pct < 80,
            "5% head-based ratio sampler must drastically cut 400-span burst volume, got {sampled_5pct}"
        );
    }

    #[test]
    fn unconfigured_otel_still_propagates_inbound_traceparent_and_populates_trace_id() {
        use opentelemetry::trace::TraceContextExt as _;
        use tracing_opentelemetry::OpenTelemetrySpanExt as _;
        use tracing_subscriber::layer::SubscriberExt as _;

        opentelemetry::global::set_text_map_propagator(
            opentelemetry_sdk::propagation::TraceContextPropagator::new(),
        );
        let cfg = crate::config::OtelConfig::default();
        assert!(!cfg.is_configured());
        let (provider, tracer) = super::build_propagation_only_tracer(&cfg);
        let subscriber =
            tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(tracer));

        let inbound_trace_id = "0af7651916cd43dd8448eb211c80319c";
        let inbound_tp = format!("00-{inbound_trace_id}-b7ad6b7169203331-01");

        let (inherited_tid, outbound_tp, root_tid) =
            tracing::subscriber::with_default(subscriber, || {
                let child = crate::propagation::dispatch_span(Some(&inbound_tp));
                let (tid, out_tp) = child.in_scope(|| {
                    let cx = tracing::Span::current().context();
                    let tid = cx.span().span_context().trace_id().to_string();
                    (tid, crate::propagation::current_traceparent())
                });
                let fresh = tracing::info_span!("fresh.root");
                let fresh_tid = fresh.in_scope(|| {
                    let cx = tracing::Span::current().context();
                    cx.span().span_context().trace_id().to_string()
                });
                (tid, out_tp, fresh_tid)
            });
        let _ = provider.shutdown();

        assert_eq!(inherited_tid, inbound_trace_id);
        let outbound =
            outbound_tp.expect("outbound traceparent must be populated without OTLP sink");
        assert!(
            outbound.starts_with(&format!("00-{inbound_trace_id}-")),
            "outbound traceparent must preserve inbound trace_id: {outbound}"
        );
        assert_ne!(root_tid, "00000000000000000000000000000000");
        assert_eq!(root_tid.len(), 32);
    }
}
