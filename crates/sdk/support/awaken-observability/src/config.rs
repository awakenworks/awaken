//! Typed process observability configuration.

use std::convert::Infallible;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

/// Log rendering selected by deployment configuration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LogFormat {
    #[default]
    Text,
    Json,
}

/// Complete process-global observability policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservabilityConfig {
    pub filter: String,
    pub log_format: LogFormat,
    pub trace_file: Option<PathBuf>,
    pub otel: OtelConfig,
    pub profiling: ProfilingConfig,
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            filter: "info".to_owned(),
            log_format: LogFormat::Text,
            trace_file: None,
            otel: OtelConfig::default(),
            profiling: ProfilingConfig::default(),
        }
    }
}

/// Typed continuous CPU profiling configuration.
///
/// Pull scraping (`GET /debug/pprof/profile` on the dedicated internal admin
/// port) is always available on Unix; setting `pyroscope_url` additionally
/// starts a background continuous push loop to `{pyroscope_url}/ingest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfilingConfig {
    /// Pyroscope/Parca-compatible continuous profiling push base URL.
    pub pyroscope_url: Option<String>,
    /// Application name for pushed profiles (defaults to `otel.service_name` or `"awaken"`).
    pub application_name: Option<String>,
    /// Continuous sampling window duration (clamped to `1..=60` seconds; default 15 s).
    pub push_interval: Duration,
    /// CPU sampling frequency in Hz (clamped to `10..=1000` Hz; default 99 Hz).
    pub frequency_hz: u32,
    /// Extra static label pairs attached to pushed profiles.
    pub tags: Vec<(String, String)>,
}

impl Default for ProfilingConfig {
    fn default() -> Self {
        Self {
            pyroscope_url: None,
            application_name: None,
            push_interval: Duration::from_secs(15),
            frequency_hz: 99,
            tags: Vec::new(),
        }
    }
}

/// Protocol used by the OTLP exporter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum OtelProtocol {
    Grpc,
    #[default]
    HttpProtobuf,
    HttpJson,
}

impl FromStr for OtelProtocol {
    type Err = Infallible;

    /// Parse a protocol string per the OTel spec. Recognised: `grpc`,
    /// `http/protobuf`, `http/json`; anything else falls back to the default.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s.trim().to_lowercase().as_str() {
            "grpc" => Self::Grpc,
            "http/protobuf" => Self::HttpProtobuf,
            "http/json" => Self::HttpJson,
            _ => Self::default(),
        })
    }
}

/// Head-based OpenTelemetry trace sampling policy (`OTEL_TRACES_SAMPLER` + `OTEL_TRACES_SAMPLER_ARG`).
///
/// Ratio variants store parts-per-million (`0..=1_000_000`) so `OtelConfig` retains `Eq`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TraceSampler {
    /// Sample every span (`always_on`).
    AlwaysOn,
    /// Drop every span (`always_off`).
    AlwaysOff,
    /// Deterministic TraceId ratio sampling (`traceidratio`, `0..=1_000_000` ppm).
    TraceIdRatioPpm(u32),
    /// Respect parent sampling decision; sample root spans unconditionally (`parentbased_always_on`).
    #[default]
    ParentBasedAlwaysOn,
    /// Respect parent sampling decision; drop root spans (`parentbased_always_off`).
    ParentBasedAlwaysOff,
    /// Respect parent sampling decision; sample root spans by ratio (`parentbased_traceidratio`).
    ParentBasedTraceIdRatioPpm(u32),
}

impl TraceSampler {
    pub const MAX_PPM: u32 = 1_000_000;

    /// Construct a `parentbased_traceidratio` sampler from a `0.0..=1.0` ratio (clamped).
    #[must_use]
    pub fn parent_based_ratio(ratio: f64) -> Self {
        Self::ParentBasedTraceIdRatioPpm(ratio_to_ppm(ratio))
    }

    /// Construct a `traceidratio` sampler from a `0.0..=1.0` ratio (clamped).
    #[must_use]
    pub fn ratio(ratio: f64) -> Self {
        Self::TraceIdRatioPpm(ratio_to_ppm(ratio))
    }

