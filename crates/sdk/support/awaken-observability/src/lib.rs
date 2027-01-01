//! Cross-cutting telemetry infrastructure for the Awaken service binaries.
//!
//! This is **not** a runtime `ext-*`: it plugs into no agent-runtime seam and carries
//! no domain capability. Its whole job is the process-global observability plumbing:
//!
//!   * [`init`] installs the configured filter and text/JSON formatter, plus an
//!     OpenTelemetry layer when the typed deployment policy names a trace sink.
//!     It also installs the W3C `traceparent` propagator so an inbound trace continues
//!     through this process.
//!   * [`trace_http`] is the axum ingress middleware that extracts the inbound
//!     `traceparent` and roots one `http.request` span per request; because the direct
//!     request→inference path is spawn-free, every `#[instrument]` span deeper in the
//!     stack (managed handler → host → runtime → provider → tool) nests under it and is
//!     exported on the same trace.
//!   * [`shutdown`] flushes buffered spans before the process exits.
//!   * [`PiiRedactor`] scrubs free-text PII before captured content reaches a
//!     span attribute or event history.
//!
//! The spans themselves live in the crates they describe (via `#[instrument]`); this
//! crate never emits domain spans, only owns the exporter and propagation wiring.

mod config;
mod exemplars;
mod http;
mod logs;
mod metrics;
mod otel;
mod profiling;
mod propagation;
mod redaction;

pub use config::{
    LogFormat, ObservabilityConfig, OtelConfig, OtelConfigBuilder, OtelProtocol, ProfilingConfig,
    TraceSampler,
};
pub use http::trace_http;
pub use metrics::{
    OtelMetricsRecorder, add_live_hand, init_meters, record_hand_lifecycle,
    record_worker_acp_probe_failure, record_worker_authority_heartbeat,
    record_worker_authority_loss, render_metrics_for_accept, render_openmetrics, render_prometheus,
    set_worker_acp_capabilities_published, set_worker_acp_probe_exhausted,
    set_worker_authority_proof_remaining,
};
pub use otel::init_otlp_tracer;
pub use profiling::{
    DEFAULT_PROFILE_FREQUENCY_HZ, DEFAULT_PROFILE_SECONDS, MAX_PROFILE_FREQUENCY_HZ,
    MAX_PROFILE_SECONDS, MIN_PROFILE_FREQUENCY_HZ, MIN_PROFILE_SECONDS, PPROF_CONTENT_TYPE,
    ProfileCaptureError, capture_cpu_profile_pprof_gz, normalize_profiling_config,
    validate_profile_params,
};
pub use propagation::{current_traceparent, dispatch_span, span_with_remote_parent};
pub use redaction::PiiRedactor;

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, fmt};

/// Process-global telemetry wall clock selected once at the observability
/// bootstrap boundary so OTLP exemplars and log records carry consistent
/// timestamps while sub-components accept an injected [`awaken_time::WallClock`].
pub(crate) fn telemetry_clock() -> std::sync::Arc<dyn awaken_time::WallClock> {
    awaken_time::system_clock()
}

/// Default low-level transport and third-party noise suppression applied unless
/// overridden by the caller's explicit `filter` directives (or `off`).
const DEFAULT_TRANSPORT_NOISE_SUPPRESSION: &str = "h2=warn,hyper=warn,hyper_util=warn,rustls=warn,opentelemetry=warn,fuser=error,sqlx::query=warn,tower_http=warn,pprof=warn";

fn build_env_filter(configured: &str) -> EnvFilter {
    let trimmed = configured.trim();
    if trimmed.eq_ignore_ascii_case("off") {
        return EnvFilter::new("off");
    }
    let combined = if trimmed.is_empty() {
        format!("{DEFAULT_TRANSPORT_NOISE_SUPPRESSION},info")
    } else {
        format!("{DEFAULT_TRANSPORT_NOISE_SUPPRESSION},{trimmed}")
    };
    EnvFilter::try_new(&combined)
        .or_else(|_| EnvFilter::try_new(trimmed))
        .unwrap_or_else(|_| EnvFilter::new("info"))
}

/// Install the process-global tracing subscriber from typed deployment policy.
///
/// Idempotent: a second call (e.g. a test that already installed a subscriber) is
/// ignored rather than panicking. When a trace sink is configured the OpenTelemetry
/// export layer is appended; otherwise the process keeps the fmt-only path.
pub fn init(config: &ObservabilityConfig) {
    let env_filter = build_env_filter(&config.filter);

    // Box the formatter so the JSON/text choice unifies to one layer type.
    let fmt_layer: Box<dyn Layer<_> + Send + Sync> = if config.log_format == LogFormat::Json {
        fmt::layer().json().boxed()
    } else {
        fmt::layer().boxed()
    };

    let subscriber = tracing_subscriber::registry()
        .with(env_filter)
        .with(fmt_layer);

    let (otel_layer, mut startup_warnings) = otel::build_layer(config);
    let (log_layer, log_warnings) = logs::build_log_layer(config);
    startup_warnings.extend(log_warnings);

    subscriber.with(otel_layer).with(log_layer).try_init().ok();

    // Emit any trace-exporter startup warnings AFTER installing the subscriber
    // so protocol downgrades or exporter init failures are never silently dropped.
    for warning in startup_warnings {
        tracing::warn!("{warning}");
    }

    // Install the global meter provider ALWAYS (a Prometheus scrape reader + an OTLP
    // push reader when configured), so `/metrics` works with or without a collector
    // and every instrument is exposed both ways (#2). Best-effort: a meter-init
    // failure must never stop the process.
    if let Err(error) = metrics::init_meters(&config.otel) {
        tracing::warn!(%error, "meter init failed; continuing without metrics");
    }

    profiling::init_continuous_profiling(config);
}

/// Flush and shut down the trace exporter, if one was installed, so buffered spans
/// are delivered before the process exits. A no-op when no exporter was configured.
pub fn shutdown() {
    profiling::shutdown_profiling();
    otel::shutdown();
    logs::shutdown_logs();
    metrics::shutdown_meter();
}

#[cfg(test)]
mod filter_tests {
    use super::build_env_filter;

    #[test]
    fn default_filter_quiets_transport_noise_while_honoring_explicit_overrides() {
        let default_info = build_env_filter("info").to_string();
        assert!(default_info.contains("h2=warn"), "{default_info}");
        assert!(default_info.contains("hyper=warn"), "{default_info}");
        assert!(
            default_info.contains("opentelemetry=warn"),
            "{default_info}"
        );
        assert!(default_info.contains("fuser=error"), "{default_info}");
        assert!(default_info.contains("info"), "{default_info}");

        let explicit_override = build_env_filter("debug,h2=trace").to_string();
        assert!(
            explicit_override.contains("h2=trace"),
            "{explicit_override}"
        );

        let off = build_env_filter("off").to_string();
        assert_eq!(off, "off");
    }
}