    /// Parse standard OTel `OTEL_TRACES_SAMPLER` and `OTEL_TRACES_SAMPLER_ARG` values.
    ///
    /// Invalid sampler names or out-of-range ratios return a diagnostic warning and
    /// fall back to `ParentBasedAlwaysOn` rather than aborting process startup.
    #[must_use]
    pub fn from_spec(sampler: Option<&str>, arg: Option<&str>) -> (Self, Option<String>) {
        let Some(raw) = sampler.map(str::trim).filter(|s| !s.is_empty()) else {
            return (Self::default(), None);
        };
        let normalized = raw.to_ascii_lowercase();
        match normalized.as_str() {
            "always_on" => (Self::AlwaysOn, None),
            "always_off" => (Self::AlwaysOff, None),
            "parentbased_always_on" => (Self::ParentBasedAlwaysOn, None),
            "parentbased_always_off" => (Self::ParentBasedAlwaysOff, None),
            "traceidratio" | "parentbased_traceidratio" => {
                let parsed = arg
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|v| v.is_finite() && (0.0..=1.0).contains(v));
                match parsed {
                    Some(ratio) => {
                        let ppm = ratio_to_ppm(ratio);
                        if normalized == "traceidratio" {
                            (Self::TraceIdRatioPpm(ppm), None)
                        } else {
                            (Self::ParentBasedTraceIdRatioPpm(ppm), None)
                        }
                    }
                    None => (
                        Self::default(),
                        Some(format!(
                            "invalid OTEL_TRACES_SAMPLER_ARG {:?} for sampler '{raw}'; expected finite ratio in [0.0, 1.0]; falling back to parentbased_always_on",
                            arg
                        )),
                    ),
                }
            }
            _ => (
                Self::default(),
                Some(format!(
                    "unrecognized OTEL_TRACES_SAMPLER '{raw}'; falling back to parentbased_always_on"
                )),
            ),
        }
    }

    /// Ratio in `[0.0, 1.0]` for ratio-based variants.
    #[must_use]
    pub fn ratio_f64(self) -> Option<f64> {
        match self {
            Self::TraceIdRatioPpm(ppm) | Self::ParentBasedTraceIdRatioPpm(ppm) => {
                Some(f64::from(ppm.min(Self::MAX_PPM)) / f64::from(Self::MAX_PPM))
            }
            _ => None,
        }
    }
}

fn ratio_to_ppm(ratio: f64) -> u32 {
    if !ratio.is_finite() || ratio <= 0.0 {
        return 0;
    }
    if ratio >= 1.0 {
        return TraceSampler::MAX_PPM;
    }
    (ratio * f64::from(TraceSampler::MAX_PPM)).round() as u32
}

/// Typed OTLP exporter configuration supplied by the process composition root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtelConfig {
    /// Base OTLP endpoint (`OTEL_EXPORTER_OTLP_ENDPOINT`).
    pub endpoint: Option<String>,
    /// Signal-specific traces endpoint (`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`).
    pub traces_endpoint: Option<String>,
    /// Base OTLP protocol (`OTEL_EXPORTER_OTLP_PROTOCOL`).
    pub protocol: OtelProtocol,
    /// Signal-specific traces protocol (`OTEL_EXPORTER_OTLP_TRACES_PROTOCOL`).
    pub traces_protocol: Option<OtelProtocol>,
    /// Head-based trace sampler (`OTEL_TRACES_SAMPLER` + `OTEL_TRACES_SAMPLER_ARG`).
    pub traces_sampler: TraceSampler,
    /// Extra headers sent with every request (`OTEL_EXPORTER_OTLP_HEADERS`).
    pub headers: Vec<(String, String)>,
    /// Export timeout (`OTEL_EXPORTER_OTLP_TIMEOUT`, default 10 s).
    pub timeout: Duration,
    /// Logical service name (`OTEL_SERVICE_NAME`).
    pub service_name: Option<String>,
    /// Service version (`OTEL_SERVICE_VERSION`).
    pub service_version: Option<String>,
    /// Periodic metric push interval.
    pub metric_export_interval: Duration,
}

impl Default for OtelConfig {
    fn default() -> Self {
        Self {
            endpoint: None,
            traces_endpoint: None,
            protocol: OtelProtocol::default(),
            traces_protocol: None,
            traces_sampler: TraceSampler::default(),
            headers: Vec::new(),
            timeout: Duration::from_secs(10),
            service_name: None,
            service_version: None,
            metric_export_interval: Duration::from_secs(60),
        }
    }
}

impl OtelConfig {
    /// Create a builder for programmatic construction.
    pub fn builder() -> OtelConfigBuilder {
        OtelConfigBuilder::default()
    }

    /// Returns `true` when at least one endpoint is configured.
    pub fn is_configured(&self) -> bool {
        self.endpoint.is_some() || self.traces_endpoint.is_some()
    }

    /// Resolve the effective traces endpoint (signal-specific wins over base).
    pub fn effective_traces_endpoint(&self) -> Option<&str> {
        self.traces_endpoint.as_deref().or(self.endpoint.as_deref())
    }

    /// Resolve the effective traces protocol (signal-specific wins over base).
    pub fn effective_traces_protocol(&self) -> &OtelProtocol {
        self.traces_protocol.as_ref().unwrap_or(&self.protocol)
    }

    /// Resolve the full OTLP/HTTP traces endpoint URL.
    ///
    /// Per the OTel OTLP/HTTP specification:
    /// - A signal-specific `traces_endpoint` is used verbatim.
    /// - A base `endpoint` has `/v1/traces` appended (preserving any path prefix).
    pub(crate) fn resolved_traces_http_endpoint(&self) -> Option<String> {
        if let Some(traces) = self
            .traces_endpoint
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Some(traces.to_owned());
        }
        self.endpoint
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|base| join_otlp_signal_path(base, "/v1/traces"))
    }

    /// Resolve the full OTLP/HTTP metrics endpoint URL.
    ///
    /// Only the base `endpoint` activates OTLP metric push (appending `/v1/metrics`).
    /// A signal-specific `traces_endpoint` must never receive metric payloads.
    pub(crate) fn resolved_metrics_http_endpoint(&self) -> Option<String> {
        self.endpoint
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|base| join_otlp_signal_path(base, "/v1/metrics"))
    }

    /// Resolve the full OTLP/HTTP logs endpoint URL.
    ///
    /// Only the base `endpoint` activates OTLP log export (appending `/v1/logs`).
    /// A signal-specific `traces_endpoint` must never receive log payloads.
    pub(crate) fn resolved_logs_http_endpoint(&self) -> Option<String> {
        self.endpoint
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|base| join_otlp_signal_path(base, "/v1/logs"))
    }

    /// Extra headers formatted for `opentelemetry_otlp::WithHttpConfig::with_headers`.
    pub(crate) fn headers_map(&self) -> std::collections::HashMap<String, String> {
        self.headers.iter().cloned().collect()
    }
}

fn join_otlp_signal_path(base: &str, signal_path: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    format!("{trimmed}{signal_path}")
}

/// Builder for [`OtelConfig`] (used by tests and programmatic callers, since the
/// environment cannot be mutated under `unsafe_code = "forbid"`).
#[derive(Debug, Default)]
pub struct OtelConfigBuilder {
    endpoint: Option<String>,
    traces_endpoint: Option<String>,
    protocol: Option<OtelProtocol>,
    traces_protocol: Option<OtelProtocol>,
    traces_sampler: Option<TraceSampler>,
    headers: Vec<(String, String)>,
    timeout: Option<Duration>,
    service_name: Option<String>,
    service_version: Option<String>,
}

impl OtelConfigBuilder {
    pub fn endpoint(mut self, e: impl Into<String>) -> Self {
        self.endpoint = Some(e.into());
        self
    }

    pub fn traces_endpoint(mut self, e: impl Into<String>) -> Self {
        self.traces_endpoint = Some(e.into());
        self
    }

    pub fn protocol(mut self, p: OtelProtocol) -> Self {
        self.protocol = Some(p);
        self
    }

    pub fn traces_sampler(mut self, s: TraceSampler) -> Self {
        self.traces_sampler = Some(s);
        self
    }

    pub fn service_name(mut self, n: impl Into<String>) -> Self {
        self.service_name = Some(n.into());
        self
    }

    pub fn service_version(mut self, v: impl Into<String>) -> Self {
        self.service_version = Some(v.into());
        self
    }

    pub fn build(self) -> OtelConfig {
        OtelConfig {
            endpoint: self.endpoint,
            traces_endpoint: self.traces_endpoint,
            protocol: self.protocol.unwrap_or_default(),
            traces_protocol: self.traces_protocol,
            traces_sampler: self.traces_sampler.unwrap_or_default(),
            headers: self.headers,
            timeout: self.timeout.unwrap_or(Duration::from_secs(10)),
            service_name: self.service_name,
            service_version: self.service_version,
            metric_export_interval: Duration::from_secs(60),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_parses_spec_values_and_defaults() {
        assert_eq!("grpc".parse::<OtelProtocol>().unwrap(), OtelProtocol::Grpc);
        assert_eq!(
            "http/protobuf".parse::<OtelProtocol>().unwrap(),
            OtelProtocol::HttpProtobuf
        );
        assert_eq!(
            "http/json".parse::<OtelProtocol>().unwrap(),
            OtelProtocol::HttpJson
        );
        assert_eq!(
            "nonsense".parse::<OtelProtocol>().unwrap(),
            OtelProtocol::HttpProtobuf
        );
    }

    #[test]
    fn protocol_parse_is_case_insensitive_and_trims_surrounding_whitespace() {
        // The OTel spec values arrive from env vars that may carry casing/whitespace.
        assert_eq!("GRPC".parse::<OtelProtocol>().unwrap(), OtelProtocol::Grpc);
        assert_eq!(
            "  http/json  ".parse::<OtelProtocol>().unwrap(),
            OtelProtocol::HttpJson
        );
        assert_eq!(
            "Http/Protobuf".parse::<OtelProtocol>().unwrap(),
            OtelProtocol::HttpProtobuf
        );
        // Empty / whitespace-only fall back to the default rather than erroring.
        assert_eq!("".parse::<OtelProtocol>().unwrap(), OtelProtocol::default());
        assert_eq!(
            "   ".parse::<OtelProtocol>().unwrap(),
            OtelProtocol::default()
        );
    }

    #[test]
    fn effective_traces_protocol_prefers_signal_specific_over_base() {
        // The builder has no `traces_protocol` setter, so construct directly (all
        // fields are pub); the signal-specific protocol must win over the base one.
        let cfg = OtelConfig {
            protocol: OtelProtocol::HttpJson,
            traces_protocol: Some(OtelProtocol::Grpc),
            ..OtelConfig::default()
        };
        assert_eq!(cfg.effective_traces_protocol(), &OtelProtocol::Grpc);
    }

    #[test]
    fn effective_traces_endpoint_is_none_when_unconfigured() {
        let cfg = OtelConfig::default();
        assert_eq!(cfg.effective_traces_endpoint(), None);
        assert!(!cfg.is_configured());
    }

    #[test]
    fn traces_endpoint_and_protocol_prefer_signal_specific() {
        let cfg = OtelConfig::builder()
            .endpoint("http://base:4318")
            .traces_endpoint("http://traces:4318/v1/traces")
            .build();
        assert!(cfg.is_configured());
        assert_eq!(
            cfg.effective_traces_endpoint(),
            Some("http://traces:4318/v1/traces")
        );

        let base_only = OtelConfig::builder().endpoint("http://base:4318").build();
        assert_eq!(
            base_only.effective_traces_endpoint(),
            Some("http://base:4318")
        );
        assert_eq!(
            base_only.effective_traces_protocol(),
            &OtelProtocol::HttpProtobuf
        );

        assert!(!OtelConfig::default().is_configured());
    }

    #[test]
    fn trace_sampler_spec_decision_table_covers_all_modes_and_invalid_fallbacks() {
        assert_eq!(
            TraceSampler::from_spec(None, None),
            (TraceSampler::ParentBasedAlwaysOn, None)
        );
        assert_eq!(
            TraceSampler::from_spec(Some("always_on"), None),
            (TraceSampler::AlwaysOn, None)
        );
        assert_eq!(
            TraceSampler::from_spec(Some("ALWAYS_OFF"), None),
            (TraceSampler::AlwaysOff, None)
        );
        assert_eq!(
            TraceSampler::from_spec(Some("parentbased_always_off"), None),
            (TraceSampler::ParentBasedAlwaysOff, None)
        );
        assert_eq!(
            TraceSampler::from_spec(Some("traceidratio"), Some("0.05")),
            (TraceSampler::TraceIdRatioPpm(50_000), None)
        );
        assert_eq!(
            TraceSampler::from_spec(Some("parentbased_traceidratio"), Some("0.0")),
            (TraceSampler::ParentBasedTraceIdRatioPpm(0), None)
        );
        assert_eq!(
            TraceSampler::from_spec(Some("parentbased_traceidratio"), Some("1.0")),
            (TraceSampler::ParentBasedTraceIdRatioPpm(1_000_000), None)
        );
        // Invalid ratio / NaN / out-of-range / unknown sampler -> warn + fail-safe default
        for (mode, arg) in [
            ("traceidratio", Some("-0.1")),
            ("traceidratio", Some("1.5")),
            ("parentbased_traceidratio", Some("NaN")),
            ("parentbased_traceidratio", None),
            ("unknown_mode", Some("0.1")),
        ] {
            let (sampler, warn) = TraceSampler::from_spec(Some(mode), arg);
            assert_eq!(
                sampler,
                TraceSampler::ParentBasedAlwaysOn,
                "{mode:?}/{arg:?}"
            );
            assert!(warn.is_some(), "expected warning for {mode:?}/{arg:?}");
        }
    }

    #[test]
    fn resolved_http_endpoints_append_signal_paths_and_isolate_traces_only() {
        // Base endpoint appends signal paths for both traces and metrics.
        let base_only = OtelConfig::builder().endpoint("http://base:4318").build();
        assert_eq!(
            base_only.resolved_traces_http_endpoint().as_deref(),
            Some("http://base:4318/v1/traces")
        );
        assert_eq!(
            base_only.resolved_metrics_http_endpoint().as_deref(),
            Some("http://base:4318/v1/metrics")
        );

        // Trailing slashes and path prefixes are preserved cleanly.
        let with_prefix = OtelConfig::builder()
            .endpoint("https://collector.example.com/otlp/")
            .build();
        assert_eq!(
            with_prefix.resolved_traces_http_endpoint().as_deref(),
            Some("https://collector.example.com/otlp/v1/traces")
        );
        assert_eq!(
            with_prefix.resolved_metrics_http_endpoint().as_deref(),
            Some("https://collector.example.com/otlp/v1/metrics")
        );
        assert_eq!(
            with_prefix.resolved_logs_http_endpoint().as_deref(),
            Some("https://collector.example.com/otlp/v1/logs")
        );

        // Signal-specific traces_endpoint is used verbatim for traces and NEVER
        // hijacked for metrics or logs.
        let traces_only = OtelConfig::builder()
            .traces_endpoint("http://traces:4318/v1/traces")
            .build();
        assert_eq!(
            traces_only.resolved_traces_http_endpoint().as_deref(),
            Some("http://traces:4318/v1/traces")
        );
        assert_eq!(traces_only.resolved_metrics_http_endpoint(), None);
        assert_eq!(traces_only.resolved_logs_http_endpoint(), None);

        // When both are set, traces uses traces_endpoint verbatim and metrics
        // still uses base + /v1/metrics.
        let both = OtelConfig::builder()
            .endpoint("http://base:4318")
            .traces_endpoint("http://traces:4318/custom/traces")
            .build();
        assert_eq!(
            both.resolved_traces_http_endpoint().as_deref(),
            Some("http://traces:4318/custom/traces")
        );
        assert_eq!(
            both.resolved_metrics_http_endpoint().as_deref(),
            Some("http://base:4318/v1/metrics")
        );
    }
}
